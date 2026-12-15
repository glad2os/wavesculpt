//! Rack — цепочка модулей с переставляемым порядком.
//!
//! **Порядок** — фиксированный массив `[ModuleId; 6]`. Между GUI и аудио-потоком
//! он передаётся одним `AtomicU32` (6 × 3 бита + флаг валидности): GUI пишет
//! упакованное значение, аудио-поток раз в `process()` читает его и распаковывает
//! на стеке. Ни аллокаций, ни блокировок; некорректное значение (не перестановка)
//! отбрасывается — порядок остаётся прежним. Тот же `AtomicU32` сохраняется в
//! состоянии проекта (`#[persist]`).
//!
//! **Смена порядка без щелчка.** Мгновенная перестановка нелинейных и
//! стейтфул-модулей = разрыв сигнала. Поэтому эффективный Mix всей цепи
//! плавно (5 мс) уходит в 0 — выход становится чистым входом, — на границе
//! куска порядок меняется, и Mix так же плавно возвращается. Это кроссфейд
//! «цепь → dry → новая цепь» за 10 мс, без провала громкости.
//!
//! **Выход и осциллограф.** Global Mix / Output и сбор данных осциллографа
//! выполняются здесь, ПОСЛЕ всей цепи, а не внутри какого-либо модуля:
//! dry = вход плагина, wet = выход последнего модуля (после Mix и Output),
//! огибающие полос — итоговые гейны VolumeShaper, где бы он ни стоял.
//!
//! **Width.** Пополосная ширина использует LR4-кроссовер VolumeShaper (второй
//! кроссовер не нужен), поэтому физически выполняется в слоте Volume.
//! Слот Stereo — это PanShaper.

use rtrb::Producer;
use std::sync::atomic::{AtomicU32, Ordering};
use wide::f32x4;

use crate::curve::{LfoTables, NUM_BANDS};
use crate::dsp::crush::{CrushParams, CrushShaper};
use crate::dsp::drive::{DriveParams, DriveShaper};
use crate::dsp::filtershaper::{FilterParams, FilterShaper};
use crate::dsp::pan::{PanParams, PanShaper};
use crate::dsp::shaper::{Block, SubBlockParams, VolumeShaper, SUB_BLOCK};
use crate::dsp::timeshaper::{TimeParams, TimeShaper};
use crate::dsp::width::{WidthParams, WidthShaper};
use crate::scope::{
    ScopeCollector, ScopePacket, AUX_CRUSH, AUX_DRIVE, AUX_FILTER, AUX_PAN, AUX_WIDTH, NUM_AUX,
};

// ───────────────────────────── Порядок ─────────────────────────────

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleId {
    Time = 0,
    Drive = 1,
    Crush = 2,
    Filter = 3,
    Stereo = 4,
    Volume = 5,
}

pub const NUM_MODULES: usize = 6;
pub type RackOrder = [ModuleId; NUM_MODULES];

pub const DEFAULT_ORDER: RackOrder = [
    ModuleId::Time,
    ModuleId::Drive,
    ModuleId::Crush,
    ModuleId::Filter,
    ModuleId::Stereo,
    ModuleId::Volume,
];

impl ModuleId {
    pub const ALL: RackOrder = DEFAULT_ORDER;

    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => ModuleId::Time,
            1 => ModuleId::Drive,
            2 => ModuleId::Crush,
            3 => ModuleId::Filter,
            4 => ModuleId::Stereo,
            5 => ModuleId::Volume,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            ModuleId::Time => "Time",
            ModuleId::Drive => "Drive",
            ModuleId::Crush => "Crush",
            ModuleId::Filter => "Filter",
            ModuleId::Stereo => "Pan",
            ModuleId::Volume => "Volume+Width",
        }
    }
}

const SLOT_BITS: u32 = 3;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;
/// Флаг «значение записано» — 0 (несохранённый проект) даёт порядок по умолчанию.
const VALID: u32 = 1 << 31;

pub fn pack_order(order: &RackOrder) -> u32 {
    order.iter().enumerate().fold(VALID, |acc, (i, m)| {
        acc | ((*m as u32) << (i as u32 * SLOT_BITS))
    })
}

/// Распаковка с проверкой, что это перестановка всех модулей.
pub fn unpack_order(v: u32) -> Option<RackOrder> {
    if v & VALID == 0 {
        return None;
    }
    let mut order = DEFAULT_ORDER;
    let mut seen = 0u32;
    for (i, slot) in order.iter_mut().enumerate() {
        let id = ModuleId::from_u8(((v >> (i as u32 * SLOT_BITS)) & SLOT_MASK) as u8)?;
        seen |= 1 << id as u32;
        *slot = id;
    }
    (seen == (1 << NUM_MODULES) - 1).then_some(order)
}

/// Порядок для аудио-потока: из атомика, иначе по умолчанию.
#[inline]
pub fn load_order(shared: &AtomicU32) -> RackOrder {
    unpack_order(shared.load(Ordering::Acquire)).unwrap_or(DEFAULT_ORDER)
}

/// Перестановка соседних слотов (GUI).
pub fn swap_slots(shared: &AtomicU32, a: usize, b: usize) {
    let mut order = load_order(shared);
    if a < NUM_MODULES && b < NUM_MODULES {
        order.swap(a, b);
        shared.store(pack_order(&order), Ordering::Release);
    }
}

// ───────────────────────────── Rack ─────────────────────────────

pub struct PieceParams<'a> {
    pub time: TimeParams,
    pub drive: DriveParams,
    pub crush: CrushParams,
    pub filter: FilterParams,
    pub pan: PanParams,
    pub width: WidthParams,
    pub volume: SubBlockParams,
    /// Глобальные Mix и Output на выходе всей цепи (по сэмплам).
    pub mix: &'a Block,
    pub out_gain: &'a Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fade {
    Idle,
    Out,
    In,
}

const REORDER_FADE_MS: f32 = 5.0;

pub struct Rack {
    pub time: Option<Box<TimeShaper>>,
    pub drive: DriveShaper,
    pub crush: CrushShaper,
    pub filter: FilterShaper,
    pub pan: Option<Box<PanShaper>>,
    pub width: WidthShaper,
    pub volume: VolumeShaper,
    pub scope: ScopeCollector,

    order: RackOrder,
    pending: Option<RackOrder>,
    fade: Fade,
    fade_gain: f32,
    fade_step: f32,

    /// Вход Rack для осциллографа (как есть).
    dry: [Block; 2],
    /// Вход Rack для Global Mix: в режиме 3 полос VolumeShaper прогоняет его
    /// через те же all-pass, что и сумму полос, чтобы dry и wet совпадали по фазе.
    mix_dry: [Block; 2],
    wet: [Block; 2],
    mix_eff: Block,
}

impl Rack {
    /// Только из `activate()`: кольцевые буферы Time/Pan (МиБ) выделяются здесь.
    pub fn new(sample_rate: f32) -> Self {
        let mut r = Self::placeholder(sample_rate);
        r.time = Some(Box::new(TimeShaper::new(sample_rate.max(1.0))));
        r.pan = Some(Box::new(PanShaper::new(sample_rate.max(1.0))));
        r
    }

    /// Лёгкая заглушка до `activate()`: без кольцевых буферов.
    pub fn placeholder(sample_rate: f32) -> Self {
        let sr = sample_rate.max(1.0);
        Self {
            time: None,
            drive: DriveShaper::new(sr),
            crush: CrushShaper::new(sr),
            filter: FilterShaper::new(sr),
            pan: None,
            width: WidthShaper::new(sr),
            volume: VolumeShaper::new(sr),
            scope: ScopeCollector::default(),
            order: DEFAULT_ORDER,
            pending: None,
            fade: Fade::Idle,
            fade_gain: 1.0,
            fade_step: 1.0 / (REORDER_FADE_MS * 0.001 * sr),
            dry: [[0.0; SUB_BLOCK]; 2],
            mix_dry: [[0.0; SUB_BLOCK]; 2],
            wet: [[0.0; SUB_BLOCK]; 2],
            mix_eff: [1.0; SUB_BLOCK],
        }
    }

    pub fn order(&self) -> RackOrder {
        self.order
    }

    /// Мгновенно (без фейда) — после загрузки состояния.
    pub fn set_order_immediate(&mut self, order: RackOrder) {
        self.order = order;
        self.pending = None;
        self.fade = Fade::Idle;
        self.fade_gain = 1.0;
    }

    /// Запросить новый порядок (из `process()`): применится через фейд.
    #[inline]
    pub fn request_order(&mut self, order: RackOrder) {
        let target = self.pending.unwrap_or(self.order);
        if order == target {
            return;
        }
        if order == self.order && self.fade == Fade::Out {
            // Вернули прежний порядок, пока шёл fade-out: просто поднимаемся обратно.
            self.pending = None;
            self.fade = Fade::In;
            return;
        }
        self.pending = Some(order);
        self.fade = Fade::Out;
    }

    pub fn reset(&mut self) {
        if let Some(t) = self.time.as_mut() {
            t.reset();
        }
        self.drive.reset();
        self.crush.reset();
        self.filter.reset();
        if let Some(p) = self.pan.as_mut() {
            p.reset();
        }
        self.width.reset();
        self.volume.reset();
        self.scope = ScopeCollector::default();
    }

    /// Один кусок (≤ 64 сэмпла) через всю цепь в текущем порядке.
    pub fn process_piece(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &PieceParams,
        tables: &LfoTables,
        scope_tx: Option<&mut Producer<ScopePacket>>,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        let (Some(l), Some(r)) = (l.get_mut(..len), r.get_mut(..len)) else {
            return;
        };
        if len == 0 {
            return;
        }

        // На границе куска: если fade-out закончился — меняем порядок.
        if self.fade == Fade::Out && self.fade_gain <= 0.0 {
            if let Some(o) = self.pending.take() {
                self.order = o;
            }
            self.fade = Fade::In;
        }

        // 0. Dry = вход плагина (для Global Mix и осциллографа).
        let [dry_l, dry_r] = &mut self.dry;
        dry_l.iter_mut().zip(l.iter()).for_each(|(d, s)| *d = *s);
        dry_r.iter_mut().zip(r.iter()).for_each(|(d, s)| *d = *s);
        let [mix_dry_l, mix_dry_r] = &mut self.mix_dry;
        mix_dry_l
            .iter_mut()
            .zip(l.iter())
            .for_each(|(d, s)| *d = *s);
        mix_dry_r
            .iter_mut()
            .zip(r.iter())
            .for_each(|(d, s)| *d = *s);

        // 1. Ширина готовится заранее: она нужна слоту Volume, где бы он ни стоял.
        let width_on = self.width.prepare(&p.width, tables, len);

        // 2. Цепь. `order` скопирован на стек — массив из 6 байт.
        let order = self.order;
        for module in order {
            match module {
                ModuleId::Time => {
                    if let Some(t) = self.time.as_mut() {
                        t.process_sub_block(l, r, &p.time, tables);
                    }
                }
                ModuleId::Drive => self.drive.process_sub_block(l, r, &p.drive, tables),
                ModuleId::Crush => self.crush.process_sub_block(l, r, &p.crush, tables),
                ModuleId::Filter => self.filter.process_sub_block(l, r, &p.filter, tables),
                ModuleId::Stereo => {
                    if let Some(s) = self.pan.as_mut() {
                        s.process_sub_block(l, r, &p.pan, tables);
                    }
                }
                ModuleId::Volume => {
                    let width = width_on.then(|| self.width.blocks());
                    let [md_l, md_r] = &mut self.mix_dry;
                    self.volume.process_sub_block(
                        l,
                        r,
                        &p.volume,
                        tables,
                        width,
                        Some([md_l, md_r]),
                    );
                }
            }
        }

        // 3. Фейд перестановки, свёрнутый в эффективный Mix.
        for (m, src) in self.mix_eff.iter_mut().zip(p.mix.iter()).take(len) {
            match self.fade {
                Fade::Out => self.fade_gain = (self.fade_gain - self.fade_step).max(0.0),
                Fade::In => {
                    self.fade_gain = (self.fade_gain + self.fade_step).min(1.0);
                }
                Fade::Idle => {}
            }
            *m = src * self.fade_gain;
        }
        if self.fade == Fade::In && self.fade_gain >= 1.0 {
            self.fade = Fade::Idle;
        }

        // 4. Global Mix / Output на выходе ВСЕЙ цепи (SIMD).
        let [wet_l, wet_r] = &mut self.wet;
        wet_l.iter_mut().zip(l.iter()).for_each(|(d, s)| *d = *s);
        wet_r.iter_mut().zip(r.iter()).for_each(|(d, s)| *d = *s);
        let [mix_dry_l, mix_dry_r] = &self.mix_dry;
        kernel_mix_out(wet_l, mix_dry_l, &self.mix_eff, p.out_gain);
        kernel_mix_out(wet_r, mix_dry_r, &self.mix_eff, p.out_gain);
        l.iter_mut().zip(wet_l.iter()).for_each(|(d, s)| *d = *s);
        r.iter_mut().zip(wet_r.iter()).for_each(|(d, s)| *d = *s);

        // 5. Осциллограф: dry = вход плагина, wet = выход всей цепи.
        self.collect_scope(
            len,
            p.volume.phase_start,
            p.volume.phase_inc,
            width_on,
            scope_tx,
        );
    }

    fn collect_scope(
        &mut self,
        len: usize,
        phase_start: f32,
        phase_inc: f32,
        width_on: bool,
        mut tx: Option<&mut Producer<ScopePacket>>,
    ) {
        let mut aux_env: [Option<&Block>; NUM_AUX] = [None; NUM_AUX];
        aux_env[AUX_FILTER] = self.filter.is_active().then_some(&self.filter.env);
        aux_env[AUX_DRIVE] = self.drive.is_active().then_some(&self.drive.env);
        aux_env[AUX_CRUSH] = self.crush.is_active().then_some(&self.crush.env);
        aux_env[AUX_PAN] = self
            .pan
            .as_deref()
            .and_then(|p| p.is_active().then_some(&p.env));
        aux_env[AUX_WIDTH] = width_on.then_some(&self.width.env);

        let gains = self.volume.band_gains();
        let [dry_l, dry_r] = &self.dry;
        let [wet_l, wet_r] = &self.wet;
        let mut phase = phase_start;
        for i in 0..SUB_BLOCK {
            if i >= len {
                break;
            }
            let env: [f32; NUM_BANDS] = std::array::from_fn(|b| gains[b][i]);
            let aux: [f32; NUM_AUX] =
                std::array::from_fn(|k| aux_env[k].map_or(f32::NAN, |e| e[i]));
            self.scope.push(
                0.5 * (dry_l[i] + dry_r[i]),
                0.5 * (wet_l[i] + wet_r[i]),
                env,
                aux,
                phase,
                tx.as_deref_mut(),
            );
            phase += phase_inc;
            if phase >= 1.0 {
                phase -= 1.0;
            }
        }
    }
}

/// `wet = (dry + (wet − dry)·mix) · out_gain`.
#[inline(always)]
fn kernel_mix_out(wet: &mut Block, dry: &Block, mix: &Block, out_gain: &Block) {
    let (w, _) = wet.as_chunks_mut::<4>();
    let it = w
        .iter_mut()
        .zip(dry.as_chunks::<4>().0)
        .zip(mix.as_chunks::<4>().0)
        .zip(out_gain.as_chunks::<4>().0);
    for (((w, d), m), g) in it {
        let d = f32x4::from(*d);
        let wv = f32x4::from(*w);
        *w = ((d + (wv - d) * f32x4::from(*m)) * f32x4::from(*g)).to_array();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_roundtrip_and_validation() {
        let order = [
            ModuleId::Volume,
            ModuleId::Time,
            ModuleId::Stereo,
            ModuleId::Filter,
            ModuleId::Crush,
            ModuleId::Drive,
        ];
        assert_eq!(unpack_order(pack_order(&order)), Some(order));
        assert_eq!(unpack_order(0), None, "несохранённое значение");
        // Дубликат модуля — не перестановка.
        let mut bad = pack_order(&DEFAULT_ORDER);
        bad &= !(SLOT_MASK << SLOT_BITS);
        assert_eq!(unpack_order(bad), None);
        let shared = AtomicU32::new(0);
        assert_eq!(load_order(&shared), DEFAULT_ORDER);
        swap_slots(&shared, 0, 5);
        assert_eq!(load_order(&shared)[0], ModuleId::Volume);
        assert_eq!(load_order(&shared)[5], ModuleId::Time);
    }

    use crate::curve::CurveBank;
    use crate::dsp::drive::{DriveAlgo, Oversampling};
    use crate::dsp::filtershaper::FilterKind;
    use crate::dsp::pan::PanMode;
    use crate::dsp::shaper::BandControl;
    use crate::scope::scope_channel;

    const SR: f32 = 48_000.0;

    fn params<'a>(
        mix: &'a Block,
        out: &'a Block,
        drive_on: bool,
        filter_on: bool,
    ) -> PieceParams<'a> {
        let (ps, pi, sm) = (0.25, 1.0 / 48_000.0, 1.0);
        PieceParams {
            time: TimeParams {
                enabled: false,
                phase_start: ps,
                phase_inc: pi,
                range_samples: 0.0,
                mix: 1.0,
                xfade_ms: 3.0,
            },
            drive: DriveParams {
                enabled: drive_on,
                algo: DriveAlgo::HardClip,
                oversampling: Oversampling::Off,
                phase_start: ps,
                phase_inc: pi,
                drive_min_db: 24.0,
                drive_max_db: 24.0,
                mix: 1.0,
                smooth_ms: sm,
            },
            crush: CrushParams {
                enabled: false,
                phase_start: ps,
                phase_inc: pi,
                bits: 24.0,
                rate_hz: 48_000.0,
                smooth_steps: false,
                mix: 1.0,
                smooth_ms: sm,
            },
            filter: FilterParams {
                enabled: filter_on,
                kind: FilterKind::Lowpass,
                slope24: false,
                phase_start: ps,
                phase_inc: pi,
                f_min: 400.0,
                f_max: 400.0,
                resonance: 0.0,
                mix: 1.0,
                smooth_ms: sm,
            },
            pan: PanParams {
                enabled: false,
                mode: PanMode::EqualPower,
                phase_start: ps,
                phase_inc: pi,
                depth: 0.0,
                haas_ms: 0.0,
                smooth_ms: sm,
            },
            width: WidthParams {
                enabled: false,
                phase_start: ps,
                phase_inc: pi,
                modulate: [false; 3],
                low_mono: false,
                smooth_ms: sm,
            },
            volume: SubBlockParams {
                phase_start: ps,
                phase_inc: pi,
                three_band: false,
                smooth_ms: sm,
                bands: [BandControl {
                    depth: 0.0,
                    mix: 1.0,
                    bypass: false,
                }; NUM_BANDS],
            },
            mix,
            out_gain: out,
        }
    }

    fn sine(n: usize, f: f64, a: f32) -> f32 {
        (a as f64 * (std::f64::consts::TAU * f * n as f64 / SR as f64).sin()) as f32
    }

    /// Осциллограф показывает именно выход всей цепи (после Drive и Output),
    /// а dry — вход плагина.
    #[test]
    fn scope_shows_output_of_whole_chain() {
        let tables = LfoTables::from_bank(&CurveBank::default());
        let mut rack = Rack::new(SR);
        rack.scope.set_cycle_length(48_000.0);
        let (mut tx, mut rx) = scope_channel();
        let ones = [1.0; SUB_BLOCK];
        let half = [0.5; SUB_BLOCK];
        // Ставим Volume первым, Drive последним — порядок не должен влиять на то,
        // что видит осциллограф.
        rack.set_order_immediate([
            ModuleId::Volume,
            ModuleId::Time,
            ModuleId::Crush,
            ModuleId::Filter,
            ModuleId::Stereo,
            ModuleId::Drive,
        ]);
        let p = params(&ones, &half, true, false);
        let (mut out_max, mut in_max) = (0.0f32, 0.0f32);
        for blk in 0..300 {
            let mut l: Block = std::array::from_fn(|i| sine(blk * SUB_BLOCK + i, 220.0, 0.3));
            let mut r = l;
            if blk >= 100 {
                in_max = l.iter().fold(in_max, |m, x| m.max(*x));
            }
            rack.process_piece(&mut l, &mut r, &p, &tables, Some(&mut tx));
            if blk >= 100 {
                out_max = l.iter().fold(out_max, |m, x| m.max(*x));
            }
        }
        let mut wet_max = 0.0f32;
        let mut dry_max = 0.0f32;
        let mut n = 0;
        while let Ok(pk) = rx.pop() {
            n += 1;
            // Пропускаем первые ~100 блоков (атака сглаживателей).
            if n > 80 {
                wet_max = wet_max.max(pk.wet_max);
                dry_max = dry_max.max(pk.dry_max);
            }
        }
        assert!(n >= 150, "пакетов: {n}");
        // Hard clip ×16 → ±1 (+~5 % наклон вершин от DC-блокера 8 Гц), Output 0.5.
        assert!((out_max - 0.5).abs() < 0.04, "out {out_max}");
        assert!(
            (wet_max - out_max).abs() < 1e-4,
            "scope wet {wet_max} ≠ out {out_max}"
        );
        assert!(
            (dry_max - in_max).abs() < 1e-4,
            "scope dry {dry_max} ≠ in {in_max}"
        );
    }

    /// Перестановка Drive ↔ Filter на ходу: без скачков сигнала, порядок меняется.
    #[test]
    fn reorder_is_click_free() {
        let tables = LfoTables::from_bank(&CurveBank::default());
        let mut rack = Rack::new(SR);
        let ones = [1.0; SUB_BLOCK];
        let p = params(&ones, &ones, true, true);
        let new_order = [
            ModuleId::Time,
            ModuleId::Filter,
            ModuleId::Crush,
            ModuleId::Drive,
            ModuleId::Stereo,
            ModuleId::Volume,
        ];
        let mut prev = 0.0f32;
        let (mut steady, mut transition, mut after) = (0.0f32, 0.0f32, 0.0f32);
        for blk in 0..600 {
            if blk == 300 {
                rack.request_order(new_order);
            }
            let mut l: Block = std::array::from_fn(|i| sine(blk * SUB_BLOCK + i, 110.0, 0.4));
            let mut r = l;
            rack.process_piece(&mut l, &mut r, &p, &tables, None);
            for x in l {
                let d = (x - prev).abs();
                prev = x;
                if (100..300).contains(&blk) {
                    steady = steady.max(d);
                } else if (300..340).contains(&blk) {
                    transition = transition.max(d);
                } else if blk >= 400 {
                    after = after.max(d);
                }
            }
        }
        assert_eq!(rack.order(), new_order);
        // Скорость изменения в переходе не выше, чем в установившемся режиме до
        // или после (у Filter → HardClip фронты круче, чем у HardClip → Filter).
        // Мгновенная перестановка дала бы скачок порядка амплитуды (~0.5 и выше).
        let bound = steady.max(after) * 1.25 + 0.005;
        assert!(
            transition < bound,
            "steady {steady}, after {after}, transition {transition}"
        );
    }

    /// Global Mix в режиме 3 полос: при нулевой глубине и Mix 50 % АЧХ
    /// плоская. Dry идёт через те же all-pass, что и сумма полос; раньше
    /// на частотах раздела был провал −19 дБ.
    #[test]
    fn global_mix_is_flat_in_three_band_mode() {
        let tables = LfoTables::from_bank(&CurveBank::default());
        for mixv in [0.25f32, 0.5, 0.75] {
            for f in [50.0, 100.0, 200.0, 400.0, 1000.0, 2500.0, 5000.0, 10000.0] {
                let mut rack = Rack::new(SR);
                rack.volume.set_crossover(200.0, 2_500.0);
                let mixb = [mixv; SUB_BLOCK];
                let ones = [1.0; SUB_BLOCK];
                let mut p = params(&mixb, &ones, false, false);
                p.volume.three_band = true;
                let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
                for blk in 0..1500 {
                    let mut l: Block = std::array::from_fn(|i| sine(blk * SUB_BLOCK + i, f, 0.5));
                    let x = l;
                    let mut r = l;
                    rack.process_piece(&mut l, &mut r, &p, &tables, None);
                    if blk >= 500 {
                        e_in += x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
                        e_out += l.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
                    }
                }
                let db = 10.0 * (e_out / e_in).log10();
                assert!(db.abs() < 0.1, "mix {mixv}, {f} Hz: {db:.2} dB");
            }
        }
    }
}
