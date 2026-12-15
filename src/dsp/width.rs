//! `WidthShaper` — стереобаза через Mid/Side, по полосам кроссовера.
//!
//! ```text
//! M = (L + R)·½,  S = (L − R)·½·w,   L' = M + S,  R' = M − S
//! ```
//! `w` — ширина: `0` — моно, `1` — без изменений, `2` — сверхширокое стерео.
//! Кривая: `w = 2·y` (`y = 0.5` — нейтрально).
//!
//! Модуль не владеет аудио: он готовит блоки ширины для каждой полосы
//! (`WidthBlocks`), а `VolumeShaper` применяет их к полосам ПОСЛЕ
//! кроссовера и ДО суммирования — там, где Low/Mid/High уже разделены.
//! Так ширина модулируется независимо по полосам, а Low можно держать в моно.
//!
//! Эффективная ширина полосы `b`:
//! ```text
//! w_b = (1 + amt_b·(w_lfo − 1)) · (1 − mono_b)
//! ```
//! * `amt_b` — плавный (10 мс) переключатель «модулировать эту полосу»;
//! * `mono_b` — плавный переключатель Low Mono (только Low-полоса): бас
//!   сворачивается в моно независимо от LFO — безопасно для клуба и винила.
//!
//! В режиме Full band кроссовера нет: используется `full`
//! (`1 + amt·(w_lfo − 1)`), Low Mono недоступен.

use nice_plug::prelude::{Smoother, SmoothingStyle};
use wide::f32x4;

use super::ctrl::{fill_block, CtrlEnvelope};
use super::shaper::{Block, SUB_BLOCK};
use crate::curve::{LfoTables, NUM_BANDS};

const SWITCH_RAMP_MS: f32 = 10.0;
pub const WIDTH_MAX: f32 = 2.0;

#[derive(Clone, Copy, Debug)]
pub struct WidthParams {
    pub enabled: bool,
    pub phase_start: f32,
    pub phase_inc: f32,
    /// Какие полосы модулировать: `[Low, Mid, High]`.
    pub modulate: [bool; NUM_BANDS],
    /// Принудительное моно для Low-полосы.
    pub low_mono: bool,
    pub smooth_ms: f32,
}

/// Готовые по-сэмпловые коэффициенты ширины на суб-блок.
pub struct WidthBlocks {
    pub bands: [Block; NUM_BANDS],
    pub full: Block,
}

/// SIMD M/S-ядро: `[f32; 64]` → 16 × `f32x4`, без скалярного хвоста.
#[inline(always)]
pub fn kernel_ms_width(l: &mut Block, r: &mut Block, width: &Block) {
    let half = f32x4::splat(0.5);
    let (lc, _) = l.as_chunks_mut::<4>();
    let (rc, _) = r.as_chunks_mut::<4>();
    for ((lv, rv), w) in lc
        .iter_mut()
        .zip(rc.iter_mut())
        .zip(width.as_chunks::<4>().0)
    {
        let a = f32x4::from(*lv);
        let b = f32x4::from(*rv);
        let m = (a + b) * half;
        let s = (a - b) * half * f32x4::from(*w);
        *lv = (m + s).to_array();
        *rv = (m - s).to_array();
    }
}

pub struct WidthShaper {
    envelope: CtrlEnvelope,
    amt: [Smoother<f32>; NUM_BANDS],
    full_amt: Smoother<f32>,
    mono: Smoother<f32>,
    sample_rate: f32,
    active: bool,
    w_lfo: Block,
    amt_buf: [Block; NUM_BANDS],
    full_buf: Block,
    mono_buf: Block,
    blocks: WidthBlocks,
    /// Позиция на кривой (`0..1`) — для осциллографа.
    pub env: Block,
}

impl WidthShaper {
    pub fn new(sample_rate: f32) -> Self {
        let ramp = || Smoother::new(SmoothingStyle::Linear(SWITCH_RAMP_MS));
        Self {
            envelope: CtrlEnvelope::default(),
            amt: std::array::from_fn(|_| ramp()),
            full_amt: ramp(),
            mono: ramp(),
            sample_rate: sample_rate.max(1.0),
            active: false,
            w_lfo: [1.0; SUB_BLOCK],
            amt_buf: [[0.0; SUB_BLOCK]; NUM_BANDS],
            full_buf: [0.0; SUB_BLOCK],
            mono_buf: [0.0; SUB_BLOCK],
            blocks: WidthBlocks {
                bands: [[1.0; SUB_BLOCK]; NUM_BANDS],
                full: [1.0; SUB_BLOCK],
            },
            env: [0.5; SUB_BLOCK],
        }
    }

    pub fn reset(&mut self) {
        self.envelope.unprime();
        self.active = false;
    }

    /// Мгновенно выставить переключатели (после загрузки состояния).
    pub fn snap(&mut self, p: &WidthParams) {
        for (sm, m) in self.amt.iter().zip(p.modulate) {
            sm.reset(if p.enabled && m { 1.0 } else { 0.0 });
        }
        self.full_amt.reset(if p.enabled { 1.0 } else { 0.0 });
        self.mono
            .reset(if p.enabled && p.low_mono { 1.0 } else { 0.0 });
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    fn idle(sm: &Smoother<f32>) -> bool {
        sm.steps_left() <= 0 && sm.previous_value() <= 0.0
    }

    /// Готовые блоки последнего `prepare`.
    pub fn blocks(&self) -> &WidthBlocks {
        &self.blocks
    }

    /// Рассчитать блоки ширины. `false` — модуль полностью выключен (ноль работы
    /// и в `VolumeShaper`).
    pub fn prepare(&mut self, p: &WidthParams, tables: &LfoTables, len: usize) -> bool {
        let len = len.min(SUB_BLOCK);
        let sr = self.sample_rate;
        for (sm, m) in self.amt.iter().zip(p.modulate) {
            sm.set_target(sr, if p.enabled && m { 1.0 } else { 0.0 });
        }
        self.full_amt
            .set_target(sr, if p.enabled { 1.0 } else { 0.0 });
        self.mono
            .set_target(sr, if p.enabled && p.low_mono { 1.0 } else { 0.0 });

        let all_idle =
            self.amt.iter().all(Self::idle) && Self::idle(&self.full_amt) && Self::idle(&self.mono);
        if all_idle || len == 0 {
            if self.active {
                self.envelope.unprime();
                self.active = false;
            }
            return false;
        }
        self.active = true;

        for (sm, buf) in self.amt.iter().zip(self.amt_buf.iter_mut()) {
            sm.next_block(buf, len);
        }
        self.full_amt.next_block(&mut self.full_buf, len);
        self.mono.next_block(&mut self.mono_buf, len);

        self.envelope.advance(
            |ph| tables.sample_width(ph),
            p.phase_start,
            p.phase_inc,
            p.smooth_ms,
            sr,
            len,
        );
        fill_block(&self.envelope.v, &mut self.env, len);

        // w_lfo = 2v; затем смешивание с нейтральной шириной — всё на f32x4.
        let one = f32x4::splat(1.0);
        let two = f32x4::splat(WIDTH_MAX);
        let (wl, _) = self.w_lfo.as_chunks_mut::<4>();
        for (w, v) in wl.iter_mut().zip(self.env.as_chunks::<4>().0) {
            *w = (two * f32x4::from(*v)).to_array();
        }
        let w_lfo = &self.w_lfo;
        let blend = |out: &mut Block, amt: &Block, mono: Option<&Block>| {
            let (oc, _) = out.as_chunks_mut::<4>();
            let it = oc
                .iter_mut()
                .zip(amt.as_chunks::<4>().0)
                .zip(w_lfo.as_chunks::<4>().0)
                .enumerate();
            for (k, ((o, a), w)) in it {
                let mut y = one + f32x4::from(*a) * (f32x4::from(*w) - one);
                if let Some(m) = mono.and_then(|m| m.as_chunks::<4>().0.get(k)) {
                    y *= one - f32x4::from(*m);
                }
                *o = y.to_array();
            }
        };
        let [b_low, b_mid, b_high] = &mut self.blocks.bands;
        let [a_low, a_mid, a_high] = &self.amt_buf;
        blend(b_low, a_low, Some(&self.mono_buf));
        blend(b_mid, a_mid, None);
        blend(b_high, a_high, None);
        blend(&mut self.blocks.full, &self.full_buf, None);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ms_width_extremes() {
        let mut l = [0.0f32; SUB_BLOCK];
        let mut r = [0.0f32; SUB_BLOCK];
        for i in 0..SUB_BLOCK {
            l[i] = (i as f32 * 0.1).sin();
            r[i] = (i as f32 * 0.17).cos();
        }
        let (l0, r0) = (l, r);

        let (mut a, mut b) = (l0, r0);
        kernel_ms_width(&mut a, &mut b, &[1.0; SUB_BLOCK]);
        assert!(a.iter().zip(&l0).all(|(x, y)| (x - y).abs() < 1e-6));

        let (mut a, mut b) = (l0, r0);
        kernel_ms_width(&mut a, &mut b, &[0.0; SUB_BLOCK]);
        assert!(
            a.iter().zip(&b).all(|(x, y)| (x - y).abs() < 1e-6),
            "w=0 → моно"
        );

        let (mut a, mut b) = (l0, r0);
        kernel_ms_width(&mut a, &mut b, &[2.0; SUB_BLOCK]);
        for i in 0..SUB_BLOCK {
            let s0 = (l0[i] - r0[i]) * 0.5;
            let m0 = (l0[i] + r0[i]) * 0.5;
            assert!(((a[i] - b[i]) * 0.5 - 2.0 * s0).abs() < 1e-5, "S удвоен");
            assert!(((a[i] + b[i]) * 0.5 - m0).abs() < 1e-5, "M не тронут");
        }
    }

    /// Mono-Bass: сайд-сигнал 50 Гц (Low) уходит в ноль, сайд 5 кГц (High)
    /// модулируется (здесь кривая = 1 → ширина ×2), Mid/Side на басу не трогается LFO.
    #[test]
    fn low_mono_through_crossover() {
        use crate::curve::{Curve, CurveBank};
        use crate::dsp::shaper::{BandControl, SubBlockParams, VolumeShaper};
        use std::f64::consts::PI;

        let sr = 48_000.0f32;
        let bank = CurveBank {
            curves: [Curve::flat(), Curve::flat(), Curve::flat()], // громкость не модулируется
            width: Curve::flat(),                                  // y = 1 → w = 2
            ..CurveBank::default()
        };
        let tables = LfoTables::from_bank(&bank);

        let mut vs = VolumeShaper::new(sr);
        vs.set_crossover(200.0, 2500.0);
        let mut ws = WidthShaper::new(sr);
        let wp = WidthParams {
            enabled: true,
            phase_start: 0.0,
            phase_inc: 0.0,
            modulate: [true, true, true], // даже если Low «модулируется», Low Mono сильнее
            low_mono: true,
            smooth_ms: 1.0,
        };
        ws.snap(&wp);
        let ctl = BandControl {
            depth: 0.0,
            mix: 1.0,
            bypass: false,
        };

        // Чистый Side: L = +s, R = −s на 50 Гц и 5 кГц.
        let (mut side_lo, mut side_hi, mut ref_lo, mut ref_hi) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let dft = |buf: &[f64], f: f64, n0: usize| {
            let (mut re, mut im) = (0.0, 0.0);
            for (k, y) in buf.iter().enumerate() {
                let ph = 2.0 * PI * f * (n0 + k) as f64 / sr as f64;
                re += y * ph.cos();
                im += y * ph.sin();
            }
            (re * re + im * im).sqrt()
        };
        let mut out_side = Vec::new();
        let mut in_side = Vec::new();
        let blocks = 1500;
        for b in 0..blocks {
            let mut l = [0.0f32; SUB_BLOCK];
            let mut r = [0.0f32; SUB_BLOCK];
            for i in 0..SUB_BLOCK {
                let n = (b * SUB_BLOCK + i) as f64;
                let s = 0.3 * (2.0 * PI * 50.0 * n / sr as f64).sin()
                    + 0.3 * (2.0 * PI * 5000.0 * n / sr as f64).sin();
                l[i] = s as f32;
                r[i] = -s as f32;
            }
            let side_in: Vec<f64> = l
                .iter()
                .zip(&r)
                .map(|(a, b)| 0.5 * (*a - *b) as f64)
                .collect();
            assert!(ws.prepare(&wp, &tables, SUB_BLOCK));
            let p = SubBlockParams {
                phase_start: 0.0,
                phase_inc: 0.0,
                three_band: true,
                smooth_ms: 1.0,
                bands: [ctl; NUM_BANDS],
            };
            vs.process_sub_block(&mut l, &mut r, &p, &tables, Some(ws.blocks()), None);
            if b >= blocks / 2 {
                out_side.extend(l.iter().zip(&r).map(|(a, b)| 0.5 * (*a - *b) as f64));
                in_side.extend(side_in);
            }
        }
        let n0 = blocks / 2 * SUB_BLOCK;
        side_lo += dft(&out_side, 50.0, n0);
        side_hi += dft(&out_side, 5000.0, n0);
        ref_lo += dft(&in_side, 50.0, n0);
        ref_hi += dft(&in_side, 5000.0, n0);
        let lo_db = 20.0 * (side_lo / ref_lo).log10();
        let hi_db = 20.0 * (side_hi / ref_hi).log10();
        assert!(lo_db < -40.0, "бас в сайде: {lo_db:.1} dB");
        assert!((hi_db - 6.02).abs() < 0.3, "верх ×2: {hi_db:.2} dB");
    }
}
