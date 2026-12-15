//! `VolumeShaper` — многополосный LFO-модулятор громкости.
//!
//! Конвейер одного суб-блока (`SUB_BLOCK` = 64 сэмпла, SoA-раскладка):
//!
//! ```text
//!  фаза[i] ─► LUT ─► target[b][i] = 1 − depth·(1 − lfo)          (скаляр, 3 lookup/сэмпл)
//!          ─► one-pole[b] ─► envelope[b][i]                       (рекурсия, скаляр)
//!  bypass/mix ─► Smoother ─► band_mix[b][i]
//!  gain[b] = 1 + band_mix[b]·(envelope[b] − 1)                    (SIMD f32x4)
//!  x ─► LR4 ─► split[b][ch][i]                                    (SIMD f32x8 по лейнам)
//!  wet[ch] = Σ_b split[b][ch] · gain[b]                           (SIMD f32x4)
//!  out = (dry + (wet − dry)·mix) · out_gain                       (SIMD f32x4)
//! ```
//!
//! Все массивы — `[f32; 64]` внутри структуры: выделяются один раз в
//! `activate()`, суммарно ≈ 7 КБ, то есть весь рабочий набор живёт в L1.
//! SIMD-ядра всегда обрабатывают блок целиком (16 × f32x4): хвост после
//! `len` содержит конечные «старые» значения и просто не используется —
//! это убирает ветвления и скалярный остаток.

use nice_plug::prelude::{Smoother, SmoothingStyle};
use wide::f32x4;

use super::crossover::Lr4Crossover3;
use super::denormal::ANTI_DENORMAL;
use super::width::{kernel_ms_width, WidthBlocks};
use crate::curve::{LfoTables, NUM_BANDS};

pub const SUB_BLOCK: usize = 64;
pub type Block = [f32; SUB_BLOCK];
const ZERO: Block = [0.0; SUB_BLOCK];

pub const SMOOTH_MIN_MS: f32 = 0.1;
pub const SMOOTH_MAX_MS: f32 = 5.0;
/// Время рампы при включении/выключении Bypass и смене Dry/Wet полосы.
const BAND_MIX_RAMP_MS: f32 = 10.0;
/// Ниже этого порога состояние one-pole обнуляется в конце суб-блока.
/// Даже при самом быстром сглаживании (a ≈ 0.2) за 64 сэмпла значение
/// падает максимум в ~1.6e6 раз — до денормалов (1e-38) далеко.
const FLUSH_THRESHOLD: f32 = 1.0e-20;

/// Управление полосой на текущий суб-блок.
#[derive(Clone, Copy, Debug)]
pub struct BandControl {
    /// Глубина модуляции, `0..1` (уже сглажена вызывающим кодом).
    pub depth: f32,
    /// Dry/Wet полосы, `0..1`.
    pub mix: f32,
    /// Bypass полосы: эквивалентен mix → 0 с рампой, поэтому без щелчков.
    pub bypass: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct SubBlockParams {
    /// Фаза LFO на первом сэмпле суб-блока, `0..1`.
    pub phase_start: f32,
    /// Приращение фазы за сэмпл.
    pub phase_inc: f32,
    pub three_band: bool,
    /// Постоянная времени anti-click сглаживания, мс (`0.1..5`).
    pub smooth_ms: f32,
    pub bands: [BandControl; NUM_BANDS],
}

// ─────────────────────── One-pole anti-click smoother ───────────────────────

/// Однополюсный ФНЧ `z[n] = z[n−1] + a·(x[n] − z[n−1])`.
///
/// `a = 1 − exp(−1 / (τ·fs))`, где τ — постоянная времени (уровень 63 %).
/// Вертикальная ступенька LFO превращается в экспоненциальную рампу длиной
/// ≈ 5τ; при τ = 0.1 мс это ~22 сэмпла на 44.1 кГц — атака сайдчейна
/// остаётся «жёсткой», но спектр щелчка уходит за пределы слышимости.
#[derive(Clone, Copy, Debug)]
pub struct OnePole {
    z: f32,
}

impl OnePole {
    pub const fn new(initial: f32) -> Self {
        Self { z: initial }
    }

    #[inline]
    pub fn coefficient(time_ms: f32, sample_rate: f32) -> f32 {
        let tau_samples =
            time_ms.clamp(SMOOTH_MIN_MS, SMOOTH_MAX_MS) * 0.001 * sample_rate.max(1.0);
        1.0 - (-1.0 / tau_samples).exp()
    }

    #[inline]
    pub fn reset(&mut self, value: f32) {
        self.z = value;
    }

    /// Сэмпл-точное сглаживание `len` значений блока.
    #[inline(always)]
    pub fn run(&mut self, a: f32, input: &Block, output: &mut Block, len: usize) {
        let mut z = self.z;
        for (o, x) in output.iter_mut().zip(input.iter()).take(len) {
            z += a * (*x - z);
            *o = z;
        }
        if z.abs() < FLUSH_THRESHOLD {
            z = 0.0;
        }
        self.z = z;
    }
}

// ─────────────────────────────── SIMD-ядра ───────────────────────────────

/// `gain = 1 + mix·(env − 1)` — Dry/Wet полосы, применённый к огибающей.
#[inline(always)]
fn kernel_band_gain(gain: &mut Block, env: &Block, mix: &Block) {
    let one = f32x4::splat(1.0);
    let (g, _) = gain.as_chunks_mut::<4>();
    let (e, _) = env.as_chunks::<4>();
    let (m, _) = mix.as_chunks::<4>();
    for ((g, e), m) in g.iter_mut().zip(e).zip(m) {
        *g = (one + f32x4::from(*m) * (f32x4::from(*e) - one)).to_array();
    }
}

/// `out = a·ga + b·gb + c·gc` — сумма промодулированных полос.
#[inline(always)]
fn kernel_mac3(
    out: &mut Block,
    a: &Block,
    ga: &Block,
    b: &Block,
    gb: &Block,
    c: &Block,
    gc: &Block,
) {
    let (o, _) = out.as_chunks_mut::<4>();
    let it = o
        .iter_mut()
        .zip(a.as_chunks::<4>().0)
        .zip(ga.as_chunks::<4>().0)
        .zip(b.as_chunks::<4>().0)
        .zip(gb.as_chunks::<4>().0)
        .zip(c.as_chunks::<4>().0)
        .zip(gc.as_chunks::<4>().0);
    for ((((((o, a), ga), b), gb), c), gc) in it {
        let acc = f32x4::from(*a) * f32x4::from(*ga)
            + f32x4::from(*b) * f32x4::from(*gb)
            + f32x4::from(*c) * f32x4::from(*gc);
        *o = acc.to_array();
    }
}

/// `out = x · g` — режим Full band.
#[inline(always)]
fn kernel_mul(out: &mut Block, x: &Block, g: &Block) {
    let (o, _) = out.as_chunks_mut::<4>();
    for ((o, x), g) in o
        .iter_mut()
        .zip(x.as_chunks::<4>().0)
        .zip(g.as_chunks::<4>().0)
    {
        *o = (f32x4::from(*x) * f32x4::from(*g)).to_array();
    }
}

// ───────────────────────────────── Модуль ─────────────────────────────────

pub struct VolumeShaper {
    xover: Lr4Crossover3,
    envelopes: [OnePole; NUM_BANDS],
    band_mix_smoothers: [Smoother<f32>; NUM_BANDS],
    sample_rate: f32,
    anti_denormal: f32,
    was_three_band: bool,

    // Рабочие буферы суб-блока (SoA).
    phase: Block,
    target: [Block; NUM_BANDS],
    envelope: [Block; NUM_BANDS],
    band_mix: [Block; NUM_BANDS],
    gain: [Block; NUM_BANDS],
    /// `split[band][channel]`.
    split: [[Block; 2]; NUM_BANDS],
    dry: [Block; 2],
    wet: [Block; 2],
}

impl Default for VolumeShaper {
    fn default() -> Self {
        Self::new(48_000.0)
    }
}

impl VolumeShaper {
    /// Вызывается из `activate()`.
    pub fn new(sample_rate: f32) -> Self {
        let mut xover = Lr4Crossover3::new();
        xover.set_sample_rate(sample_rate);
        let s = Self {
            xover,
            envelopes: [OnePole::new(1.0); NUM_BANDS],
            band_mix_smoothers: std::array::from_fn(|_| {
                Smoother::new(SmoothingStyle::Linear(BAND_MIX_RAMP_MS))
            }),
            sample_rate: sample_rate.max(1.0),
            anti_denormal: ANTI_DENORMAL,
            was_three_band: true,
            phase: ZERO,
            target: [ZERO; NUM_BANDS],
            envelope: [[1.0; SUB_BLOCK]; NUM_BANDS],
            band_mix: [[1.0; SUB_BLOCK]; NUM_BANDS],
            gain: [[1.0; SUB_BLOCK]; NUM_BANDS],
            split: [[ZERO; 2]; NUM_BANDS],
            dry: [ZERO; 2],
            wet: [ZERO; 2],
        };
        s.band_mix_smoothers.iter().for_each(|sm| sm.reset(1.0));
        s
    }

    pub fn reset(&mut self) {
        self.xover.reset();
        self.envelopes.iter_mut().for_each(|e| e.reset(1.0));
    }

    /// Мгновенно выставить Dry/Wet полос (после загрузки состояния), без рампы.
    pub fn snap_band_mix(&mut self, bands: &[BandControl; NUM_BANDS]) {
        for (sm, b) in self.band_mix_smoothers.iter().zip(bands) {
            sm.reset(if b.bypass { 0.0 } else { b.mix.clamp(0.0, 1.0) });
        }
    }

    #[inline]
    pub fn set_crossover(&mut self, f_low: f32, f_high: f32) {
        self.xover.set_frequencies(f_low, f_high);
    }

    /// Обработка суб-блока на месте. `l`, `r` — не длиннее `SUB_BLOCK`.
    pub fn process_sub_block(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &SubBlockParams,
        tables: &LfoTables,
        width: Option<&WidthBlocks>,
        mix_dry: Option<[&mut Block; 2]>,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        if len == 0 {
            return;
        }
        if p.three_band != self.was_three_band {
            self.xover.reset();
            self.was_three_band = p.three_band;
        }

        // 0. Вход → SoA.
        let [dry_l, dry_r] = &mut self.dry;
        for (d, s) in dry_l.iter_mut().zip(l.iter()) {
            *d = *s;
        }
        for (d, s) in dry_r.iter_mut().zip(r.iter()) {
            *d = *s;
        }

        // 1. Фаза каждого сэмпла (сэмпл-точная привязка к транспорту).
        let mut ph = p.phase_start;
        for x in self.phase.iter_mut().take(len) {
            *x = ph;
            ph += p.phase_inc;
            if ph >= 1.0 {
                ph -= 1.0;
            }
        }

        // 2. Цели огибающей из LUT + 3. one-pole сглаживание + Dry/Wet/Bypass полосы.
        let a = OnePole::coefficient(p.smooth_ms, self.sample_rate);
        let bands = self
            .target
            .iter_mut()
            .zip(self.envelope.iter_mut())
            .zip(self.envelopes.iter_mut())
            .zip(self.band_mix.iter_mut())
            .zip(self.band_mix_smoothers.iter())
            .zip(self.gain.iter_mut())
            .zip(p.bands.iter())
            .enumerate();
        for (b, ((((((target, env_out), env), mix_out), mix_sm), gain), ctl)) in bands {
            let depth = ctl.depth.clamp(0.0, 1.0);
            for (t, ph) in target.iter_mut().zip(self.phase.iter()).take(len) {
                let lfo = tables.sample(b, *ph);
                *t = 1.0 - depth * (1.0 - lfo);
            }
            env.run(a, target, env_out, len);

            let mix_target = if ctl.bypass {
                0.0
            } else {
                ctl.mix.clamp(0.0, 1.0)
            };
            mix_sm.set_target(self.sample_rate, mix_target);
            mix_sm.next_block(mix_out, len);

            kernel_band_gain(gain, env_out, mix_out);
        }

        // 4. Кроссовер и применение огибающей к полосам.
        let [gain_low, gain_mid, gain_high] = &self.gain;
        let [wet_l, wet_r] = &mut self.wet;
        if p.three_band {
            let [[low_l, low_r], [mid_l, mid_r], [high_l, high_r]] = &mut self.split;
            // Dry Global Mix'а (вход Rack) идёт через те же all-pass, что и сумма
            // полос, — иначе Mix < 100 % даёт провалы на частотах раздела.
            let mut scratch = [[0.0f32; SUB_BLOCK]; 2];
            let [md_l, md_r] = match mix_dry {
                Some(b) => b,
                None => {
                    let [a, b] = &mut scratch;
                    [a, b]
                }
            };
            for i in 0..SUB_BLOCK {
                if i >= len {
                    break;
                }
                // i < SUB_BLOCK — компилятор доказывает границы, проверок нет.
                self.anti_denormal = -self.anti_denormal;
                let ad = self.anti_denormal;
                let (bands, md) = self.xover.tick_with_dry(
                    dry_l[i] + ad,
                    dry_r[i] + ad,
                    md_l[i] + ad,
                    md_r[i] + ad,
                );
                md_l[i] = md[0];
                md_r[i] = md[1];
                let s = bands.to_array();
                low_l[i] = s[0];
                low_r[i] = s[1];
                mid_l[i] = s[2];
                mid_r[i] = s[3];
                high_l[i] = s[4];
                high_r[i] = s[5];
            }
            // WidthShaper: M/S по полосам — до суммирования, пока Low/Mid/High разделены.
            if let Some(w) = width {
                let [w_low, w_mid, w_high] = &w.bands;
                kernel_ms_width(low_l, low_r, w_low);
                kernel_ms_width(mid_l, mid_r, w_mid);
                kernel_ms_width(high_l, high_r, w_high);
            }
            kernel_mac3(wet_l, low_l, gain_low, mid_l, gain_mid, high_l, gain_high);
            kernel_mac3(wet_r, low_r, gain_low, mid_r, gain_mid, high_r, gain_high);
        } else {
            // Байпас кроссовера: огибающая Low-полосы на весь сигнал.
            kernel_mul(wet_l, dry_l, gain_low);
            kernel_mul(wet_r, dry_r, gain_low);
            if let Some(w) = width {
                kernel_ms_width(wet_l, wet_r, &w.full);
            }
        }

        // 5. Результат. Global Mix/Output и осциллограф — в Rack, после всей цепи.
        l.iter_mut().zip(wet_l.iter()).for_each(|(d, s)| *d = *s);
        r.iter_mut().zip(wet_r.iter()).for_each(|(d, s)| *d = *s);
    }

    /// Итоговые гейны полос последнего суб-блока (для осциллографа).
    pub fn band_gains(&self) -> &[Block; NUM_BANDS] {
        &self.gain
    }

    /// Текущее (последнее) значение огибающей полосы — для внешнего мониторинга.
    pub fn envelope_value(&self, band: usize) -> f32 {
        self.envelopes.get(band).map_or(1.0, |e| e.z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{Curve, CurveNode};

    fn square_tables() -> LfoTables {
        // Жёсткий «сайдчейн»: 0 на первой половине цикла, 1 на второй.
        let c = Curve {
            nodes: vec![
                CurveNode::new(0.0, 0.0),
                CurveNode::new(0.5, 0.0),
                CurveNode::new(0.5, 1.0),
                CurveNode::new(1.0, 0.0),
            ],
        };
        LfoTables::from_curves(&[c.clone(), c.clone(), c])
    }

    #[test]
    fn one_pole_reaches_63_percent_after_tau() {
        let sr = 48_000.0;
        let a = OnePole::coefficient(1.0, sr);
        let mut op = OnePole::new(0.0);
        let input = [1.0; SUB_BLOCK];
        let mut out = ZERO;
        // τ = 1 мс = 48 сэмплов.
        op.run(a, &input, &mut out, 48);
        assert!((out[47] - 0.632).abs() < 0.01, "{}", out[47]);
    }

    /// Ступенька LFO 0→1 не даёт скачка больше, чем допускает τ.
    #[test]
    fn step_is_smoothed_per_sample() {
        let sr = 48_000.0;
        let mut vs = VolumeShaper::new(sr);
        let tables = square_tables();
        let ctl = BandControl {
            depth: 1.0,
            mix: 1.0,
            bypass: false,
        };
        let cycle = 4800.0f32; // 0.1 с
        let mut phase = 0.0f32;
        let mut prev: Option<f32> = None;
        let mut max_jump = 0.0f32;
        for _ in 0..(4800 / SUB_BLOCK) * 2 {
            let mut l = [1.0f32; SUB_BLOCK];
            let mut r = [1.0f32; SUB_BLOCK];
            let p = SubBlockParams {
                phase_start: phase,
                phase_inc: 1.0 / cycle,
                three_band: false,
                smooth_ms: 0.5,
                bands: [ctl; NUM_BANDS],
            };
            vs.process_sub_block(&mut l, &mut r, &p, &tables, None, None);
            for &y in &l {
                if let Some(pv) = prev {
                    max_jump = max_jump.max((y - pv).abs());
                }
                prev = Some(y);
            }
            phase = (phase + SUB_BLOCK as f32 / cycle).fract();
        }
        // τ = 0.5 мс = 24 сэмпла → макс. шаг ≈ a ≈ 0.041.
        assert!(max_jump < 0.05, "max jump {max_jump}");
    }

    #[test]
    fn bypassed_bands_sum_to_unity() {
        let sr = 48_000.0;
        let mut vs = VolumeShaper::new(sr);
        let bypass = BandControl {
            depth: 1.0,
            mix: 1.0,
            bypass: true,
        };
        vs.snap_band_mix(&[bypass; NUM_BANDS]);
        vs.set_crossover(200.0, 2500.0);
        let tables = square_tables();
        let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
        for blk in 0..400 {
            let mut l = [0.0f32; SUB_BLOCK];
            for (i, s) in l.iter_mut().enumerate() {
                let n = (blk * SUB_BLOCK + i) as f32;
                *s = (2.0 * std::f32::consts::PI * 1000.0 * n / sr).sin();
            }
            let input = l;
            let mut r = l;
            let p = SubBlockParams {
                phase_start: 0.1,
                phase_inc: 0.0,
                three_band: true,
                smooth_ms: 1.0,
                bands: [bypass; NUM_BANDS],
            };
            vs.process_sub_block(&mut l, &mut r, &p, &tables, None, None);
            if blk > 100 {
                e_in += input.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                e_out += l.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
            }
        }
        let db = 10.0 * (e_out / e_in).log10();
        assert!(db.abs() < 0.05, "{db} dB");
    }
}
