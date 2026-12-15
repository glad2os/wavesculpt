//! GUI в стиле «фосфорного LCD» (как Phosphor Kick; палитра, шрифт и
//! иллюстрация — из glad2os/comfyui-phosphor-lcd). egui используется только
//! для ввода и вывода текстуры: весь интерфейс рисуется в логический растр
//! `lcd::W × lcd::H`, увеличенный в 2 раза без сглаживания.
//!
//! Раскладка (LCD-пиксели):
//! * шапка — название, Rate `< 1/4 >`, режим полос, статус транспорта;
//! * слева — иллюстрация, метр огибающей и лампа триггера;
//! * справа — осциллограф выхода цепи с вкладками кривых и редактором;
//! * строка рэка — порядок модулей, `<` `>` двигают выбранный модуль;
//! * три страницы ручек: выбранный модуль / Global / Trigger.

mod font;
mod lcd;
mod scope_view;

use egui::{self, pos2, CursorIcon, Rect, Response, Sense, Ui};
use nice_plug::context::gui::GuiContext;
use nice_plug::prelude::*;
use nice_plug_egui::{
    create_egui_editor, EguiEditor, EguiEditorState, EguiNiceSettings, NiceEguiApp, RepaintNotifier,
};
use rtrb::Consumer;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use crate::curve::{
    CRUSH_CURVE, DRIVE_CURVE, FILTER_CURVE, NUM_BANDS, PAN_CURVE, TIME_CURVE, WIDTH_CURVE,
};
use crate::rack::{load_order, pack_order, swap_slots, ModuleId, DEFAULT_ORDER, NUM_MODULES};
use crate::scope::{ScopePacket, ScopeScreen, TransportShared};
use crate::{BandMode, LfoRate, WsParams};
use lcd::{Lcd, View, DIM, FULL};

pub use lcd::{H as LCD_H, SCALE as LCD_SCALE, W as LCD_W};

/// Иллюстрация 131×123 (лисички, comfyui-phosphor-lcd/docs/lcd_edit_chanterelles.png),
/// интенсивность 0..255.
static PLATE: &[u8] = include_bytes!("plate.raw");
const PLATE_W: i32 = 131;
const PLATE_H: i32 = 123;

/// Вкладки кривых: (индекс кривой, подпись).
const CURVE_TABS: [(usize, &str); 9] = [
    (0, "LOW"),
    (1, "MID"),
    (2, "HIGH"),
    (TIME_CURVE, "TIME"),
    (FILTER_CURVE, "FILT"),
    (DRIVE_CURVE, "DRIVE"),
    (CRUSH_CURVE, "CRUSH"),
    (PAN_CURVE, "PAN"),
    (WIDTH_CURVE, "WIDTH"),
];

/// Подпись вкладки кривой. В режиме Full band кроссовера нет, и кривая 0
/// задаёт громкость всего сигнала, поэтому «LOW» там называется «VOL»
/// (та же длина — раскладка вкладок не сдвигается).
fn curve_label(params: &WsParams, curve: usize, label: &'static str) -> &'static str {
    if curve == 0 && params.mode.value() == BandMode::Single {
        "VOL"
    } else {
        label
    }
}

pub struct EditorState {
    pub params: Arc<WsParams>,
    pub scope_rx: Arc<Mutex<Option<Consumer<ScopePacket>>>>,
    pub transport: Arc<TransportShared>,
    pub screen: ScopeScreen,
    pub selected_band: usize,
    pub drag: Option<scope_view::DragTarget>,
    pub last_rate: Option<LfoRate>,
    /// Последнее увиденное значение счётчика триггеров и время вспышки.
    pub last_triggers: u32,
    pub flash_until: f64,
    /// Страница ручек: 0 — модуль, 1 — Global, 2 — Trigger.
    pub page: usize,
    /// Открыто меню масштаба.
    pub zoom_menu: bool,
    /// Ввод значения с клавиатуры.
    pub editing: Option<Editing>,
    /// Экранный прямоугольник и id поля ввода (с прошлого кадра).
    pub edit_box: Option<(Rect, egui::Id)>,
    /// Сообщение в нижней строке и время, до которого его показывать.
    pub notice: Option<(String, f64)>,
    /// Применить сохранённый масштаб в первом кадре после открытия окна.
    pub resize_pending: bool,
}

/// Редактируемый слот: страница, кривая (для страницы модуля), позиция.
pub struct Editing {
    pub page: usize,
    pub band: usize,
    /// Позиция в строке; `i32::MAX` — последний слот страницы.
    pub slot: i32,
    pub text: String,
    /// Текст ещё не трогали: первый символ заменяет его целиком.
    pub fresh: bool,
    pub started: bool,
}

/// Клавиши, накопленные за кадр (только во время ввода).
#[derive(Default)]
struct Keys {
    typed: String,
    backspace: u32,
    enter: bool,
    escape: bool,
    tab: i32,
}

/// Шаги масштаба окна, % (100% = LCD × 2).
const ZOOMS: [u32; 4] = [75, 100, 125, 150];

/// Логический размер окна (точки) для шага масштаба.
pub fn zoom_size(pct: u32) -> (u32, u32) {
    (
        LCD_W as u32 * LCD_SCALE * pct / 100,
        LCD_H as u32 * LCD_SCALE * pct / 100,
    )
}

/// Сохранённый в проекте масштаб, приведённый к ближайшему шагу.
fn current_zoom(pct: u32) -> u32 {
    ZOOMS
        .iter()
        .copied()
        .min_by_key(|z| z.abs_diff(pct))
        .unwrap_or(100)
}

/// Попросить хост поменять размер окна под масштаб `pct`.
fn request_window_size(ctx: &egui::Context, pct: u32) {
    let (w, h) = zoom_size(pct);
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
        w as f32, h as f32,
    )));
}

/// Редактор. Живёт всё время жизни плагина; окно (и его egui-контекст)
/// создаётся при каждом открытии заново.
pub struct Gui {
    lcd: Lcd,
    state: EditorState,
    /// Контекст хоста — только пока окно открыто.
    host: Option<GuiContext>,
    /// Будильник окна: egui-baseview опрашивает его по таймеру (64 Гц).
    repaint: RepaintNotifier,
}

pub fn create(
    params: Arc<WsParams>,
    scope_rx: Arc<Mutex<Option<Consumer<ScopePacket>>>>,
    transport: Arc<TransportShared>,
    window: Arc<EguiEditorState>,
    repaint: RepaintNotifier,
) -> Option<EguiEditor<Gui>> {
    let gui = Gui {
        lcd: Lcd::default(),
        state: EditorState {
            params,
            scope_rx,
            transport,
            screen: ScopeScreen::default(),
            selected_band: 0,
            drag: None,
            last_rate: None,
            last_triggers: 0,
            flash_until: 0.0,
            page: 0,
            zoom_menu: false,
            editing: None,
            edit_box: None,
            notice: None,
            resize_pending: false,
        },
        host: None,
        repaint: repaint.clone(),
    };
    create_egui_editor(
        window,
        repaint,
        EguiNiceSettings::new().with_tile("WaveSculpt"),
        gui,
    )
}

/// Начальный размер окна (100 %); сохранённый масштаб применяется в первом
/// кадре после открытия.
pub fn window_state() -> Arc<EguiEditorState> {
    let (w, h) = zoom_size(100);
    EguiEditorState::from_size(
        nice_plug::editor::dpi::LogicalSize::new(w as f32, h as f32),
        1.0,
    )
}

impl NiceEguiApp for Gui {
    fn build(
        &mut self,
        egui_ctx: egui::Context,
        host: GuiContext,
        _frame: &mut nice_plug_egui::Frame,
    ) -> Result<(), nice_plug_egui::baseview::HandlerError> {
        on_open(&egui_ctx, self);
        self.host = Some(host);
        Ok(())
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut nice_plug_egui::Frame) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let setter = host.param_setter();
        frame(ui, &setter, self);
        // Осциллограф живой: следующий кадр нужен всегда. `ctx.request_repaint()`
        // в egui-baseview 0.9 на macOS цикл не продолжает (окно рисовало кадр
        // только по движению мыши или смене параметров), а RepaintNotifier
        // опрашивается таймером окна и стабильно даёт ~64 кадра в секунду.
        self.repaint.request_repaint();
    }

    fn editor_closed(&mut self) {
        self.host = None;
        self.lcd.forget_texture();
    }
}

/// Вызывается при каждом открытии окна. Состояние редактора (`Gui`) живёт
/// между открытиями, а egui-контекст каждый раз новый: всё, что привязано к
/// старому окну, сбрасывается.
fn on_open(ctx: &egui::Context, gui: &mut Gui) {
    ctx.set_visuals(egui::Visuals::dark());
    gui.lcd.forget_texture();
    let state = &mut gui.state;
    state.drag = None;
    state.editing = None;
    state.edit_box = None;
    state.zoom_menu = false;
    state.notice = None;
    state.resize_pending = true;
}

/// Один кадр редактора (вынесен, чтобы его же рендерил тест-превью).
fn frame(root: &mut Ui, setter: &ParamSetter, gui: &mut Gui) {
    let ctx = root.ctx().clone();
    let Gui { lcd, state, .. } = gui;
    // Масштаб из проекта: окно открывается в 100 % и сразу подгоняется.
    if std::mem::take(&mut state.resize_pending) {
        let pct = current_zoom(state.params.editor_zoom.load(Ordering::Relaxed));
        if pct != 100 {
            request_window_size(&ctx, pct);
        }
    }
    // Фокус клавиатуры нужен только при вводе значения. Иначе пусть клавиши
    // (пробел, стрелки) уходят хосту: egui-baseview отдаёт хосту всё, что
    // egui не забирает.
    if state.editing.is_none() {
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
    }
    // Неблокирующее чтение пакетов осциллографа.
    if let Ok(mut guard) = state.scope_rx.try_lock() {
        if let Some(rx) = guard.as_mut() {
            state.screen.drain(rx);
        }
    }
    // Смена длины цикла делает старую картинку бессмысленной.
    let rate = state.params.rate.value();
    if state.last_rate != Some(rate) {
        state.screen.clear();
        state.last_rate = Some(rate);
    }

    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(lcd::PAPER))
        .show(root, |ui| {
            let view = View::new(ui.max_rect());
            lcd.clear();
            let mut p = Panel {
                ui,
                view,
                lcd,
                setter,
                keys: Keys::default(),
                hint: None,
                edit_seen: false,
            };
            p.draw(state);
            let painter = p.ui.painter().clone();
            p.lcd.present(&ctx, &painter, view.rect);
        });
}

/// Контекст отрисовки одного кадра.
struct Panel<'a, 'b> {
    ui: &'a mut Ui,
    view: View,
    lcd: &'a mut Lcd,
    setter: &'a ParamSetter<'b>,
    keys: Keys,
    /// Подсказка нижней строки (во время ввода — диапазон параметра).
    hint: Option<String>,
    /// Редактируемый слот был нарисован в этом кадре.
    edit_seen: bool,
}

impl Panel<'_, '_> {
    fn draw(&mut self, state: &mut EditorState) {
        let now = self.ui.input(|i| i.time);
        let count = state.transport.triggers.load(Ordering::Relaxed);
        if count != state.last_triggers {
            state.last_triggers = count;
            state.flash_until = now + 0.08;
        }
        let flash = now < state.flash_until;
        self.begin_input(state);

        self.header(state, flash);
        self.lcd.hline(10, 41, 560, FULL);
        self.lcd.blit(10, 48, PLATE_W, PLATE_H, PLATE);
        self.meter(state, flash);
        self.scope(state);
        self.chain(state);
        self.pages(state);
        self.end_input(state);
        self.lcd.hline(10, 350, 560, FULL);
        let notice = state
            .notice
            .as_ref()
            .filter(|(_, until)| now < *until)
            .map(|(n, _)| n.clone());
        let (line, v) = match (notice, self.hint.take()) {
            (Some(n), _) => (n, FULL),
            (None, Some(h)) => (h, FULL),
            (None, None) => (
                "NODE: DRAG / DBL ADD / R-CLK DEL    KNOB: SHIFT FINE / CLICK VALUE = TYPE"
                    .to_string(),
                DIM,
            ),
        };
        // Строка до версии (x = 470): не больше 76 символов, обрезка без сжатия.
        let line: String = lcd::sanitize(&line).chars().take(76).collect();
        self.lcd.text(10, 356, &line, 1, v);
        self.zoom(state);
    }

    // ── Масштаб ───────────────────────────────────────────────────────────

    fn zoom(&mut self, state: &mut EditorState) {
        let pct = current_zoom(state.params.editor_zoom.load(Ordering::Relaxed));
        self.lcd
            .text(470, 356, concat!("V", env!("CARGO_PKG_VERSION")), 1, DIM);
        let r = self.click("zoom", 522, 353, 48, 16);
        if r.clicked() {
            state.zoom_menu = !state.zoom_menu;
        }
        self.lcd
            .button(522, 353, 48, 16, &format!("{}%", pct), state.zoom_menu);
        if !state.zoom_menu {
            return;
        }
        // Меню вверх от кнопки; регистрируется последним, поэтому лежит
        // поверх ручек и для мыши.
        let top = 353 - ZOOMS.len() as i32 * 16 - 2;
        self.lcd
            .fill(520, top - 2, 52, ZOOMS.len() as i32 * 16 + 3, 0);
        self.lcd
            .frame(520, top - 2, 52, ZOOMS.len() as i32 * 16 + 3, FULL);
        let mut over_menu = r.hovered();
        for (i, z) in ZOOMS.iter().rev().enumerate() {
            let y = top + i as i32 * 16;
            let opt = self.click(&format!("zoom{}", z), 522, y, 48, 15);
            over_menu |= opt.hovered();
            if opt.clicked() {
                state.params.editor_zoom.store(*z, Ordering::Relaxed);
                request_window_size(self.ui.ctx(), *z);
                state.zoom_menu = false;
            }
            self.lcd
                .button(522, y, 48, 15, &format!("{}%", z), *z == pct);
        }
        let pressed = self.ui.input(|i| i.pointer.any_pressed());
        if pressed && !over_menu {
            state.zoom_menu = false;
        }
    }

    // ── Ввод с клавиатуры ─────────────────────────────────────────────────

    /// Собирает клавиши кадра; щелчок мимо поля ввода отменяет ввод.
    fn begin_input(&mut self, state: &mut EditorState) {
        if state.editing.is_none() {
            return;
        }
        let (pressed, pos) = self
            .ui
            .input(|i| (i.pointer.any_pressed(), i.pointer.interact_pos()));
        if pressed {
            let inside = matches!((state.edit_box, pos), (Some((r, _)), Some(p)) if r.contains(p));
            if !inside {
                self.stop_editing(state);
                return;
            }
        }
        self.keys = self.ui.input(|i| {
            let mut k = Keys::default();
            for e in &i.events {
                match e {
                    egui::Event::Text(t) => k.typed.push_str(t),
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => match key {
                        egui::Key::Backspace => k.backspace += 1,
                        egui::Key::Enter => k.enter = true,
                        egui::Key::Escape => k.escape = true,
                        egui::Key::Tab => k.tab = if modifiers.shift { -1 } else { 1 },
                        _ => {}
                    },
                    _ => {}
                }
            }
            k
        });
    }

    /// Ввод, слот которого больше не виден (сменили страницу или кривую),
    /// закрывается. Только что созданный Tab-переходом ждёт один кадр.
    fn end_input(&mut self, state: &mut EditorState) {
        if !self.edit_seen && state.editing.as_ref().is_some_and(|e| e.started) {
            self.stop_editing(state);
        }
    }

    fn stop_editing(&mut self, state: &mut EditorState) {
        if let Some((_, id)) = state.edit_box.take() {
            self.ui.memory_mut(|m| m.surrender_focus(id));
        }
        state.editing = None;
    }

    fn start_editing(&self, state: &mut EditorState, page: usize, slot: i32) {
        state.editing = Some(Editing {
            page,
            band: state.selected_band,
            slot,
            text: String::new(),
            fresh: true,
            started: false,
        });
    }

    /// Обрабатывает ввод для слота `idx`. Возвращает текст поля, если этот
    /// слот сейчас редактируется.
    fn edit<P: Param>(
        &mut self,
        state: &mut EditorState,
        row: &Row,
        idx: i32,
        p: &P,
        resp: &Response,
    ) -> Option<String> {
        let page = state.page;
        if !editing_here(state, row, idx) {
            return None;
        }
        self.edit_seen = true;
        let id = resp.id;
        state.edit_box = Some((resp.rect, id));
        self.ui.memory_mut(|m| {
            m.request_focus(id);
            m.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
        let keys = std::mem::take(&mut self.keys);
        let ed = state.editing.as_mut()?;
        ed.slot = idx;
        if !ed.started {
            ed.text = p.normalized_value_to_string(p.unmodulated_normalized_value(), false);
            ed.fresh = true;
            ed.started = true;
        }
        let typed: String = keys
            .typed
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .collect();
        if !typed.is_empty() {
            if ed.fresh {
                ed.text.clear();
            }
            ed.fresh = false;
            for c in typed.chars() {
                if ed.text.len() < 16 {
                    ed.text.push(c);
                }
            }
        }
        for _ in 0..keys.backspace {
            if ed.fresh {
                ed.text.clear();
                ed.fresh = false;
            } else {
                ed.text.pop();
            }
        }
        self.hint = Some(format!(
            "ENTER OK / ESC CANCEL / TAB NEXT   RANGE {} .. {}",
            p.normalized_value_to_string(0.0, true),
            p.normalized_value_to_string(1.0, true)
        ));
        let text = ed.text.clone();
        let fresh = ed.fresh;

        if keys.escape {
            self.stop_editing(state);
            return None;
        }
        if keys.enter || keys.tab != 0 {
            if !fresh {
                match parse_value(p, &text) {
                    Some(v) => {
                        self.setter.begin_set_parameter(p);
                        self.setter.set_parameter_normalized(p, v);
                        self.setter.end_set_parameter(p);
                    }
                    None => {
                        let now = self.ui.input(|i| i.time);
                        state.notice = Some((format!("BAD VALUE: {}", text), now + 1.5));
                        if let Some(ed) = state.editing.as_mut() {
                            ed.fresh = true;
                        }
                        return Some(text);
                    }
                }
            }
            self.stop_editing(state);
            if keys.tab != 0 {
                let next = idx + keys.tab;
                if next >= row.n {
                    let page = (page + 1) % 3;
                    state.page = page;
                    self.start_editing(state, page, 0);
                } else if next < 0 {
                    let page = (page + 2) % 3;
                    state.page = page;
                    self.start_editing(state, page, i32::MAX);
                } else {
                    self.start_editing(state, page, next);
                }
            }
            return None;
        }
        Some(text)
    }

    // ── Ввод ──────────────────────────────────────────────────────────────

    fn area(&mut self, key: &str, x: i32, y: i32, w: i32, h: i32, sense: Sense) -> Response {
        let rect = self.view.to_screen(x, y, w, h);
        self.ui
            .interact(rect, egui::Id::unique(("wavesculpt", key)), sense)
            .on_hover_cursor(CursorIcon::PointingHand)
    }

    fn click(&mut self, key: &str, x: i32, y: i32, w: i32, h: i32) -> Response {
        self.area(key, x, y, w, h, Sense::click())
    }

    /// Шаг дискретного параметра (enum / bool) по кругу.
    fn step<P: Param>(&self, p: &P, dir: i32) {
        let n = p.step_count().unwrap_or(1).max(1) as i32;
        let i = (p.unmodulated_normalized_value() * n as f32).round() as i32;
        let j = (i + dir).rem_euclid(n + 1);
        self.setter.begin_set_parameter(p);
        self.setter.set_parameter_normalized(p, j as f32 / n as f32);
        self.setter.end_set_parameter(p);
    }

    fn cycle<P: Param>(&mut self, resp: &Response, p: &P) {
        if resp.clicked() {
            self.step(p, 1);
        } else if resp.secondary_clicked() {
            self.step(p, -1);
        }
    }

    // ── Шапка ─────────────────────────────────────────────────────────────

    fn header(&mut self, state: &mut EditorState, flash: bool) {
        let params = state.params.clone();
        self.lcd.text(10, 7, "WAVESCULPT", 2, FULL);
        let tempo = state.transport.tempo.load();
        let playing = state.transport.playing.load(Ordering::Relaxed);
        self.lcd
            .text(11, 28, &format!("LFO SHAPER / {:.1} BPM", tempo), 1, FULL);

        let r = self.click("rate-prev", 186, 12, 22, 22);
        if r.clicked() {
            self.step(&params.rate, -1);
        }
        self.lcd.button(186, 12, 22, 22, "<", false);
        let r = self.click("rate", 211, 12, 120, 22);
        self.cycle(&r, &params.rate);
        let text = format!("RATE  {}", params.rate);
        self.lcd.button(211, 12, 120, 22, &text, false);
        let r = self.click("rate-next", 334, 12, 22, 22);
        if r.clicked() {
            self.step(&params.rate, 1);
        }
        self.lcd.button(334, 12, 22, 22, ">", false);

        let r = self.click("mode", 364, 12, 92, 22);
        self.cycle(&r, &params.mode);
        let mode = if params.mode.value() == BandMode::Three {
            "3 BANDS"
        } else {
            "FULL BAND"
        };
        self.lcd.button(364, 12, 92, 22, mode, false);

        // Статус транспорта; вспышка триггера инвертирует кнопку (как HIT в Kick).
        let (text, on) = match (flash, playing) {
            (true, p) => ("*  TRIG  *", !p),
            (false, true) => ("> PLAY", true),
            (false, false) => ("FREE RUN", false),
        };
        self.lcd.button(464, 12, 106, 22, text, on);
    }

    fn meter(&mut self, state: &EditorState, flash: bool) {
        let level = state.transport.envelope.load();
        let level = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.lcd.text(10, 179, "ENV", 1, FULL);
        let value = format!("{:.2}", level);
        self.lcd
            .text(141 - 6 * value.len() as i32, 179, &value, 1, FULL);
        // Сегментный индикатор: 26 сегментов по 4 px.
        self.lcd.frame(10, 193, 131, 11, FULL);
        let lit = (level * 26.0).round() as i32;
        for i in 0..26 {
            let x = 13 + i * 5;
            if i < lit {
                self.lcd.fill(x, 196, 4, 5, FULL);
            } else {
                self.lcd.fill(x + 1, 198, 2, 1, DIM);
            }
        }
        self.lcd.button(10, 208, 50, 15, "TRIG", flash);
        let sync = state.params.modulation.sync.to_string();
        let sync = sync.split_whitespace().next().unwrap_or("").to_string();
        self.lcd.text(68, 210, &format!("SYNC {}", sync), 1, FULL);
    }

    // ── Осциллограф ───────────────────────────────────────────────────────

    fn scope(&mut self, state: &mut EditorState) {
        self.lcd.frame(151, 47, 420, 176, FULL);
        let mut x = 152;
        for (curve, key) in CURVE_TABS {
            let label = curve_label(&state.params, curve, key);
            let w = label.len() as i32 * 6 + 10;
            let r = self.click(key, x, 48, w, 16);
            if r.clicked() {
                state.selected_band = curve;
                state.drag = None;
                state.page = 0;
            }
            let on = state.selected_band == curve;
            if on {
                self.lcd.fill(x, 48, w, 16, FULL);
            } else {
                self.lcd.frame(x, 48, w, 16, FULL);
            }
            let v = if on {
                0
            } else if curve_active(&state.params, curve) {
                FULL
            } else {
                DIM
            };
            self.lcd.centered(x + w / 2, 50, label, v);
            x += w + 1;
        }
        self.lcd.hline(151, 64, 420, FULL);

        let plot = Rect::from_min_max(pos2(152.0, 65.0), pos2(570.0, 222.0));
        let resp = self.area("scope", 152, 65, 418, 157, Sense::click_and_drag());
        let resp = resp.on_hover_cursor(CursorIcon::Crosshair);
        let pointer = resp
            .interact_pointer_pos()
            .or(resp.hover_pos())
            .map(|p| self.view.to_lcd(p));
        let readout = scope_view::draw(self.lcd, plot, &resp, pointer, state);
        let info = match readout {
            Some((x, y)) => format!("X {:.2}  Y {:.2}", x, y),
            None => {
                let ph = state.transport.phase.load();
                format!(
                    "PHASE {:.2}",
                    if ph.is_finite() {
                        ph.rem_euclid(1.0)
                    } else {
                        0.0
                    }
                )
            }
        };
        self.lcd
            .text(568 - 6 * info.len() as i32, 51, &info, 1, FULL);
    }

    // ── Рэк ───────────────────────────────────────────────────────────────

    fn chain(&mut self, state: &mut EditorState) {
        let params = state.params.clone();
        let order = load_order(&params.rack_order);
        let current = module_of_curve(state.selected_band);
        self.lcd.text(10, 232, "IN", 1, FULL);
        for (i, module) in order.iter().enumerate() {
            let x = 30 + i as i32 * 64;
            let r = self.click(module.name(), x, 228, 56, 18);
            if r.clicked() {
                state.selected_band = curve_of_module(*module, state.selected_band);
                state.drag = None;
                state.page = 0;
            }
            let on = *module == current;
            if on {
                self.lcd.fill(x, 228, 56, 18, FULL);
            } else {
                self.lcd.frame(x, 228, 56, 18, FULL);
            }
            let v = if on {
                0
            } else if module_enabled(&params, *module) {
                FULL
            } else {
                DIM
            };
            self.lcd.centered(x + 28, 232, module_label(*module), v);
            self.lcd.text(x + 57, 232, ">", 1, FULL);
        }
        self.lcd.text(418, 232, "OUT", 1, FULL);

        let slot = order.iter().position(|m| *m == current);
        let r = self.click("chain-prev", 444, 228, 20, 18);
        if r.clicked() {
            if let Some(i) = slot.filter(|i| *i > 0) {
                swap_slots(&params.rack_order, i, i - 1);
            }
        }
        self.lcd.button(444, 228, 20, 18, "<", false);
        let r = self.click("chain-next", 466, 228, 20, 18);
        if r.clicked() {
            if let Some(i) = slot.filter(|i| i + 1 < NUM_MODULES) {
                swap_slots(&params.rack_order, i, i + 1);
            }
        }
        self.lcd.button(466, 228, 20, 18, ">", false);
        let r = self.click("chain-reset", 492, 228, 78, 18);
        if r.clicked() {
            params
                .rack_order
                .store(pack_order(&DEFAULT_ORDER), Ordering::Release);
        }
        self.lcd.button(492, 228, 78, 18, "RESET", false);
    }

    // ── Страницы ручек ────────────────────────────────────────────────────

    fn pages(&mut self, state: &mut EditorState) {
        let module_name = CURVE_TABS
            .iter()
            .find(|(c, _)| *c == state.selected_band)
            .map_or("MODULE", |(c, l)| curve_label(&state.params, *c, l));
        let module_name = if module_name == "FILT" {
            "FILTER"
        } else {
            module_name
        };
        let tabs = [
            format!("01  /  {}", module_name),
            "02  /  GLOBAL".to_string(),
            "03  /  TRIGGER".to_string(),
        ];
        for (j, label) in tabs.iter().enumerate() {
            let x = 10 + j as i32 * 188;
            let r = self.click(&format!("page{}", j), x, 253, 184, 18);
            if r.clicked() {
                state.page = j;
            }
            self.lcd.button(x, 253, 184, 18, label, state.page == j);
        }

        let p = state.params.clone();
        let mut row = Row::default();
        match state.page {
            1 => {
                row.begin(7);
                self.choice(state, &mut row, &p.rate, "RATE");
                self.choice(state, &mut row, &p.mode, "MODE");
                self.dial(state, &mut row, &p.xover_low, "LOW X");
                self.dial(state, &mut row, &p.xover_high, "HIGH X");
                self.dial(state, &mut row, &p.smooth, "SMOOTH");
                self.dial(state, &mut row, &p.mix, "MIX");
                self.dial(state, &mut row, &p.output_gain, "OUTPUT");
            }
            2 => {
                let m = &p.modulation;
                row.begin(11);
                self.choice(state, &mut row, &m.sync, "SYNC");
                self.choice(state, &mut row, &m.one_shot, "1-SHOT");
                self.choice(state, &mut row, &m.source, "SOURCE");
                self.choice(state, &mut row, &m.detector, "DETECT");
                self.dial(state, &mut row, &m.attack, "ATTACK");
                self.dial(state, &mut row, &m.release, "RELEASE");
                self.dial(state, &mut row, &m.env_gain, "GAIN");
                self.dial(state, &mut row, &m.threshold, "THRESH");
                self.dial(state, &mut row, &m.hold, "HOLD");
                self.dial(state, &mut row, &m.env_to_depth, "E>DEPTH");
                self.dial(state, &mut row, &m.env_to_rate, "E>RATE");
            }
            _ => match state.selected_band {
                TIME_CURVE => {
                    let t = &p.time;
                    row.begin(4);
                    self.choice(state, &mut row, &t.enabled, "TIME");
                    self.dial(state, &mut row, &t.range, "RANGE");
                    self.dial(state, &mut row, &t.mix, "MIX");
                    self.dial(state, &mut row, &t.xfade, "X-FADE");
                }
                FILTER_CURVE => {
                    let f = &p.filter;
                    row.begin(7);
                    self.choice(state, &mut row, &f.enabled, "FILTER");
                    self.choice(state, &mut row, &f.kind, "TYPE");
                    self.choice(state, &mut row, &f.slope, "SLOPE");
                    self.dial(state, &mut row, &f.f_min, "MIN");
                    self.dial(state, &mut row, &f.f_max, "MAX");
                    self.dial(state, &mut row, &f.resonance, "RESO");
                    self.dial(state, &mut row, &f.mix, "MIX");
                }
                DRIVE_CURVE => {
                    let d = &p.drive;
                    row.begin(6);
                    self.choice(state, &mut row, &d.enabled, "DRIVE");
                    self.choice(state, &mut row, &d.kind, "TYPE");
                    self.choice(state, &mut row, &d.oversampling, "OVERSMPL");
                    self.dial(state, &mut row, &d.drive_min, "MIN");
                    self.dial(state, &mut row, &d.drive_max, "MAX");
                    self.dial(state, &mut row, &d.mix, "MIX");
                }
                CRUSH_CURVE => {
                    let c = &p.crush;
                    row.begin(5);
                    self.choice(state, &mut row, &c.enabled, "CRUSH");
                    self.dial(state, &mut row, &c.bits, "BITS");
                    self.dial(state, &mut row, &c.rate, "RATE");
                    self.choice(state, &mut row, &c.smooth_steps, "LINEAR");
                    self.dial(state, &mut row, &c.mix, "MIX");
                }
                PAN_CURVE => {
                    let s = &p.pan;
                    row.begin(4);
                    self.choice(state, &mut row, &s.enabled, "PAN");
                    self.choice(state, &mut row, &s.mode, "MODE");
                    self.dial(state, &mut row, &s.depth, "DEPTH");
                    self.dial(state, &mut row, &s.haas_ms, "HAAS");
                }
                WIDTH_CURVE => {
                    let w = &p.width;
                    row.begin(5);
                    self.choice(state, &mut row, &w.enabled, "WIDTH");
                    self.choice(state, &mut row, &w.mod_low, "MOD LOW");
                    self.choice(state, &mut row, &w.mod_mid, "MOD MID");
                    self.choice(state, &mut row, &w.mod_high, "MOD HIGH");
                    self.choice(state, &mut row, &w.low_mono, "LOW MONO");
                }
                b => {
                    if let Some(band) = p.bands.get(b.min(NUM_BANDS - 1)) {
                        row.begin(3);
                        self.dial(state, &mut row, &band.depth, "DEPTH");
                        self.dial(state, &mut row, &band.mix, "BAND MIX");
                        self.choice(state, &mut row, &band.bypass, "BYPASS");
                    }
                }
            },
        }
    }

    /// Точечная ручка как в Phosphor Kick: шкала из точек, дуга значения,
    /// стрелка, значение снизу (инверсно во время перетаскивания).
    fn dial<P: Param>(&mut self, state: &mut EditorState, row: &mut Row, p: &P, label: &str) {
        let idx = row.i;
        let (cx, w) = row.next();
        let top = ROW_TOP;
        let resp = self.area(p.name(), cx - w / 2, top, w, 54, Sense::click_and_drag());
        let id = resp.id;
        let value_key = format!("{}#value", p.name());
        let vresp = self
            .area(
                &value_key,
                cx - w / 2 + 2,
                top + 55,
                w - 4,
                14,
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::Text);
        // Enter/пробел на поле в фокусе egui тоже считает щелчком —
        // во время ввода щелчок по своему полю ввод не перезапускает.
        if vresp.clicked() && !editing_here(state, row, idx) {
            self.stop_editing(state);
            self.start_editing(state, state.page, idx);
        }
        let editing = self.edit(state, row, idx, p, &vresp);

        if resp.drag_started() {
            self.setter.begin_set_parameter(p);
            let start = p.unmodulated_normalized_value();
            self.ui.memory_mut(|m| m.data.insert_temp(id, start));
        }
        if resp.dragged() {
            let fine = self.ui.input(|i| i.modifiers.shift);
            let dy = resp.drag_delta().y / self.view.scale;
            let acc: f32 = self
                .ui
                .memory(|m| m.data.get_temp(id))
                .unwrap_or(p.unmodulated_normalized_value());
            let acc = (acc - dy * if fine { 0.0006 } else { 0.006 }).clamp(0.0, 1.0);
            self.ui.memory_mut(|m| m.data.insert_temp(id, acc));
            self.setter.set_parameter_normalized(p, acc);
        }
        if resp.drag_stopped() {
            self.setter.end_set_parameter(p);
        }
        if resp.double_clicked() {
            self.setter.begin_set_parameter(p);
            self.setter
                .set_parameter_normalized(p, p.default_normalized_value());
            self.setter.end_set_parameter(p);
        }
        if resp.hovered() && !resp.dragged() {
            // Колесо: по шагу на событие, без инерционного сглаживания egui.
            let scroll: f32 = self.ui.input(|i| {
                i.raw
                    .events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                        _ => None,
                    })
                    .sum()
            });
            if scroll != 0.0 {
                let v = (p.unmodulated_normalized_value() + 0.01 * scroll.signum()).clamp(0.0, 1.0);
                self.setter.begin_set_parameter(p);
                self.setter.set_parameter_normalized(p, v);
                self.setter.end_set_parameter(p);
            }
        }

        self.lcd.centered(cx, top, label, FULL);
        let cy = top + 34;
        let value = p.modulated_normalized_value();
        let point = |a: f32, r: f32| {
            let angle = (a - 0.5) * 4.71;
            (
                cx + (r * angle.sin()).round() as i32,
                cy - (r * angle.cos()).round() as i32,
            )
        };
        for j in 0..=32 {
            let (x, y) = point(j as f32 / 32.0, 20.0);
            self.lcd.set(x, y, FULL);
            if j % 4 == 0 {
                let (x, y) = point(j as f32 / 32.0, 21.0);
                self.lcd.set(x, y, FULL);
            }
        }
        for j in 0..=160 {
            let a = j as f32 / 160.0;
            let outer = if a <= value { 17 } else { 14 };
            for r in 14..=outer {
                let (x, y) = point(a, r as f32);
                self.lcd.set(x, y, FULL);
            }
        }
        for r in 4..12 {
            let (x, y) = point(value, r as f32);
            self.lcd.fill(x - 1, y - 1, 2, 2, FULL);
        }
        self.lcd.fill(cx - 1, cy - 1, 3, 3, FULL);

        let max = (w - 4) / 6;
        let (text, active) = match editing {
            Some(t) => (self.cursor_text(&t, max), true),
            None => (
                fit(&p.normalized_value_to_string(value, true), max),
                resp.dragged() || resp.hovered() || vresp.hovered(),
            ),
        };
        if active {
            self.lcd.fill(cx - w / 2 + 2, top + 55, w - 4, 14, FULL);
        }
        self.lcd
            .centered(cx, top + 57, &text, if active { 0 } else { FULL });
    }

    /// Хвост введённого текста с мигающим курсором.
    fn cursor_text(&self, text: &str, max: i32) -> String {
        let blink = (self.ui.input(|i| i.time) * 2.0) as i64 % 2 == 0;
        let mut s = lcd::sanitize(text);
        s.push(if blink { '_' } else { ' ' });
        let n = s.chars().count();
        s.chars()
            .skip(n.saturating_sub(max.max(1) as usize))
            .collect()
    }

    /// Дискретный параметр (enum / bool): кнопка, щелчок — следующее значение,
    /// правый щелчок — предыдущее. Bool «включено» — залитая кнопка.
    fn choice<P: Param>(&mut self, state: &mut EditorState, row: &mut Row, p: &P, label: &str) {
        let idx = row.i;
        let (cx, w) = row.next();
        let top = ROW_TOP;
        let bw = w - 4;
        let resp = self.click(p.name(), cx - bw / 2, top + 22, bw, 22);
        let was_editing = editing_here(state, row, idx);
        let editing = self.edit(state, row, idx, p, &resp);
        if !was_editing {
            self.cycle(&resp, p);
        }
        self.lcd.centered(cx, top, label, FULL);
        let norm = p.modulated_normalized_value();
        let is_bool = p.step_count() == Some(1)
            && p.normalized_value_to_string(1.0, false)
                .eq_ignore_ascii_case("on");
        let max = (bw - 2) / 6;
        match &editing {
            Some(t) => {
                let t = self.cursor_text(t, max);
                self.lcd.fill(cx - bw / 2, top + 22, bw, 22, FULL);
                self.lcd.centered(cx, top + 27, &t, 0);
            }
            None => {
                let text = fit(&p.normalized_value_to_string(norm, true), max);
                self.lcd
                    .button(cx - bw / 2, top + 22, bw, 22, &text, is_bool && norm > 0.5);
            }
        }
        // Индикатор позиции: по точке на значение.
        let n = p.step_count().unwrap_or(1) as i32;
        let i = (norm * n as f32).round() as i32;
        let x0 = cx - n * 2;
        for k in 0..=n {
            if k == i {
                self.lcd.fill(x0 + k * 4 - 1, top + 50, 3, 3, FULL);
            } else {
                self.lcd.set(x0 + k * 4, top + 51, DIM);
            }
        }
    }
}

const ROW_TOP: i32 = 277;

/// Равномерная раскладка слотов ручек по ширине 560 px, по центру.
#[derive(Default)]
struct Row {
    n: i32,
    i: i32,
    w: i32,
    x0: i32,
}

impl Row {
    fn begin(&mut self, n: i32) {
        self.n = n.max(1);
        self.i = 0;
        self.w = (560 / self.n).min(64);
        self.x0 = 290 - self.w * self.n / 2;
    }
    fn next(&mut self) -> (i32, i32) {
        let cx = self.x0 + self.i * self.w + self.w / 2;
        self.i += 1;
        (cx, self.w)
    }
}

/// Подгоняет текст значения под `max` символов: сначала без пробелов перед
/// единицами, затем первое слово, затем обрезка.
fn fit(s: &str, max: i32) -> String {
    let max = max.max(1) as usize;
    let s = lcd::sanitize(s);
    if s.chars().count() <= max {
        return s;
    }
    let compact = s.replace(' ', "");
    if compact.chars().count() <= max {
        return compact;
    }
    if s == "SIDECHAIN" {
        return "SC IN".to_string();
    }
    let first = s.split_whitespace().next().unwrap_or("");
    first.chars().take(max).collect()
}

/// Редактируется ли слот `idx` текущей страницы.
fn editing_here(state: &EditorState, row: &Row, idx: i32) -> bool {
    state.editing.as_ref().is_some_and(|e| {
        e.page == state.page
            && (state.page != 0 || e.band == state.selected_band)
            && (e.slot == idx || (e.slot >= row.n && idx == row.n - 1))
    })
}

/// Разбор введённого значения: парсер параметра (Гц/кГц, %, дБ…), затем
/// числовая часть, затем имя варианта enum / ON-OFF.
fn parse_value<P: Param>(p: &P, text: &str) -> Option<f32> {
    // Запятая между цифрами — десятичный разделитель («12,5»); «A4, +10»
    // (нота и центы) не трогаем.
    let raw: Vec<char> = text.trim().chars().collect();
    let t: String = raw
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let digits = i > 0
                && raw.get(i - 1).is_some_and(|c| c.is_ascii_digit())
                && raw.get(i + 1).is_some_and(|c| c.is_ascii_digit());
            if *c == ',' && digits {
                '.'
            } else {
                *c
            }
        })
        .collect();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    // «2.5k» → «2.5khz»: парсер nice-plug умножает только при суффиксе kHz.
    let khz = if lower.ends_with('k') {
        format!("{}hz", lower)
    } else {
        lower.clone()
    };
    for cand in [khz.as_str(), t.as_str(), lower.as_str()] {
        if let Some(v) = p.string_to_normalized_value(cand) {
            return Some(v.clamp(0.0, 1.0));
        }
    }
    if let Some(n) = p.step_count() {
        let key = lcd::sanitize(&t).replace(' ', "");
        let mut prefix = None;
        for k in 0..=n {
            let norm = k as f32 / n.max(1) as f32;
            let name = lcd::sanitize(&p.normalized_value_to_string(norm, false)).replace(' ', "");
            if name == key {
                return Some(norm);
            }
            if prefix.is_none() && name.starts_with(&key) {
                prefix = Some(norm);
            }
        }
        if n == 1 {
            match key.as_str() {
                "1" | "TRUE" | "YES" => return Some(1.0),
                "0" | "FALSE" | "NO" => return Some(0.0),
                _ => {}
            }
        }
        if prefix.is_some() {
            return prefix;
        }
    }
    let num: String = t
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
        .collect();
    if num.is_empty() || num == t {
        return None;
    }
    p.string_to_normalized_value(&num)
        .map(|v| v.clamp(0.0, 1.0))
}

fn module_label(m: ModuleId) -> &'static str {
    match m {
        ModuleId::Time => "TIME",
        ModuleId::Drive => "DRIVE",
        ModuleId::Crush => "CRUSH",
        ModuleId::Filter => "FILTER",
        ModuleId::Stereo => "PAN",
        ModuleId::Volume => "VOL+WID",
    }
}

fn module_of_curve(curve: usize) -> ModuleId {
    match curve {
        TIME_CURVE => ModuleId::Time,
        FILTER_CURVE => ModuleId::Filter,
        DRIVE_CURVE => ModuleId::Drive,
        CRUSH_CURVE => ModuleId::Crush,
        PAN_CURVE => ModuleId::Stereo,
        _ => ModuleId::Volume,
    }
}

fn curve_of_module(m: ModuleId, current: usize) -> usize {
    match m {
        ModuleId::Time => TIME_CURVE,
        ModuleId::Filter => FILTER_CURVE,
        ModuleId::Drive => DRIVE_CURVE,
        ModuleId::Crush => CRUSH_CURVE,
        ModuleId::Stereo => PAN_CURVE,
        ModuleId::Volume if current < NUM_BANDS || current == WIDTH_CURVE => current,
        ModuleId::Volume => 0,
    }
}

fn module_enabled(p: &WsParams, m: ModuleId) -> bool {
    match m {
        ModuleId::Time => p.time.enabled.value(),
        ModuleId::Filter => p.filter.enabled.value(),
        ModuleId::Drive => p.drive.enabled.value(),
        ModuleId::Crush => p.crush.enabled.value(),
        ModuleId::Stereo => p.pan.enabled.value(),
        ModuleId::Volume => true,
    }
}

/// Неактивные кривые (модуль выключен, полоса вне режима или в Bypass)
/// подписываются тусклее.
fn curve_active(p: &WsParams, curve: usize) -> bool {
    match curve {
        WIDTH_CURVE => p.width.enabled.value(),
        c if c < NUM_BANDS => {
            let in_mode = c == 0 || p.mode.value() == BandMode::Three;
            in_mode && p.bands.get(c).is_some_and(|b| !b.bypass.value())
        }
        c => module_enabled(p, module_of_curve(c)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nice_plug::context::gui::GuiContextInner;
    use nice_plug::prelude::{ParamPtr, PluginApi, PluginState};

    #[test]
    fn fit_shortens_values() {
        assert_eq!(fit("100 %", 7), "100 %");
        assert_eq!(fit("12.0 kHz", 7), "12.0KHZ");
        assert_eq!(fit("Audio Trigger", 7), "AUDIO");
        assert_eq!(fit("Sidechain", 7), "SC IN");
    }

    #[test]
    fn parse_typed_values() {
        let p = WsParams::default();
        let plain = |v: f32, param: &FloatParam| param.preview_plain(v);
        let f = &p.filter;
        assert!((plain(parse_value(&f.f_max, "2.5k").unwrap(), &f.f_max) - 2500.0).abs() < 1.0);
        assert!((plain(parse_value(&f.f_min, "200 hz").unwrap(), &f.f_min) - 200.0).abs() < 0.5);
        assert!((plain(parse_value(&f.f_min, "350").unwrap(), &f.f_min) - 350.0).abs() < 0.5);
        assert!((plain(parse_value(&f.mix, "50").unwrap(), &f.mix) - 0.5).abs() < 1e-4);
        assert!((plain(parse_value(&f.mix, "25%").unwrap(), &f.mix) - 0.25).abs() < 1e-4);
        assert!(
            (plain(
                parse_value(&p.output_gain, "-6 db").unwrap(),
                &p.output_gain
            ) - 0.501)
                .abs()
                < 0.01
        );
        let m = &p.modulation;
        assert!((plain(parse_value(&m.attack, "12,5ms").unwrap(), &m.attack) - 12.5).abs() < 0.01);
        assert_eq!(parse_value(&f.kind, "notch"), Some(1.0));
        assert_eq!(parse_value(&f.kind, "band"), Some(2.0 / 3.0));
        assert_eq!(parse_value(&f.enabled, "on"), Some(1.0));
        assert_eq!(parse_value(&f.enabled, "0"), Some(0.0));
        assert_eq!(parse_value(&f.mix, "abc"), None);
        assert_eq!(parse_value(&f.mix, ""), None);
    }

    #[test]
    fn zoom_steps_map_to_window_size() {
        assert_eq!(
            zoom_size(100),
            (LCD_W as u32 * LCD_SCALE, LCD_H as u32 * LCD_SCALE)
        );
        assert_eq!(zoom_size(150), (1740, 1116));
        for z in ZOOMS {
            assert_eq!(current_zoom(z), z);
        }
        // Мусор в проекте → ближайший шаг.
        assert_eq!(current_zoom(0), 75);
        assert_eq!(current_zoom(140), 150);
        assert_eq!(current_zoom(u32::MAX), 150);
    }

    /// Хост для тестов: записывает присланные редактором значения.
    #[derive(Default)]
    struct RecordingHost {
        sets: Mutex<Vec<(String, f32)>>,
    }

    impl GuiContextInner for RecordingHost {
        fn plugin_api(&self) -> PluginApi {
            PluginApi::Clap
        }
        unsafe fn raw_begin_set_parameter(&self, _: ParamPtr) {}
        unsafe fn raw_set_parameter_normalized(&self, p: ParamPtr, v: f32) {
            if let Ok(mut sets) = self.sets.lock() {
                sets.push((unsafe { p.name() }.to_string(), v));
            }
        }
        unsafe fn raw_end_set_parameter(&self, _: ParamPtr) {}
        fn get_state(&self) -> PluginState {
            unimplemented!("не нужно в тестах редактора")
        }
        fn set_state(&self, _: PluginState) {}
        fn request_restart(&self) {}
    }

    fn test_gui(params: Arc<WsParams>) -> Gui {
        Gui {
            lcd: Lcd::default(),
            state: EditorState {
                params: params.clone(),
                scope_rx: Arc::new(Mutex::new(None)),
                transport: Arc::new(TransportShared::default()),
                screen: ScopeScreen::default(),
                selected_band: FILTER_CURVE,
                drag: None,
                last_rate: Some(params.rate.value()),
                last_triggers: 0,
                flash_until: 0.0,
                page: 0,
                zoom_menu: false,
                editing: None,
                edit_box: None,
                notice: None,
                resize_pending: false,
            },
            host: None,
            repaint: RepaintNotifier::new(),
        }
    }

    /// Прогон кадров редактора с синтетическим вводом (окно 100%).
    #[derive(Default)]
    struct Driver {
        ctx: egui::Context,
        time: f64,
        /// Команды окну (размер и т.п.) из всех кадров.
        commands: Vec<egui::ViewportCommand>,
    }

    impl Driver {
        fn frame(&mut self, gui: &mut Gui, host: &RecordingHost, events: Vec<egui::Event>) {
            self.time += 0.02;
            let size = egui::vec2(
                (LCD_W as u32 * LCD_SCALE) as f32,
                (LCD_H as u32 * LCD_SCALE) as f32,
            );
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let setter = ParamSetter::new(host);
            let mut out = self.ctx.run_ui(input, |ui| frame(ui, &setter, gui));
            // Рендерера нет: текстуры никто не загрузит (epaint проверяет это в Drop).
            out.textures_delta.clear();
            for (_, v) in out.viewport_output {
                self.commands.extend(v.commands);
            }
        }

        /// Щелчок в LCD-координатах (press и release в разных кадрах).
        fn click(&mut self, gui: &mut Gui, host: &RecordingHost, x: f32, y: f32) {
            let pos = pos2(x * LCD_SCALE as f32, y * LCD_SCALE as f32);
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(gui, host, vec![egui::Event::PointerMoved(pos)]);
            self.frame(gui, host, vec![button(true)]);
            self.frame(gui, host, vec![button(false)]);
        }

        fn key(&mut self, gui: &mut Gui, host: &RecordingHost, key: egui::Key, shift: bool) {
            let modifiers = if shift {
                egui::Modifiers::SHIFT
            } else {
                egui::Modifiers::NONE
            };
            let ev = egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            self.frame(gui, host, vec![ev]);
        }

        fn text(&mut self, gui: &mut Gui, host: &RecordingHost, t: &str) {
            self.frame(gui, host, vec![egui::Event::Text(t.to_string())]);
        }
    }

    /// Центр поля значения ручки `slot` в строке из `n` слотов.
    fn value_box(n: i32, slot: i32) -> (f32, f32) {
        let mut row = Row::default();
        row.begin(n);
        let mut cx = 0;
        for _ in 0..=slot {
            cx = row.next().0;
        }
        (cx as f32, (ROW_TOP + 62) as f32)
    }

    fn editing_slot(gui: &Gui) -> Option<(usize, i32)> {
        gui.state.editing.as_ref().map(|e| (e.page, e.slot))
    }

    #[test]
    fn typing_a_value_sets_the_parameter() {
        let params = Arc::new(WsParams::default());
        let mut gui = test_gui(params.clone());
        let host = RecordingHost::default();
        let mut d = Driver::default();
        d.frame(&mut gui, &host, vec![]);

        // Страница Filter: 7 слотов, MAX — пятый (индекс 4).
        let (x, y) = value_box(7, 4);
        d.click(&mut gui, &host, x, y);
        assert_eq!(editing_slot(&gui), Some((0, 4)));
        d.text(&mut gui, &host, "2.5k");
        assert_eq!(
            gui.state.editing.as_ref().map(|e| e.text.as_str()),
            Some("2.5k")
        );
        d.key(&mut gui, &host, egui::Key::Enter, false);
        assert!(gui.state.editing.is_none());

        let sets = host.sets.lock().map(|s| s.clone()).unwrap_or_default();
        let (name, v) = sets.last().cloned().expect("значение отправлено хосту");
        assert_eq!(name, "Filter Max");
        assert!((params.filter.f_max.preview_plain(v) - 2500.0).abs() < 1.0);
    }

    #[test]
    fn tab_escape_and_bad_input() {
        let params = Arc::new(WsParams::default());
        let mut gui = test_gui(params);
        let host = RecordingHost::default();
        let mut d = Driver::default();
        d.frame(&mut gui, &host, vec![]);

        let (x, y) = value_box(7, 3);
        d.click(&mut gui, &host, x, y);
        assert_eq!(editing_slot(&gui), Some((0, 3)));
        // Tab без правки: значение не отправляется, фокус на следующей ручке.
        d.key(&mut gui, &host, egui::Key::Tab, false);
        d.frame(&mut gui, &host, vec![]);
        assert_eq!(editing_slot(&gui), Some((0, 4)));
        // Shift+Tab ×2 — назад на переключатель SLOPE (слот 2).
        d.key(&mut gui, &host, egui::Key::Tab, true);
        d.frame(&mut gui, &host, vec![]);
        d.key(&mut gui, &host, egui::Key::Tab, true);
        d.frame(&mut gui, &host, vec![]);
        assert_eq!(editing_slot(&gui), Some((0, 2)));
        // Мусор: ввод остаётся открытым, внизу сообщение.
        d.text(&mut gui, &host, "zzz");
        d.key(&mut gui, &host, egui::Key::Enter, false);
        assert_eq!(editing_slot(&gui), Some((0, 2)));
        assert!(gui
            .state
            .notice
            .as_ref()
            .is_some_and(|(n, _)| n.starts_with("BAD VALUE")));
        d.key(&mut gui, &host, egui::Key::Escape, false);
        assert!(gui.state.editing.is_none());
        assert!(host.sets.lock().map(|s| s.is_empty()).unwrap_or(false));

        // Tab с последней ручки уходит на следующую страницу.
        let (x, y) = value_box(7, 6);
        d.click(&mut gui, &host, x, y);
        d.key(&mut gui, &host, egui::Key::Tab, false);
        d.frame(&mut gui, &host, vec![]);
        assert_eq!(gui.state.page, 1);
        assert_eq!(editing_slot(&gui), Some((1, 0)));
        // Щелчок мимо поля отменяет ввод.
        d.click(&mut gui, &host, 300.0, 140.0);
        assert!(gui.state.editing.is_none());
    }

    /// Enter на переключателе записывает введённое значение и не крутит
    /// его дальше (egui считает Enter на фокусе щелчком).
    #[test]
    fn typing_into_a_switch_does_not_cycle() {
        let params = Arc::new(WsParams::default());
        let mut gui = test_gui(params);
        let host = RecordingHost::default();
        let mut d = Driver::default();
        d.frame(&mut gui, &host, vec![]);
        // Значение MIN (слот 3), Shift+Tab — переключатель SLOPE (слот 2).
        let (x, y) = value_box(7, 3);
        d.click(&mut gui, &host, x, y);
        d.key(&mut gui, &host, egui::Key::Tab, true);
        d.frame(&mut gui, &host, vec![]);
        assert_eq!(editing_slot(&gui), Some((0, 2)));
        d.text(&mut gui, &host, "12");
        d.key(&mut gui, &host, egui::Key::Enter, false);
        assert!(gui.state.editing.is_none());
        let sets = host.sets.lock().map(|s| s.clone()).unwrap_or_default();
        assert_eq!(sets.len(), 1, "{sets:?}");
        assert_eq!(
            sets.first().map(|(n, v)| (n.as_str(), *v)),
            Some(("Filter Slope", 0.0))
        );
    }

    #[test]
    fn full_band_mode_names_the_low_curve_vol() {
        let params = Arc::new(WsParams::default());
        assert_eq!(curve_label(&params, 0, "LOW"), "LOW");
        unsafe {
            params.mode.as_ptr()._internal_set_normalized_value(0.0);
        }
        assert_eq!(params.mode.value(), BandMode::Single);
        assert_eq!(curve_label(&params, 0, "LOW"), "VOL");
        assert_eq!(curve_label(&params, 1, "MID"), "MID");
    }

    #[test]
    fn zoom_menu_opens_and_closes() {
        let params = Arc::new(WsParams::default());
        let mut gui = test_gui(params);
        let host = RecordingHost::default();
        let mut d = Driver::default();
        d.frame(&mut gui, &host, vec![]);
        d.click(&mut gui, &host, 546.0, 361.0);
        assert!(gui.state.zoom_menu);
        // Пункт «150%» — верхний в меню.
        let top = 353 - ZOOMS.len() as i32 * 16 - 2;
        d.click(&mut gui, &host, 546.0, (top + 7) as f32);
        assert!(!gui.state.zoom_menu);
        assert_eq!(gui.state.params.editor_zoom.load(Ordering::Relaxed), 150);
        let (w, h) = zoom_size(150);
        assert!(d
            .commands
            .contains(&egui::ViewportCommand::InnerSize(egui::vec2(
                w as f32, h as f32
            ))));
        d.click(&mut gui, &host, 546.0, 361.0);
        assert!(gui.state.zoom_menu);
        d.click(&mut gui, &host, 300.0, 140.0);
        assert!(!gui.state.zoom_menu);
    }

    /// Регрессия: закрыть окно в Live и открыть снова — редактор был пустым,
    /// т.к. текстура LCD оставалась в egui-контексте закрытого окна.
    #[test]
    fn reopened_window_gets_its_own_texture() {
        let params = Arc::new(WsParams::default());
        let mut gui = test_gui(params);
        let host = RecordingHost::default();
        let known = |ctx: &egui::Context, id: Option<egui::TextureId>| {
            id.is_some_and(|id| ctx.tex_manager().read().meta(id).is_some())
        };

        let mut first = Driver::default();
        on_open(&first.ctx, &mut gui);
        first.frame(&mut gui, &host, vec![]);
        assert!(known(&first.ctx, gui.lcd.texture_id()));

        // Повторное открытие без сброса воспроизводит баг: текстура чужая.
        let mut stale = Driver::default();
        stale.frame(&mut gui, &host, vec![]);
        assert!(!known(&stale.ctx, gui.lcd.texture_id()));

        // Как делает nice_plug_egui: новый контекст + build-колбэк.
        gui.state.zoom_menu = true;
        let mut second = Driver::default();
        on_open(&second.ctx, &mut gui);
        second.frame(&mut gui, &host, vec![]);
        assert!(known(&second.ctx, gui.lcd.texture_id()));
        assert!(!gui.state.zoom_menu);
    }

    /// Масштаб сохраняется в проекте; окно открывается в 100 % и в первом
    /// кадре просит хост о сохранённом размере.
    #[test]
    fn saved_zoom_is_applied_on_open() {
        let params = Arc::new(WsParams::default());
        params.editor_zoom.store(125, Ordering::Relaxed);
        let mut gui = test_gui(params.clone());
        let host = RecordingHost::default();
        let mut d = Driver::default();
        on_open(&d.ctx, &mut gui);
        d.frame(&mut gui, &host, vec![]);
        d.frame(&mut gui, &host, vec![]);
        let (w, h) = zoom_size(125);
        let resize = egui::ViewportCommand::InnerSize(egui::vec2(w as f32, h as f32));
        assert_eq!(d.commands.iter().filter(|c| **c == resize).count(), 1);

        // 100 % — окно уже нужного размера, хост не трогаем.
        params.editor_zoom.store(100, Ordering::Relaxed);
        let mut d = Driver::default();
        on_open(&d.ctx, &mut gui);
        d.frame(&mut gui, &host, vec![]);
        assert!(!d
            .commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::InnerSize(_))));
    }

    #[test]
    fn plate_matches_size() {
        assert_eq!(PLATE.len(), (PLATE_W * PLATE_H) as usize);
    }

    #[test]
    fn rows_fit_screen() {
        for n in 1..=11 {
            let mut r = Row::default();
            r.begin(n);
            let (first, w) = r.next();
            for _ in 1..n {
                r.next();
            }
            let last = r.x0 + (n - 1) * r.w + r.w / 2;
            assert!(first - w / 2 >= 10 && last + w / 2 <= 570, "n={n}");
        }
    }

    /// Рендер превью редактора (как Inspect в Phosphor Kick):
    /// `cargo test -p wavesculpt --lib render_preview -- --ignored`
    /// пишет `target/preview-*.ppm` (2×, со сканлайнами).
    #[test]
    #[ignore]
    fn render_preview() {
        let params = Arc::new(WsParams::default());
        let mut gui = test_gui(params.clone());
        let transport = gui.state.transport.clone();
        transport.tempo.store(128.0);
        transport.phase.store(0.62);
        transport.envelope.store(0.58);
        transport.playing.store(true, Ordering::Relaxed);
        // Синтетический сигнал: синус под огибающей кривой Low до текущей фазы.
        let bins = crate::scope::SCOPE_BINS;
        let curve = params.curves.read().ok().and_then(|b| b.curve(0).cloned());
        for (i, bin) in gui
            .state
            .screen
            .bins
            .iter_mut()
            .enumerate()
            .take(bins * 62 / 100)
        {
            let ph = i as f32 / bins as f32;
            let g = curve.as_ref().map_or(1.0, |c| c.eval(ph));
            let a = 0.55 + 0.25 * (ph * 37.0).sin().abs();
            *bin = Some(ScopePacket {
                phase: ph,
                dry_min: -a,
                dry_max: a,
                wet_min: -a * g,
                wet_max: a * g,
                env: [g; NUM_BANDS],
                aux: [f32::NAN; crate::scope::NUM_AUX],
            });
        }

        let host = RecordingHost::default();
        let setter = ParamSetter::new(&host);
        let ctx = egui::Context::default();
        let size = egui::vec2(
            (LCD_W as u32 * LCD_SCALE) as f32,
            (LCD_H as u32 * LCD_SCALE) as f32,
        );
        for (name, band, page) in [
            ("module", 0usize, 0usize),
            ("filter", FILTER_CURVE, 0),
            ("trigger", 0, 2),
            ("typing", FILTER_CURVE, 0),
        ] {
            gui.state.selected_band = band;
            gui.state.page = page;
            if name == "typing" {
                // Ввод «2.5k» в MAX фильтра + открытое меню масштаба.
                gui.state.editing = Some(Editing {
                    page: 0,
                    band: FILTER_CURVE,
                    slot: 4,
                    text: "2.5k".to_string(),
                    fresh: false,
                    started: true,
                });
                gui.state.zoom_menu = true;
            }
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| frame(ui, &setter, &mut gui));
            out.textures_delta.clear();
            let img = gui.lcd.image();
            let (w, h) = (img.size[0], img.size[1]);
            let mut out = format!("P6\n{} {}\n255\n", w * 2, h * 2).into_bytes();
            for y in 0..h {
                for half in 0..2 {
                    for x in 0..w {
                        let c = img.pixels[y * w + x];
                        let k = if half == 1 { 222u16 } else { 255 };
                        for ch in [c.r(), c.g(), c.b()] {
                            let v = (ch as u16 * k / 255) as u8;
                            out.extend_from_slice(&[v, v]);
                        }
                    }
                }
            }
            // Каждый пиксель по X продублирован внутри цикла каналов —
            // переставляем в RGBRGB.
            let header_len = format!("P6\n{} {}\n255\n", w * 2, h * 2).len();
            let mut fixed = out[..header_len].to_vec();
            for px in out[header_len..].chunks(6) {
                if let [r, _, g, _, b, _] = px {
                    fixed.extend_from_slice(&[*r, *g, *b, *r, *g, *b]);
                }
            }
            let path = format!("{}/target/preview-{}.ppm", env!("CARGO_MANIFEST_DIR"), name);
            std::fs::write(&path, fixed).expect("write preview");
        }
    }
}
