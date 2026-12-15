//! `DriveShaper` — нелинейный вейвшейпер с 2x/4x передискретизацией.
//!
//! ```text
//!  base rate: x · drive(LFO)  ─►  ↑2 (half-band IIR)  [─► ↑2]
//!  2x/4x:     shape(v)  — полиномы, без ветвлений, f32x4 = [L0 R0 L1 R1]
//!  base rate: [↓2 ─►] ↓2 ─► DC-blocker ─► dry/wet
//! ```
//! * Drive умножается ДО апсэмплинга: апсэмплинг линеен, поэтому это
//!   эквивалентно, но стоит в 2–4 раза дешевле.
//! * Drive в дБ задаётся кривой (Min при y = 0, Max при y = 1); `exp2` считается
//!   только в 8 контрольных точках суб-блока (`ctrl.rs`), между ними — lerp.
//! * Внутри оверсэмплингового цикла — только `+ − × ÷ min max abs floor`:
//!   ни одного `sin/exp/tanh`.
//! * Алгоритм и коэффициент передискретизации выбираются ВНЕ цикла: каждая
//!   комбинация — отдельная мономорфизированная функция, внутренний цикл
//!   ветвлений не содержит.

use nice_plug::prelude::{Smoother, SmoothingStyle};
use wide::f32x4;

use super::ctrl::{fill_block, lerp_ctrl, CtrlEnvelope, CtrlPoints, CTRL_POINTS};
use super::halfband::{Downsampler2x, HalfbandDesign, Upsampler2x};
use super::shaper::{Block, SUB_BLOCK};
use crate::curve::LfoTables;

const MIX_RAMP_MS: f32 = 10.0;
pub const DRIVE_MAX_DB: f32 = 48.0;
/// log2(10)/20: дБ → показатель степени двойки.
const DB_TO_LOG2: f32 = 0.166_096_4;
/// Частота среза DC-блокера (асимметричная сатурация даёт постоянную составляющую).
const DC_CUTOFF_HZ: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveAlgo {
    SoftClip,
    HardClip,
    Tube,
    SineFold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Oversampling {
    Off,
    X2,
    X4,
}

#[derive(Clone, Copy, Debug)]
pub struct DriveParams {
    pub enabled: bool,
    pub algo: DriveAlgo,
    pub oversampling: Oversampling,
    pub phase_start: f32,
    pub phase_inc: f32,
    pub drive_min_db: f32,
    pub drive_max_db: f32,
    pub mix: f32,
    pub smooth_ms: f32,
}

// ───────────────────── Безветвленные передаточные функции ─────────────────────

pub trait Shape {
    fn apply(v: f32x4) -> f32x4;
}

/// Рациональная аппроксимация Паде для tanh на `[−3, 3]`:
/// `tanh(x) ≈ x·(27 + x²) / (27 + 9x²)`.
/// В точке ±3 значение ровно ±1 и производная ровно 0, поэтому
/// ограничение `clamp(x, −3, 3)` склеивается гладко (C¹), без излома.
#[inline(always)]
pub fn tanh_pade(x: f32x4) -> f32x4 {
    let x = x.max(f32x4::splat(-3.0)).min(f32x4::splat(3.0));
    let x2 = x * x;
    x * (f32x4::splat(27.0) + x2) / (f32x4::splat(27.0) + f32x4::splat(9.0) * x2)
}

/// Минимакс-полином 7-й степени для `sin(π/2 · u)`, `u ∈ [−1, 1]`.
/// Коэффициенты подобраны итерациями Лоусона; макс. ошибка 5.9e-7
/// (усечённый ряд Тейлора той же степени даёт 1.6e-4).
#[inline(always)]
pub fn sin_half_pi(u: f32x4) -> f32x4 {
    let u2 = u * u;
    let p = f32x4::splat(0.079_434_34) - f32x4::splat(0.004_333_095) * u2;
    let p = f32x4::splat(-0.645_892_85) + u2 * p;
    u * (f32x4::splat(1.570_791) + u2 * p)
}

pub struct SoftClip;
pub struct HardClip;
pub struct Tube;
pub struct SineFold;

impl Shape for SoftClip {
    #[inline(always)]
    fn apply(v: f32x4) -> f32x4 {
        tanh_pade(v)
    }
}

impl Shape for HardClip {
    #[inline(always)]
    fn apply(v: f32x4) -> f32x4 {
        v.max(f32x4::splat(-1.0)).min(f32x4::splat(1.0))
    }
}

impl Shape for Tube {
    /// Асимметрия через смещение рабочей точки: `tanh(x + b) − tanh(b)`.
    /// Положительная полуволна насыщается раньше отрицательной → чётные
    /// гармоники («ламповый» характер). Статический DC вычитается сразу,
    /// динамический убирает DC-блокер после даунсэмплинга.
    #[inline(always)]
    fn apply(v: f32x4) -> f32x4 {
        const BIAS: f32 = 0.35;
        // tanh_pade(0.35) = 0.35·(27 + 0.1225)/(27 + 1.1025)
        const T_BIAS: f32 = 0.35 * (27.0 + 0.1225) / (27.0 + 1.1025);
        tanh_pade(v + f32x4::splat(BIAS)) - f32x4::splat(T_BIAS)
    }
}

impl Shape for SineFold {
    /// Wavefolder: `sin(π/2 · x)` без ограничения аргумента.
    /// Треугольная волна периода 4 через `floor` (без ветвлений), затем полином:
    /// `tri(x) = 1 − |((x + 1) mod 4) − 2|`, `fold(x) = sin(π/2 · tri(x))`.
    #[inline(always)]
    fn apply(v: f32x4) -> f32x4 {
        let w = v + f32x4::splat(1.0);
        let m = w - f32x4::splat(4.0) * (w * f32x4::splat(0.25)).floor();
        let tri = f32x4::splat(1.0) - (m - f32x4::splat(2.0)).abs();
        sin_half_pi(tri)
    }
}

// ───────────────────────────── Модуль ─────────────────────────────

#[derive(Clone, Copy, Default)]
struct DcBlocker {
    x1: [f32; 2],
    y1: [f32; 2],
}

impl DcBlocker {
    #[inline(always)]
    fn tick(&mut self, x: [f32; 2], r: f32) -> [f32; 2] {
        let y = [
            x[0] - self.x1[0] + r * self.y1[0],
            x[1] - self.x1[1] + r * self.y1[1],
        ];
        self.x1 = x;
        self.y1 = y;
        y
    }
}

pub struct DriveShaper {
    up1: Upsampler2x,
    down1: Downsampler2x,
    up2: Upsampler2x,
    /// Ступень 4x→2x. Один экземпляр на поток: оба кадра 2x-потока проходят
    /// через него по очереди, иначе all-pass цепочки видят только каждый
    /// второй кадр и фильтр перестаёт быть half-band.
    down2: Downsampler2x,
    dc: DcBlocker,
    dc_r: f32,
    envelope: CtrlEnvelope,
    gain_ctrl: CtrlPoints,
    /// Dry/Wet: смешивание идёт внутри оверсэмплинга, до даунсэмплера, чтобы
    /// dry и wet прошли одни и те же half-band фильтры (иначе их задержки
    /// в 3–5 сэмплов расходятся и Mix < 100 % даёт гребёнку).
    mix_smoother: Smoother<f32>,
    /// On/Off: рампа между выходом модуля и необработанным входом. Отдельно
    /// от Mix, потому что выход модуля задержан фильтрами и при выключении
    /// его нужно плавно сменить на вход, а не оборвать.
    gate_smoother: Smoother<f32>,
    sample_rate: f32,
    active: bool,
    last_os: Oversampling,
    mix: Block,
    gate: Block,
    /// Траектория `v` (позиция на кривой Drive) — для осциллографа.
    pub env: Block,
}

impl DriveShaper {
    /// Из `initialize()`: расчёт коэффициентов half-band (f64 + sin/cos — здесь можно).
    pub fn new(sample_rate: f32) -> Self {
        // 1x↔2x: 8 коэффициентов, переход 0.05 → полоса до 0.2·2fs = 0.4·fs
        // (19.2 кГц при 48 кГц), подавление образов > 60 дБ (см. тесты halfband).
        let stage1 = HalfbandDesign::new(8, 0.05);
        // 2x↔4x: полезный сигнал занимает лишь ≤ 0.125 от 4fs, поэтому
        // переход может быть широким — хватает 4 коэффициентов.
        let stage2 = HalfbandDesign::new(4, 0.12);
        let sr = sample_rate.max(1.0);
        let s = Self {
            up1: Upsampler2x::new(stage1),
            down1: Downsampler2x::new(stage1),
            up2: Upsampler2x::new(stage2),
            down2: Downsampler2x::new(stage2),
            dc: DcBlocker::default(),
            dc_r: 1.0 - 2.0 * std::f32::consts::PI * DC_CUTOFF_HZ / sr,
            envelope: CtrlEnvelope::default(),
            gain_ctrl: [1.0; CTRL_POINTS + 1],
            mix_smoother: Smoother::new(SmoothingStyle::Linear(MIX_RAMP_MS)),
            gate_smoother: Smoother::new(SmoothingStyle::Linear(MIX_RAMP_MS)),
            sample_rate: sr,
            active: false,
            last_os: Oversampling::Off,
            mix: [0.0; SUB_BLOCK],
            gate: [0.0; SUB_BLOCK],
            env: [1.0; SUB_BLOCK],
        };
        s.mix_smoother.reset(1.0);
        s.gate_smoother.reset(0.0);
        s
    }

    pub fn reset(&mut self) {
        self.up1.reset();
        self.down1.reset();
        self.up2.reset();
        self.down2.reset();
        self.dc = DcBlocker::default();
        self.envelope.unprime();
        self.active = false;
    }

    pub fn snap_mix(&mut self, enabled: bool, mix: f32) {
        self.mix_smoother.reset(mix.clamp(0.0, 1.0));
        self.gate_smoother.reset(if enabled { 1.0 } else { 0.0 });
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn process_sub_block(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &DriveParams,
        tables: &LfoTables,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        if len == 0 {
            return;
        }
        self.mix_smoother
            .set_target(self.sample_rate, p.mix.clamp(0.0, 1.0));
        self.mix_smoother.next_block(&mut self.mix, len);
        self.gate_smoother
            .set_target(self.sample_rate, if p.enabled { 1.0 } else { 0.0 });
        self.gate_smoother.next_block(&mut self.gate, len);
        if self.gate_smoother.steps_left() <= 0 && self.gate_smoother.previous_value() <= 0.0 {
            if self.active {
                self.reset();
            }
            return;
        }
        self.active = true;
        if p.oversampling != self.last_os {
            // Состояние фильтров другой цепочки неактуально.
            self.up1.reset();
            self.down1.reset();
            self.up2.reset();
            self.down2.reset();
            self.last_os = p.oversampling;
        }

        // Огибающая Drive: v → дБ → линейное усиление (exp2) в 9 точках.
        self.envelope.advance(
            |ph| tables.sample_drive(ph),
            p.phase_start,
            p.phase_inc,
            p.smooth_ms,
            self.sample_rate,
            len,
        );
        let lo = p.drive_min_db.clamp(0.0, DRIVE_MAX_DB);
        let hi = p.drive_max_db.clamp(0.0, DRIVE_MAX_DB);
        for (g, v) in self.gain_ctrl.iter_mut().zip(self.envelope.v.iter()) {
            *g = ((lo + (hi - lo) * v) * DB_TO_LOG2).exp2();
        }
        fill_block(&self.envelope.v, &mut self.env, len);

        let (Some(l), Some(r)) = (l.get_mut(..len), r.get_mut(..len)) else {
            return;
        };
        match p.algo {
            DriveAlgo::SoftClip => self.run::<SoftClip>(l, r, p.oversampling),
            DriveAlgo::HardClip => self.run::<HardClip>(l, r, p.oversampling),
            DriveAlgo::Tube => self.run::<Tube>(l, r, p.oversampling),
            DriveAlgo::SineFold => self.run::<SineFold>(l, r, p.oversampling),
        }
    }

    #[inline]
    fn run<S: Shape>(&mut self, l: &mut [f32], r: &mut [f32], os: Oversampling) {
        match os {
            Oversampling::Off => self.run_os::<S, 1>(l, r),
            Oversampling::X2 => self.run_os::<S, 2>(l, r),
            Oversampling::X4 => self.run_os::<S, 4>(l, r),
        }
    }

    /// 4fs → fs: два 2x-кадра (по два 4x-кадра в каждом, `[L0 R0 L1 R1]`,
    /// раньше — первым) → один кадр на базовой частоте.
    #[inline(always)]
    fn decimate_4x(
        down2: &mut Downsampler2x,
        down1: &mut Downsampler2x,
        a0: f32x4,
        a1: f32x4,
    ) -> [f32; 2] {
        let y0 = down2.process(a0);
        let y1 = down2.process(a1);
        down1.process(f32x4::from([y0[0], y0[1], y1[0], y1[1]]))
    }

    /// Внутренний цикл. `F` — константа компиляции, ветка по ней исчезает.
    ///
    /// Dry/Wet смешивается на оверсэмплинговой частоте: `a + (shape(a·g) − a)·mix`,
    /// где `a` — апсэмплированный вход. Дальше dry и wet проходят один
    /// даунсэмплер и DC-блокер, поэтому совпадают по фазе при любом Mix.
    #[inline(always)]
    fn run_os<S: Shape, const F: usize>(&mut self, l: &mut [f32], r: &mut [f32]) {
        let dc_r = self.dc_r;
        for (i, (((sl, sr), mix), gate)) in l
            .iter_mut()
            .zip(r.iter_mut())
            .zip(self.mix.iter())
            .zip(self.gate.iter())
            .enumerate()
        {
            let g = f32x4::splat(lerp_ctrl(&self.gain_ctrl, i));
            let m = f32x4::splat(*mix);
            let blend = |a: f32x4| a + (S::apply(a * g) - a) * m;
            let (dl, dr) = (*sl, *sr);

            let y: [f32; 2] = if F == 1 {
                let y = blend(f32x4::from([dl, dr, 0.0, 0.0])).to_array();
                [y[0], y[1]]
            } else if F == 2 {
                // [L0 R0 L1 R1] на 2fs — один SIMD-вызов вейвшейпера.
                let up = self.up1.process(dl, dr);
                self.down1.process(blend(up))
            } else {
                let a = self.up1.process(dl, dr).to_array();
                let a0 = self.up2.process(a[0], a[1]);
                let a1 = self.up2.process(a[2], a[3]);
                Self::decimate_4x(&mut self.down2, &mut self.down1, blend(a0), blend(a1))
            };

            let w = self.dc.tick(y, dc_r);
            *sl = dl + (w[0] - dl) * *gate;
            *sr = dr + (w[1] - dr) * *gate;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply1<S: Shape>(x: f32) -> f32 {
        S::apply(f32x4::splat(x)).to_array()[0]
    }

    #[test]
    fn pade_tanh_is_accurate_and_smooth() {
        for i in -300..=300 {
            let x = i as f32 / 100.0;
            let err = (apply1::<SoftClip>(x) - x.tanh()).abs();
            assert!(err < 0.025, "x={x}: err {err}");
        }
        assert_eq!(apply1::<SoftClip>(10.0), 1.0);
        // Монотонность (нет «перегибов» и выбросов выше 1).
        let mut prev = -2.0;
        for i in -500..=500 {
            let y = apply1::<SoftClip>(i as f32 / 100.0);
            // Допуск 1 ULP: в точке ±3 рациональная формула даёт 1 ± ε.
            assert!(y >= prev - 1e-6 && y.abs() <= 1.0 + 1e-6, "{y}");
            prev = y;
        }
    }

    #[test]
    fn sine_fold_matches_sine() {
        for i in -1000..=1000 {
            let x = i as f32 / 100.0;
            let reference = (std::f32::consts::FRAC_PI_2 * x).sin();
            let err = (apply1::<SineFold>(x) - reference).abs();
            assert!(err < 5e-6, "x={x}: err {err}");
        }
    }

    #[test]
    fn tube_is_asymmetric_and_zero_at_zero() {
        assert!(apply1::<Tube>(0.0).abs() < 1e-6);
        assert!(apply1::<Tube>(2.0).abs() < apply1::<Tube>(-2.0).abs());
    }

    /// Алиасинг: синус 7 кГц при fs 48 кГц через hard clip с drive +24 дБ.
    /// Гармоники 35, 49, 63… кГц отражаются в 13, 1, 15… кГц.
    /// Меряем энергию «не на гармониках» 7 кГц: с 4x она должна быть заметно ниже.
    #[test]
    fn oversampling_reduces_aliasing() {
        let fs = 48_000.0f64;
        let f0 = 7_000.0f64;
        let measure = |os: Oversampling| -> f64 {
            let tables = LfoTables::from_curves(&crate::curve::CurveBank::default().curves);
            let mut d = DriveShaper::new(fs as f32);
            d.snap_mix(true, 1.0);
            let p = DriveParams {
                enabled: true,
                algo: DriveAlgo::HardClip,
                oversampling: os,
                phase_start: 0.0,
                phase_inc: 0.0,
                drive_min_db: 24.0,
                drive_max_db: 24.0,
                mix: 1.0,
                smooth_ms: 1.0,
            };
            let mut out = Vec::new();
            let blocks = 384;
            for b in 0..blocks {
                let mut l = [0.0f32; SUB_BLOCK];
                for (i, s) in l.iter_mut().enumerate() {
                    let n = (b * SUB_BLOCK + i) as f64;
                    *s = (0.5 * (2.0 * std::f64::consts::PI * f0 * n / fs).sin()) as f32;
                }
                let mut r = l;
                d.process_sub_block(&mut l, &mut r, &p, &tables);
                out.extend(l.iter().map(|x| *x as f64));
            }
            let tail = &out[out.len() / 2..];
            let dft = |f: f64| {
                let (mut re, mut im) = (0.0, 0.0);
                for (i, y) in tail.iter().enumerate() {
                    let ph = 2.0 * std::f64::consts::PI * f * i as f64 / fs;
                    re += y * ph.cos();
                    im += y * ph.sin();
                }
                (re * re + im * im).sqrt()
            };
            let fundamental = dft(f0);
            // Алиасы 7-й и 5-й гармоник: |49k − 48k| = 1 кГц, |35k − 48k| = 13 кГц.
            let alias = dft(1_000.0).max(dft(13_000.0));
            20.0 * (alias / fundamental).log10()
        };
        let off = measure(Oversampling::Off);
        let x2 = measure(Oversampling::X2);
        let x4 = measure(Oversampling::X4);
        eprintln!("alias level: off {off:.1} dB, 2x {x2:.1} dB, 4x {x4:.1} dB");
        assert!(x2 < off - 6.0, "off {off:.1} dB, 2x {x2:.1} dB");
        assert!(x4 < off - 15.0, "off {off:.1} dB, 4x {x4:.1} dB");
    }

    /// Уровень (дБ) синуса частоты `f` (доля 4fs) после цепочки 4fs → fs.
    fn decimate_4x_level_db(f: f64) -> f64 {
        let mut d = DriveShaper::new(48_000.0);
        let x = |n: usize| (2.0 * std::f64::consts::PI * f * n as f64).sin() as f32;
        let (warm, len) = (2_000, 4_000);
        let mut energy = 0.0f64;
        for k in 0..warm + len {
            let n = 4 * k;
            let a0 = f32x4::from([x(n), x(n), x(n + 1), x(n + 1)]);
            let a1 = f32x4::from([x(n + 2), x(n + 2), x(n + 3), x(n + 3)]);
            let y = DriveShaper::decimate_4x(&mut d.down2, &mut d.down1, a0, a1);
            if k >= warm {
                energy += (y[0] as f64).powi(2) + (y[1] as f64).powi(2);
            }
        }
        // Синус амплитуды 1: средняя мощность 0.5 на канал.
        10.0 * (energy / (2.0 * len as f64) / 0.5).max(1e-30).log10()
    }

    #[test]
    fn decimation_4x_passes_audio_and_rejects_the_upper_band() {
        let pass = decimate_4x_level_db(0.05);
        assert!(pass.abs() < 0.5, "passband {pass:.2} dB");
        // Полоса задержания ступени 4x→2x: без правильного тактирования
        // ступени здесь было −10…−33 дБ.
        for f in [0.38, 0.40, 0.45, 0.48] {
            let db = decimate_4x_level_db(f);
            eprintln!("4x decimation: {f} of 4fs → {db:.1} dB");
            assert!(db < -60.0, "{f} of 4fs: {db:.1} dB");
        }
    }

    fn linear_params(os: Oversampling, enabled: bool, mix: f32) -> DriveParams {
        DriveParams {
            enabled,
            algo: DriveAlgo::HardClip,
            oversampling: os,
            phase_start: 0.0,
            phase_inc: 0.0,
            drive_min_db: 0.0,
            drive_max_db: 0.0,
            mix,
            smooth_ms: 1.0,
        }
    }

    /// Уровень (дБ) синуса `f` Гц через Drive в линейном режиме (0 дБ,
    /// амплитуда 0.3 < 1: hard clip не срабатывает).
    fn drive_level_db(os: Oversampling, mix: f32, f: f64) -> f64 {
        let tables = LfoTables::from_curves(&crate::curve::CurveBank::default().curves);
        let mut d = DriveShaper::new(48_000.0);
        d.snap_mix(true, mix);
        let p = linear_params(os, true, mix);
        let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
        for b in 0..600 {
            let mut l: [f32; SUB_BLOCK] = std::array::from_fn(|i| {
                let n = (b * SUB_BLOCK + i) as f64;
                (0.3 * (std::f64::consts::TAU * f * n / 48_000.0).sin()) as f32
            });
            let x = l;
            let mut r = l;
            d.process_sub_block(&mut l, &mut r, &p, &tables);
            if b >= 200 {
                e_in += x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
                e_out += l.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
            }
        }
        10.0 * (e_out / e_in).log10()
    }

    /// Dry и wet проходят одни и те же фильтры передискретизации: Mix < 100 %
    /// не даёт гребёнки (раньше задержка wet 3–5 сэмплов против dry давала
    /// провал около 7 кГц при Mix 50 % и 2x).
    #[test]
    fn drive_mix_has_no_comb_filter() {
        for os in [Oversampling::Off, Oversampling::X2, Oversampling::X4] {
            for mix in [0.25f32, 0.5, 0.75] {
                for f in [200.0, 1_000.0, 5_000.0, 7_000.0, 10_000.0, 15_000.0] {
                    let db = drive_level_db(os, mix, f);
                    assert!(db.abs() < 0.3, "{os:?}, mix {mix}, {f} Hz: {db:.2} dB");
                }
            }
        }
    }

    /// Включение и выключение модуля на ходу — без щелчка, хотя путь через
    /// оверсэмплинг задерживает сигнал на несколько сэмплов.
    #[test]
    fn drive_on_off_is_click_free() {
        let tables = LfoTables::from_curves(&crate::curve::CurveBank::default().curves);
        for os in [Oversampling::X2, Oversampling::X4] {
            let mut d = DriveShaper::new(48_000.0);
            d.snap_mix(false, 1.0);
            let mut prev = 0.0f32;
            let mut max_step = 0.0f32;
            for b in 0..400 {
                let enabled = (100..250).contains(&b);
                let p = linear_params(os, enabled, 1.0);
                let mut l: [f32; SUB_BLOCK] = std::array::from_fn(|i| {
                    let n = (b * SUB_BLOCK + i) as f64;
                    (0.3 * (std::f64::consts::TAU * 200.0 * n / 48_000.0).sin()) as f32
                });
                let mut r = l;
                d.process_sub_block(&mut l, &mut r, &p, &tables);
                for x in l {
                    max_step = max_step.max((x - prev).abs());
                    prev = x;
                }
            }
            // Синус 200 Гц, амплитуда 0.3: наибольший шаг между сэмплами
            // 0.3·2π·200/48000 ≈ 0.0079. Скачок задержки дал бы заметно больше.
            assert!(max_step < 0.0095, "{os:?}: step {max_step}");
        }
    }
}
