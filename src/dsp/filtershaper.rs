//! `FilterShaper` — фильтр, частота среза которого задаётся кривой LFO.
//!
//! Конвейер суб-блока (64 сэмпла):
//! ```text
//!  каждые 8 сэмплов (control rate, 8 точек на суб-блок):
//!    lfo(phase) ─► one-pole (Smooth, 0.1–5 мс) ─► v ∈ [0,1]
//!    f = f_min · (f_max/f_min)^v        (экспоненциально = линейно по октавам)
//!    g = tan(π·f/fs)                    (точный tan, без аппроксимаций)
//!  каждый сэмпл:
//!    g линейно интерполируется между контрольными точками
//!    a1 = 1/(1 + g(g + k)), a2 = g·a1, a3 = g·a2
//!    ZDF SVF (L и R в одном f32x4), 12 или 24 дБ/окт
//!    out = dry + (wet − dry)·mix
//! ```
//!
//! Почему так:
//! * Сглаживание в домене `v` эквивалентно сглаживанию высоты среза в
//!   октавах: ступенька кривой 200 Гц → 10 кГц становится короткой
//!   экспоненциальной «свипом», а не мгновенным скачком коэффициентов.
//! * `tan()` и `exp2()` считаются 8 раз на 64 сэмпла, а не 64 раза; между
//!   точками интерполируется уже `g`, поэтому траектория среза непрерывна.
//! * Топология TPT/ZDF устойчива при поканальной модуляции коэффициентов
//!   на каждом сэмпле — в отличие от биквадов прямой формы, она не даёт
//!   выбросов энергии при быстрых свипах.

use nih_plug::prelude::{Smoother, SmoothingStyle};
use std::f32::consts::{PI, SQRT_2};
use wide::f32x4;

use super::denormal::ANTI_DENORMAL;
use super::shaper::{Block, OnePole, SMOOTH_MAX_MS, SMOOTH_MIN_MS, SUB_BLOCK};
use crate::curve::LfoTables;

/// Шаг пересчёта частоты среза (control rate).
pub const CTRL_STEP: usize = 8;
const CTRL_SHIFT: u32 = 3;
const CTRL_POINTS: usize = SUB_BLOCK / CTRL_STEP;
const MIX_RAMP_MS: f32 = 10.0;

pub const FREQ_MIN_HZ: f32 = 20.0;
pub const FREQ_MAX_HZ: f32 = 20_000.0;
/// Q резонансной стадии: `0.5 · 40^reso`, т.е. 0.5 … 20.
const Q_MIN: f32 = 0.5;
const Q_RANGE: f32 = 40.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterKind {
    Lowpass,
    Highpass,
    Bandpass,
    Notch,
}

impl FilterKind {
    /// Матрица выхода SVF `y = m0·x + m1·v1 + m2·v2` для данного `k = 1/Q`.
    /// BP нормирован на единичное усиление в центре (`k·v1`).
    #[inline]
    fn mix(self, k: f32) -> (f32, f32, f32) {
        match self {
            FilterKind::Lowpass => (0.0, 0.0, 1.0),
            FilterKind::Highpass => (1.0, -k, -1.0),
            FilterKind::Bandpass => (0.0, k, 0.0),
            FilterKind::Notch => (1.0, -k, 0.0),
        }
    }
}

/// Параметры суб-блока.
#[derive(Clone, Copy, Debug)]
pub struct FilterParams {
    pub enabled: bool,
    pub kind: FilterKind,
    /// `true` — 24 дБ/окт (два каскада), `false` — 12 дБ/окт.
    pub slope24: bool,
    pub phase_start: f32,
    pub phase_inc: f32,
    /// Частота при y = 0 и y = 1. `f_min > f_max` допустимо — кривая инвертируется.
    pub f_min: f32,
    pub f_max: f32,
    /// Резонанс `0..1` (уже сглажен).
    pub resonance: f32,
    pub mix: f32,
    pub smooth_ms: f32,
}

/// Коэффициенты одной стадии, разложенные в SIMD-лейны.
#[derive(Clone, Copy)]
struct StageMix {
    k: f32,
    m0: f32x4,
    m1: f32x4,
    m2: f32x4,
}

impl StageMix {
    fn new(kind: FilterKind, k: f32) -> Self {
        let (m0, m1, m2) = kind.mix(k);
        Self {
            k,
            m0: f32x4::splat(m0),
            m1: f32x4::splat(m1),
            m2: f32x4::splat(m2),
        }
    }
}

/// ZDF SVF с коэффициентами, передаваемыми на каждом сэмпле.
/// Лейны: `[L, R, 0, 0]` — оба канала одной инструкцией.
#[derive(Clone, Copy)]
struct ModSvf {
    ic1: f32x4,
    ic2: f32x4,
}

impl ModSvf {
    const fn new() -> Self {
        Self {
            ic1: f32x4::ZERO,
            ic2: f32x4::ZERO,
        }
    }

    #[inline(always)]
    fn tick(&mut self, x: f32x4, g: f32, s: &StageMix) -> f32x4 {
        let a1 = 1.0 / (1.0 + g * (g + s.k));
        let a2 = g * a1;
        let a3 = g * a2;
        let (a1, a2, a3) = (f32x4::splat(a1), f32x4::splat(a2), f32x4::splat(a3));
        let v3 = x - self.ic2;
        let v1 = a1 * self.ic1 + a2 * v3;
        let v2 = self.ic2 + a2 * self.ic1 + a3 * v3;
        let two = f32x4::splat(2.0);
        self.ic1 = two * v1 - self.ic1;
        self.ic2 = two * v2 - self.ic2;
        s.m0 * x + s.m1 * v1 + s.m2 * v2
    }
}

pub struct FilterShaper {
    stages: [ModSvf; 2],
    /// One-pole в домене `v` (позиция на кривой = октавы между f_min и f_max).
    cutoff_smoother: OnePole,
    /// Последнее значение `v` (для интерполяции env и инициализации).
    v_prev: f32,
    /// `g` на конце предыдущего суб-блока — начальная контрольная точка.
    g_prev: f32,
    mix_smoother: Smoother<f32>,
    sample_rate: f32,
    anti_denormal: f32,
    /// Было ли чтение активно в прошлом суб-блоке.
    active: bool,

    g_ctrl: [f32; CTRL_POINTS + 1],
    v_ctrl: [f32; CTRL_POINTS + 1],
    mix: Block,
    /// Нормированная траектория среза `v` по сэмплам — для осциллографа.
    pub env: Block,
}

impl FilterShaper {
    /// Из `initialize()`.
    pub fn new(sample_rate: f32) -> Self {
        let s = Self {
            stages: [ModSvf::new(); 2],
            cutoff_smoother: OnePole::new(1.0),
            v_prev: 1.0,
            g_prev: 1.0,
            mix_smoother: Smoother::new(SmoothingStyle::Linear(MIX_RAMP_MS)),
            sample_rate: sample_rate.max(1.0),
            anti_denormal: ANTI_DENORMAL,
            active: false,
            g_ctrl: [1.0; CTRL_POINTS + 1],
            v_ctrl: [1.0; CTRL_POINTS + 1],
            mix: [0.0; SUB_BLOCK],
            env: [1.0; SUB_BLOCK],
        };
        s.mix_smoother.reset(0.0);
        s
    }

    pub fn reset(&mut self) {
        self.stages = [ModSvf::new(); 2];
        self.active = false;
    }

    pub fn snap_mix(&mut self, enabled: bool, mix: f32) {
        self.mix_smoother
            .reset(if enabled { mix.clamp(0.0, 1.0) } else { 0.0 });
    }

    /// Активен ли модуль в последнем суб-блоке (иначе `env` не обновлялся).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// `v ∈ [0,1]` → `g = tan(π·f/fs)`, частота — экспоненциально между f_min и f_max.
    #[inline]
    fn g_for(&self, v: f32, p: &FilterParams) -> f32 {
        let lo = p.f_min.clamp(FREQ_MIN_HZ, FREQ_MAX_HZ).log2();
        let hi = p.f_max.clamp(FREQ_MIN_HZ, FREQ_MAX_HZ).log2();
        let f = (lo + (hi - lo) * v).exp2().min(0.49 * self.sample_rate);
        (PI * f / self.sample_rate).tan()
    }

    #[inline]
    fn lfo_target(tables: &LfoTables, phase: f32) -> f32 {
        tables.sample_filter(phase).clamp(0.0, 1.0)
    }

    pub fn process_sub_block(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &FilterParams,
        tables: &LfoTables,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        if len == 0 {
            return;
        }

        // 1. Dry/Wet + On/Off с рампой.
        let target_mix = if p.enabled {
            p.mix.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.mix_smoother.set_target(self.sample_rate, target_mix);
        self.mix_smoother.next_block(&mut self.mix, len);
        let silent =
            self.mix_smoother.steps_left() <= 0 && self.mix_smoother.previous_value() <= 0.0;
        if silent {
            // Выключен: ноль работы. Состояние фильтра сбрасывается, чтобы при
            // включении не «выстрелили» старые интеграторы.
            if self.active {
                self.reset();
            }
            return;
        }

        // 2. Включение после паузы: прилипаем к текущей точке кривой, без свипа.
        if !self.active {
            let v = Self::lfo_target(tables, p.phase_start);
            self.cutoff_smoother.reset(v);
            self.v_prev = v;
            self.g_prev = self.g_for(v, p);
            self.active = true;
        }

        // 3. Контрольные точки: one-pole на control rate (коэффициент для 8 сэмплов).
        // Тот же τ, что у VolumeShaper, но шаг дискретизации — CTRL_STEP сэмплов:
        // a = 1 − exp(−CTRL_STEP / (τ·fs)).
        let tau = p.smooth_ms.clamp(SMOOTH_MIN_MS, SMOOTH_MAX_MS) * 0.001 * self.sample_rate;
        let a_ctrl = 1.0 - (-(CTRL_STEP as f32) / tau).exp();
        self.g_ctrl[0] = self.g_prev;
        self.v_ctrl[0] = self.v_prev;
        let mut v_input = [0.0f32; SUB_BLOCK];
        let mut v_out = [0.0f32; SUB_BLOCK];
        for (j, slot) in v_input.iter_mut().take(CTRL_POINTS).enumerate() {
            let phase = p.phase_start + p.phase_inc * ((j + 1) * CTRL_STEP) as f32;
            *slot = Self::lfo_target(tables, phase);
        }
        self.cutoff_smoother
            .run(a_ctrl, &v_input, &mut v_out, CTRL_POINTS);
        for j in 0..CTRL_POINTS {
            let v = v_out[j];
            self.v_ctrl[j + 1] = v;
            self.g_ctrl[j + 1] = self.g_for(v, p);
        }
        // Конец суб-блока (с учётом неполного последнего блока).
        let last = ((len - 1) >> CTRL_SHIFT) + 1;
        self.g_prev = self.g_ctrl[last.min(CTRL_POINTS)];
        self.v_prev = self.v_ctrl[last.min(CTRL_POINTS)];

        // 4. Матрицы стадий на суб-блок. В 24 дБ первая стадия — Баттерворт
        //    (без резонанса), резонанс только во второй: один пик, а не два.
        let q = Q_MIN * Q_RANGE.powf(p.resonance.clamp(0.0, 1.0));
        let k_res = 1.0 / q;
        let stage_res = StageMix::new(p.kind, k_res);
        let stage_bw = StageMix::new(p.kind, SQRT_2);

        // 5. Сэмпловый цикл.
        let inv_step = 1.0 / CTRL_STEP as f32;
        let samples = l
            .iter_mut()
            .zip(r.iter_mut())
            .zip(self.mix.iter())
            .zip(self.env.iter_mut());
        for (i, (((sl, sr), mix), env)) in samples.take(len).enumerate() {
            let j = (i >> CTRL_SHIFT).min(CTRL_POINTS - 1);
            let frac = ((i & (CTRL_STEP - 1)) + 1) as f32 * inv_step;
            let g = self.g_ctrl[j] + (self.g_ctrl[j + 1] - self.g_ctrl[j]) * frac;
            *env = self.v_ctrl[j] + (self.v_ctrl[j + 1] - self.v_ctrl[j]) * frac;

            self.anti_denormal = -self.anti_denormal;
            let dry_l = *sl;
            let dry_r = *sr;
            let x = f32x4::from([
                dry_l + self.anti_denormal,
                dry_r + self.anti_denormal,
                0.0,
                0.0,
            ]);
            let [s1, s2] = &mut self.stages;
            let y = if p.slope24 {
                s2.tick(s1.tick(x, g, &stage_bw), g, &stage_res)
            } else {
                s1.tick(x, g, &stage_res)
            };
            let y = y.to_array();
            *sl = dry_l + (y[0] - dry_l) * *mix;
            *sr = dry_r + (y[1] - dry_r) * *mix;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{Curve, CurveBank, CurveNode};

    fn tables_with_filter(curve: Curve) -> LfoTables {
        let bank = CurveBank {
            filter: curve,
            ..CurveBank::default()
        };
        LfoTables::from_bank(&bank)
    }

    fn flat(y: f32) -> Curve {
        let mut c = Curve {
            nodes: vec![CurveNode::new(0.0, y), CurveNode::new(1.0, y)],
        };
        c.normalize();
        c
    }

    fn params(kind: FilterKind, slope24: bool, reso: f32) -> FilterParams {
        FilterParams {
            enabled: true,
            kind,
            slope24,
            phase_start: 0.0,
            phase_inc: 1.0 / 4800.0,
            f_min: 200.0,
            f_max: 15_000.0,
            resonance: reso,
            mix: 1.0,
            smooth_ms: 1.0,
        }
    }

    /// RMS выхода (дБ относительно входа) для синуса `freq`.
    fn gain_db(fs: &mut FilterShaper, tables: &LfoTables, p: FilterParams, freq: f32) -> f64 {
        let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
        let mut p = p;
        for blk in 0..600 {
            let mut l = [0.0f32; SUB_BLOCK];
            for (i, s) in l.iter_mut().enumerate() {
                // f64: в f32 аргумент ~3e4 рад даёт фазовый шум, который
                // проходит через ФНЧ и маскирует реальную крутизну.
                let n = (blk * SUB_BLOCK + i) as f64;
                *s = (2.0 * std::f64::consts::PI * freq as f64 * n / 48_000.0).sin() as f32;
            }
            let input = l;
            let mut r = l;
            fs.process_sub_block(&mut l, &mut r, &p, tables);
            p.phase_start = (p.phase_start + p.phase_inc * SUB_BLOCK as f32).fract();
            if blk > 200 {
                e_in += input.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                e_out += l.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
            }
        }
        10.0 * (e_out / e_in).log10()
    }

    #[test]
    fn lowpass_slopes() {
        let closed = tables_with_filter(flat(0.0)); // срез = f_min = 200 Гц
        let mut fs = FilterShaper::new(48_000.0);
        fs.snap_mix(true, 1.0);
        // Резонанс 0 → Q = 0.5 (без пика): 3 октавы ниже среза ≈ −0.13 дБ.
        let pass = gain_db(
            &mut fs,
            &closed,
            params(FilterKind::Lowpass, false, 0.0),
            25.0,
        );
        assert!(pass.abs() < 0.3, "passband {pass}");
        // 12 дБ/окт: 200 Гц → 6.4 кГц = 5 октав ≈ −60 дБ.
        let mut fs = FilterShaper::new(48_000.0);
        fs.snap_mix(true, 1.0);
        let st12 = gain_db(
            &mut fs,
            &closed,
            params(FilterKind::Lowpass, false, 0.0),
            6400.0,
        );
        let mut fs = FilterShaper::new(48_000.0);
        fs.snap_mix(true, 1.0);
        let st24 = gain_db(
            &mut fs,
            &closed,
            params(FilterKind::Lowpass, true, 0.0),
            6400.0,
        );
        assert!(st12 < -50.0, "12 dB: {st12}");
        assert!(st24 < st12 - 40.0, "24 dB: {st24} vs {st12}");
    }

    #[test]
    fn open_curve_passes_audio() {
        let open = tables_with_filter(flat(1.0)); // 15 кГц
        let mut fs = FilterShaper::new(48_000.0);
        fs.snap_mix(true, 1.0);
        let db = gain_db(
            &mut fs,
            &open,
            params(FilterKind::Lowpass, true, 0.0),
            1000.0,
        );
        assert!(db.abs() < 0.5, "{db}");
    }

    /// Ступенька кривой 0 → 1 (200 Гц → 15 кГц): траектория среза сглажена.
    #[test]
    fn cutoff_steps_are_smoothed() {
        let mut step = Curve {
            nodes: vec![
                CurveNode::new(0.0, 0.0),
                CurveNode::new(0.5, 0.0),
                CurveNode::new(0.5, 1.0),
                CurveNode::new(1.0, 0.0),
            ],
        };
        step.normalize();
        let tables = tables_with_filter(step);
        let mut fs = FilterShaper::new(48_000.0);
        fs.snap_mix(true, 1.0);
        let mut p = params(FilterKind::Lowpass, true, 0.5);
        let mut prev: Option<f32> = None;
        let mut max_dv = 0.0f32;
        for _ in 0..300 {
            let mut l = [0.1f32; SUB_BLOCK];
            let mut r = l;
            fs.process_sub_block(&mut l, &mut r, &p, &tables);
            for &v in &fs.env {
                if let Some(pv) = prev {
                    max_dv = max_dv.max((v - pv).abs());
                }
                prev = Some(v);
            }
            p.phase_start = (p.phase_start + p.phase_inc * SUB_BLOCK as f32).fract();
        }
        // τ = 1 мс = 48 сэмплов → шаг v за сэмпл ≤ 1/48 ≈ 0.021.
        assert!(max_dv < 0.03, "max dv {max_dv}");
    }

    /// Максимальный резонанс + быстрый свип: выход конечен и ограничен.
    #[test]
    fn resonant_sweep_is_stable() {
        let mut saw = Curve {
            nodes: vec![CurveNode::new(0.0, 0.0), CurveNode::new(1.0, 1.0)],
        };
        saw.normalize();
        saw.nodes.insert(1, CurveNode::new(0.999, 1.0));
        let tables = tables_with_filter(saw);
        for kind in [
            FilterKind::Lowpass,
            FilterKind::Highpass,
            FilterKind::Bandpass,
            FilterKind::Notch,
        ] {
            let mut fs = FilterShaper::new(48_000.0);
            fs.snap_mix(true, 1.0);
            let mut p = params(kind, true, 1.0);
            p.phase_inc = 1.0 / 2000.0;
            let mut peak = 0.0f32;
            let mut seed = 1u32;
            for _ in 0..1000 {
                let mut l = [0.0f32; SUB_BLOCK];
                for s in l.iter_mut() {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *s = (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
                }
                let mut r = l;
                fs.process_sub_block(&mut l, &mut r, &p, &tables);
                for y in l {
                    assert!(y.is_finite());
                    peak = peak.max(y.abs());
                }
                p.phase_start = (p.phase_start + p.phase_inc * SUB_BLOCK as f32).fract();
            }
            assert!(peak < 50.0, "{kind:?}: peak {peak}");
        }
    }
}
