//! Осциллограф + интерактивный редактор кривой LFO, отрисованные в LCD-растр.
//!
//! Система координат (логические LCD-пиксели):
//! * X: фаза цикла LFO `0..1` → `r.left()..r.right()`.
//! * Кривая LFO: значение `0..1` → `r.bottom()..r.top()`.
//! * Волна: амплитуда `−1..1` → симметрично вокруг центральной линии.

use nih_plug_egui::egui::{pos2, Pos2, Rect, Response};

use super::lcd::{Lcd, DIM, FAINT, FULL};
use super::EditorState;
use crate::curve::{
    Curve, CurveNode, CRUSH_CURVE, DRIVE_CURVE, FILTER_CURVE, NUM_BANDS, NUM_CURVES, PAN_CURVE,
    WIDTH_CURVE,
};
use crate::scope::{ScopePacket, AUX_CRUSH, AUX_DRIVE, AUX_FILTER, AUX_PAN, AUX_WIDTH, SCOPE_BINS};
use crate::BandMode;

const PAD: f32 = 6.0;
const HIT_R: f32 = 6.0;
const GRID_DIVISIONS: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragTarget {
    Node(usize),
    Handle(usize),
}

/// Отображение «нормированные координаты ↔ LCD» для области графика.
#[derive(Clone, Copy)]
struct Mapper {
    r: Rect,
}

impl Mapper {
    fn new(area: Rect) -> Self {
        Self {
            r: area.shrink(PAD),
        }
    }
    #[inline]
    fn x(&self, phase: f32) -> f32 {
        self.r.left() + phase * self.r.width()
    }
    #[inline]
    fn lfo(&self, phase: f32, value: f32) -> Pos2 {
        pos2(self.x(phase), self.r.bottom() - value * self.r.height())
    }
    #[inline]
    fn lfo_px(&self, phase: f32, value: f32) -> (i32, i32) {
        let p = self.lfo(phase, value);
        (p.x.round() as i32, p.y.round() as i32)
    }
    #[inline]
    fn amp_y(&self, amp: f32) -> i32 {
        let a = if amp.is_finite() {
            amp.clamp(-1.2, 1.2)
        } else {
            0.0
        };
        (self.r.center().y - a * 0.5 * self.r.height() / 1.2).round() as i32
    }
    /// LCD → (фаза, значение LFO), с ограничением в `[0, 1]`.
    #[inline]
    fn inverse(&self, p: Pos2) -> (f32, f32) {
        let x = ((p.x - self.r.left()) / self.r.width().max(1.0)).clamp(0.0, 1.0);
        let y = ((self.r.bottom() - p.y) / self.r.height().max(1.0)).clamp(0.0, 1.0);
        (x, y)
    }
    fn columns(&self) -> std::ops::Range<i32> {
        self.r.left().round() as i32..self.r.right().round() as i32 + 1
    }
    fn phase_of(&self, col: i32) -> f32 {
        ((col as f32 - self.r.left()) / self.r.width().max(1.0)).clamp(0.0, 1.0)
    }
}

/// Рисует график в `area` (LCD-координаты). `pointer` — позиция мыши в
/// LCD-координатах. Возвращает координаты (x, y) узла/ручки под курсором или
/// перетаскиваемого — для строки-индикатора.
pub fn draw(
    lcd: &mut Lcd,
    area: Rect,
    resp: &Response,
    pointer: Option<Pos2>,
    state: &mut EditorState,
) -> Option<(f32, f32)> {
    let m = Mapper::new(area);
    draw_grid(lcd, &m);
    draw_waveform(lcd, &m, state);

    let band = state.selected_band.min(NUM_CURVES - 1);
    let mut readout = None;
    let mut changed = false;
    if let Ok(mut bank) = state.params.curves.write() {
        if let Some(curve) = bank.curve_mut(band) {
            changed = handle_input(resp, pointer, &m, curve, &mut state.drag);
        }
        // Остальные кривые — редкими точками, выбранная — сплошной линией.
        for i in (0..NUM_CURVES).filter(|i| *i != band) {
            if let Some(curve) = bank.curve(i) {
                for col in m.columns().step_by(3) {
                    let (x, y) = m.lfo_px(m.phase_of(col), curve.eval(m.phase_of(col)));
                    lcd.add(x, y, FAINT);
                }
            }
        }
        if let Some(curve) = bank.curve(band) {
            let hover = pointer.and_then(|p| hit_test(&m, curve, p));
            draw_curve_editor(lcd, &m, curve, state.drag.or(hover));
            readout = state.drag.or(hover).and_then(|t| match t {
                DragTarget::Node(i) => curve.nodes.get(i).map(|n| (n.x, n.y)),
                DragTarget::Handle(i) => curve.control_point(i),
            });
        }
        if changed {
            if let Ok(mut input) = state.lut_in.lock() {
                input.input_buffer_mut().bake_from(&bank);
                input.publish();
            }
        }
    }

    draw_envelopes(lcd, &m, state);

    // Плейхед: пунктир + маркер-треугольник сверху.
    let phase = state.transport.phase.load().rem_euclid(1.0);
    let x = m.x(phase).round() as i32;
    let (top, bottom) = (area.top() as i32, area.bottom() as i32);
    for y in (top..bottom).step_by(2) {
        lcd.add(x, y, FULL);
    }
    for i in 0..3 {
        lcd.fill(x - 2 + i, top + i, 5 - 2 * i, 1, FULL);
    }
    readout
}

fn draw_grid(lcd: &mut Lcd, m: &Mapper) {
    let (top, bottom) = (m.r.top().round() as i32, m.r.bottom().round() as i32);
    for i in 0..=GRID_DIVISIONS {
        let x = m.x(i as f32 / GRID_DIVISIONS as f32).round() as i32;
        let step = if i % 4 == 0 { 2 } else { 6 };
        for y in (top..=bottom).step_by(step) {
            lcd.add(x, y, FAINT);
        }
    }
    for v in [0.0f32, 0.5, 1.0] {
        let y = m.lfo_px(0.0, v).1;
        for x in m.columns().step_by(4) {
            lcd.add(x, y, FAINT);
        }
    }
}

/// min/max бинов экрана, попадающих в столбец LCD; `None` — данных нет.
fn column_bins<'a>(
    m: &Mapper,
    state: &'a EditorState,
    col: i32,
) -> impl Iterator<Item = &'a ScopePacket> {
    let a = m.phase_of(col);
    let b = m.phase_of(col + 1);
    let i0 = ((a * SCOPE_BINS as f32) as usize).min(SCOPE_BINS - 1);
    let i1 = ((b * SCOPE_BINS as f32).ceil() as usize).clamp(i0 + 1, SCOPE_BINS);
    state
        .screen
        .bins
        .get(i0..i1)
        .unwrap_or(&[])
        .iter()
        .flatten()
}

fn draw_waveform(lcd: &mut Lcd, m: &Mapper, state: &EditorState) {
    let mut prev: Option<(i32, i32)> = None;
    for col in m.columns() {
        let mut agg: Option<(f32, f32, f32, f32)> = None;
        for p in column_bins(m, state, col) {
            let a = agg.get_or_insert((p.dry_min, p.dry_max, p.wet_min, p.wet_max));
            a.0 = a.0.min(p.dry_min);
            a.1 = a.1.max(p.dry_max);
            a.2 = a.2.min(p.wet_min);
            a.3 = a.3.max(p.wet_max);
        }
        let Some((dmin, dmax, wmin, wmax)) = agg else {
            prev = None;
            continue;
        };
        // Dry: точечный силуэт на чётных столбцах.
        if col % 2 == 0 {
            lcd.add(col, m.amp_y(dmax), DIM);
            lcd.add(col, m.amp_y(dmin), DIM);
        }
        // Wet: сплошной контур + разреженная «растровая» заливка.
        let (top, bot) = (m.amp_y(wmax), m.amp_y(wmin));
        if col % 2 == 0 {
            for y in (top + 1)..bot {
                if (y + col / 2) % 3 == 0 {
                    lcd.add(col, y, FAINT);
                }
            }
        }
        let (pt, pb) = prev.unwrap_or((top, bot));
        for y in pt.min(top)..=pt.max(top) {
            lcd.add(col, y, 200);
        }
        for y in pb.min(bot)..=pb.max(bot) {
            lcd.add(col, y, 200);
        }
        prev = Some((top, bot));
    }
}

fn draw_curve_editor(lcd: &mut Lcd, m: &Mapper, curve: &Curve, active: Option<DragTarget>) {
    let mut prev: Option<(i32, i32)> = None;
    for col in m.columns() {
        let ph = m.phase_of(col);
        let p = m.lfo_px(ph, curve.eval(ph));
        if let Some(q) = prev {
            lcd.line(q.0, q.1, p.0, p.1, FULL, 0);
        }
        prev = Some(p);
    }

    // Ручки Безье: пунктир к концам сегмента + квадрат 5×5.
    for i in 0..curve.nodes.len().saturating_sub(1) {
        let (Some(a), Some(b), Some((cx, cy))) = (
            curve.nodes.get(i),
            curve.nodes.get(i + 1),
            curve.control_point(i),
        ) else {
            continue;
        };
        let c = m.lfo_px(cx, cy);
        let pa = m.lfo_px(a.x, a.y);
        let pb = m.lfo_px(b.x, b.y);
        lcd.line(pa.0, pa.1, c.0, c.1, DIM, 2);
        lcd.line(c.0, c.1, pb.0, pb.1, DIM, 2);
        lcd.fill(c.0 - 2, c.1 - 2, 5, 5, 0);
        if active == Some(DragTarget::Handle(i)) {
            lcd.fill(c.0 - 2, c.1 - 2, 5, 5, FULL);
        } else {
            lcd.frame(c.0 - 2, c.1 - 2, 5, 5, FULL);
        }
    }
    // Узлы: квадрат 9×9 с «бумажной» серединой, активный — с точкой.
    for (i, n) in curve.nodes.iter().enumerate() {
        let (x, y) = m.lfo_px(n.x, n.y);
        lcd.fill(x - 4, y - 4, 9, 9, 0);
        lcd.frame(x - 4, y - 4, 9, 9, FULL);
        if active == Some(DragTarget::Node(i)) {
            lcd.fill(x - 2, y - 2, 5, 5, FULL);
        }
    }
}

fn hit_test(m: &Mapper, curve: &Curve, pos: Pos2) -> Option<DragTarget> {
    let mut best: Option<(f32, DragTarget)> = None;
    let mut consider = |d: f32, t: DragTarget| {
        if d <= HIT_R && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, t));
        }
    };
    for (i, n) in curve.nodes.iter().enumerate() {
        consider(m.lfo(n.x, n.y).distance(pos), DragTarget::Node(i));
    }
    // Узлы приоритетнее ручек: ручкам «штраф» в 1 px.
    for i in 0..curve.nodes.len().saturating_sub(1) {
        if let Some((cx, cy)) = curve.control_point(i) {
            consider(m.lfo(cx, cy).distance(pos) + 1.0, DragTarget::Handle(i));
        }
    }
    best.map(|(_, t)| t)
}

/// Обрабатывает мышь. Возвращает `true`, если кривая изменилась.
fn handle_input(
    resp: &Response,
    pointer: Option<Pos2>,
    m: &Mapper,
    curve: &mut Curve,
    drag: &mut Option<DragTarget>,
) -> bool {
    let mut changed = false;

    if resp.drag_started() {
        *drag = pointer.and_then(|p| hit_test(m, curve, p));
    }

    if resp.dragged() {
        if let (Some(target), Some(p)) = (*drag, pointer) {
            let (px, py) = m.inverse(p);
            let last = curve.nodes.len().saturating_sub(1);
            match target {
                DragTarget::Node(i) => {
                    // X ограничен соседями; крайние узлы закреплены по X и
                    // двигаются по Y синхронно (цикл бесшовен).
                    let lo = if i == 0 {
                        0.0
                    } else {
                        curve.nodes.get(i - 1).map_or(0.0, |n| n.x)
                    };
                    let hi = curve.nodes.get(i + 1).map_or(1.0, |n| n.x);
                    if let Some(n) = curve.nodes.get_mut(i) {
                        n.y = py;
                        if i != 0 && i != last {
                            n.x = px.clamp(lo, hi);
                        }
                    }
                    if i == 0 || i == last {
                        if let Some(n) = curve.nodes.get_mut(0) {
                            n.y = py;
                        }
                        if let Some(n) = curve.nodes.get_mut(last) {
                            n.y = py;
                        }
                    }
                    changed = true;
                }
                DragTarget::Handle(i) => {
                    let ends = curve
                        .nodes
                        .get(i)
                        .copied()
                        .zip(curve.nodes.get(i + 1).copied());
                    if let (Some((a, b)), Some(n)) = (ends, curve.nodes.get_mut(i)) {
                        let dx = b.x - a.x;
                        let dy = b.y - a.y;
                        if dx.abs() > 1.0e-5 {
                            n.u = ((px - a.x) / dx).clamp(0.0, 1.0);
                        }
                        if dy.abs() > 1.0e-4 {
                            n.v = ((py - a.y) / dy).clamp(0.0, 1.0);
                        }
                        changed = true;
                    }
                }
            }
        }
    }

    if resp.drag_stopped() {
        *drag = None;
    }

    if resp.double_clicked() {
        if let Some(p) = pointer {
            match hit_test(m, curve, p) {
                Some(DragTarget::Handle(i)) => {
                    if let Some(n) = curve.nodes.get_mut(i) {
                        n.u = 0.5;
                        n.v = 0.5;
                        changed = true;
                    }
                }
                Some(DragTarget::Node(_)) => {}
                None => {
                    let (px, py) = m.inverse(p);
                    let idx = curve
                        .nodes
                        .iter()
                        .position(|n| n.x > px)
                        .unwrap_or(curve.nodes.len());
                    if idx > 0 && idx < curve.nodes.len() {
                        curve.nodes.insert(idx, CurveNode::new(px, py));
                        changed = true;
                    }
                }
            }
        }
    }

    if resp.secondary_clicked() {
        if let Some(p) = pointer {
            let last = curve.nodes.len().saturating_sub(1);
            match hit_test(m, curve, p) {
                Some(DragTarget::Node(i)) if i != 0 && i != last => {
                    curve.nodes.remove(i);
                    changed = true;
                }
                Some(DragTarget::Handle(i)) => {
                    if let Some(n) = curve.nodes.get_mut(i) {
                        n.u = 0.5;
                        n.v = 0.5;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }

    if changed {
        curve.normalize();
    }
    changed
}

/// Реальная (сглаженная) огибающая из аудио-потока поверх кривой: выбранная —
/// точка через столбец, остальные полосы — реже и тусклее. Для вкладок
/// Filter / Drive / Crush / Pan / Width — траектория соответствующего модуля.
fn draw_envelopes(lcd: &mut Lcd, m: &Mapper, state: &EditorState) {
    let aux = match state.selected_band {
        FILTER_CURVE => Some(AUX_FILTER),
        DRIVE_CURVE => Some(AUX_DRIVE),
        CRUSH_CURVE => Some(AUX_CRUSH),
        PAN_CURVE => Some(AUX_PAN),
        WIDTH_CURVE => Some(AUX_WIDTH),
        _ => None,
    };
    if let Some(k) = aux {
        dotted_trace(lcd, m, state, 2, FULL, |p| p.aux.get(k).copied());
        return;
    }
    let active_bands = if state.params.mode.value() == BandMode::Three {
        NUM_BANDS
    } else {
        1
    };
    for b in 0..active_bands {
        let selected = b == state.selected_band || active_bands == 1;
        let (step, v) = if selected { (2, FULL) } else { (4, DIM) };
        dotted_trace(lcd, m, state, step, v, |p| p.env.get(b).copied());
    }
}

fn dotted_trace(
    lcd: &mut Lcd,
    m: &Mapper,
    state: &EditorState,
    step: usize,
    v: u8,
    value: impl Fn(&ScopePacket) -> Option<f32>,
) {
    for col in m.columns().step_by(step) {
        let mut sum = 0.0;
        let mut n = 0;
        for p in column_bins(m, state, col) {
            if let Some(g) = value(p).filter(|g| g.is_finite()) {
                sum += g;
                n += 1;
            }
        }
        if n > 0 {
            let (x, y) = m.lfo_px(m.phase_of(col), (sum / n as f32).clamp(0.0, 1.0));
            lcd.add(x, y, v);
            lcd.add(x, y + 1, v / 2);
        }
    }
}
