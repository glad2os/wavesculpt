//! `PanShaper` — панорама, управляемая кривой LFO.
//!
//! Кривая: `y = 0.5` — центр (исходная стереокартина), `0` — влево, `1` — вправо.
//! `pan = (2y − 1) · Depth ∈ [−1, 1]`.
//!
//! ## Equal Power (−3 dB)
//! Стерео-панорама «как два моно-источника»: левый канал — источник в
//! позиции `posL`, правый — в `posR`; панорама сдвигает их вместе:
//! ```text
//! pan ≥ 0: posL = −1 + 2·pan, posR = +1        (левый «едет» вправо)
//! pan ≤ 0: posL = −1,         posR = +1 + 2·pan
//! ```
//! Каждый источник раскладывается по закону постоянной мощности:
//! `θ = (pos + 1)·π/4`, `gL = cos θ`, `gR = sin θ`, `gL² + gR² = 1` —
//! в центре источник даёт по −3 дБ в каждый канал, суммарная мощность не
//! проседает. При `pan = 0` матрица единичная (звук не меняется).
//!
//! SIMD: четыре коэффициента `[cos θL, cos θR, sin θL, sin θR]` считаются
//! одним полиномом `sin(π/2·u)` на `f32x4` (cos θ = sin(π/2 − θ)), затем
//! `[L, R, L, R] · g` и попарные суммы дают `outL`, `outR`.
//!
//! ## Haas
//! Психоакустическая панорама микрозадержкой: звук кажется идущим из
//! канала, который приходит раньше. `pan > 0` задерживает левый канал на
//! `pan · HaasMax`, `pan < 0` — правый. Задержка плавно меняется вслед за
//! сглаженной кривой и читается 4-точечным Эрмитом из кольцевого буфера —
//! никаких щелчков, только лёгкий доплер на быстрых свипах.
//!
//! Смена режима (Equal Power ↔ Haas) — кроссфейд длиной в один суб-блок.

use nice_plug::prelude::{Smoother, SmoothingStyle};
use wide::f32x4;

use super::ctrl::{fill_block, CtrlEnvelope};
use super::drive::sin_half_pi;
use super::ring::{StereoRing, MIN_OFFSET};
use super::shaper::{Block, SUB_BLOCK};
use crate::curve::LfoTables;

pub const HAAS_MAX_MS: f32 = 20.0;
const MIX_RAMP_MS: f32 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanMode {
    EqualPower,
    Haas,
}

#[derive(Clone, Copy, Debug)]
pub struct PanParams {
    pub enabled: bool,
    pub mode: PanMode,
    pub phase_start: f32,
    pub phase_inc: f32,
    /// Глубина `0..1`: масштаб отклонения от центра.
    pub depth: f32,
    /// Максимальная задержка Хааса при `|pan| = 1`, мс (`0..20`).
    pub haas_ms: f32,
    pub smooth_ms: f32,
}

/// Equal-power панорама одного стерео-кадра.
#[inline(always)]
pub fn equal_power(l: f32, r: f32, pan: f32) -> [f32; 2] {
    let pan = pan.clamp(-1.0, 1.0);
    // t = (pos + 1)/2 ∈ [0, 1] — доля «вправо» для каждого источника.
    let t_l = pan.max(0.0);
    let t_r = 1.0 + pan.min(0.0);
    let u = f32x4::from([1.0 - t_l, 1.0 - t_r, t_l, t_r]);
    let g = sin_half_pi(u); // [cosθL, cosθR, sinθL, sinθR]
    let v = (f32x4::from([l, r, l, r]) * g).to_array();
    [v[0] + v[1], v[2] + v[3]]
}

pub struct PanShaper {
    ring: StereoRing,
    envelope: CtrlEnvelope,
    mix_smoother: Smoother<f32>,
    sample_rate: f32,
    active: bool,
    last_mode: PanMode,
    mix: Block,
    pan: Block,
    wet: [Block; 2],
    alt: [Block; 2],
    /// Позиция на кривой (`0..1`) — для осциллографа.
    pub env: Block,
}

impl PanShaper {
    /// Из `initialize()`: буфер под 20 мс + запас, степень двойки.
    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(1.0);
        let frames = (HAAS_MAX_MS * 0.001 * sr).ceil() as usize + SUB_BLOCK + 16;
        let s = Self {
            ring: StereoRing::with_min_frames(frames),
            envelope: CtrlEnvelope::default(),
            mix_smoother: Smoother::new(SmoothingStyle::Linear(MIX_RAMP_MS)),
            sample_rate: sr,
            active: false,
            last_mode: PanMode::EqualPower,
            mix: [0.0; SUB_BLOCK],
            pan: [0.0; SUB_BLOCK],
            wet: [[0.0; SUB_BLOCK]; 2],
            alt: [[0.0; SUB_BLOCK]; 2],
            env: [0.5; SUB_BLOCK],
        };
        s.mix_smoother.reset(0.0);
        s
    }

    pub fn reset(&mut self) {
        self.ring.clear();
        self.envelope.unprime();
        self.active = false;
    }

    pub fn snap(&mut self, enabled: bool, mode: PanMode) {
        self.mix_smoother.reset(if enabled { 1.0 } else { 0.0 });
        self.last_mode = mode;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn process_sub_block(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &PanParams,
        tables: &LfoTables,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        let (Some(l), Some(r)) = (l.get_mut(..len), r.get_mut(..len)) else {
            return;
        };
        if len == 0 {
            return;
        }
        // История для Хааса пишется всегда — включение без «дыры».
        self.ring.write_block(l, r);

        self.mix_smoother
            .set_target(self.sample_rate, if p.enabled { 1.0 } else { 0.0 });
        self.mix_smoother.next_block(&mut self.mix, len);
        if self.mix_smoother.steps_left() <= 0 && self.mix_smoother.previous_value() <= 0.0 {
            if self.active {
                self.envelope.unprime();
                self.active = false;
            }
            return;
        }
        self.active = true;

        self.envelope.advance(
            |ph| tables.sample_pan(ph),
            p.phase_start,
            p.phase_inc,
            p.smooth_ms,
            self.sample_rate,
            len,
        );
        fill_block(&self.envelope.v, &mut self.env, len);
        let depth = p.depth.clamp(0.0, 1.0);
        for (pan, v) in self.pan.iter_mut().zip(self.env.iter()).take(len) {
            *pan = (2.0 * v - 1.0) * depth;
        }

        // Основной режим → wet; при смене режима старый режим → alt и кроссфейд.
        let mode_changed = p.mode != self.last_mode;
        let mut wet = std::mem::replace(&mut self.wet, [[0.0; SUB_BLOCK]; 2]);
        self.render(p.mode, l, r, p.haas_ms, len, &mut wet);
        if mode_changed {
            let mut alt = std::mem::replace(&mut self.alt, [[0.0; SUB_BLOCK]; 2]);
            self.render(self.last_mode, l, r, p.haas_ms, len, &mut alt);
            let inv = 1.0 / len as f32;
            let [wl, wr] = &mut wet;
            let [al, ar] = &alt;
            for (i, (((wl, wr), al), ar)) in wl
                .iter_mut()
                .zip(wr.iter_mut())
                .zip(al)
                .zip(ar)
                .take(len)
                .enumerate()
            {
                let g = (i + 1) as f32 * inv;
                *wl = al + (*wl - al) * g;
                *wr = ar + (*wr - ar) * g;
            }
            self.alt = alt;
            self.last_mode = p.mode;
        }

        // Dry/wet только для рампы включения/выключения.
        let [wl, wr] = &wet;
        for ((((sl, sr), wl), wr), m) in l
            .iter_mut()
            .zip(r.iter_mut())
            .zip(wl)
            .zip(wr)
            .zip(self.mix.iter())
        {
            *sl += (wl - *sl) * m;
            *sr += (wr - *sr) * m;
        }
        self.wet = wet;
    }

    fn render(
        &self,
        mode: PanMode,
        l: &[f32],
        r: &[f32],
        haas_ms: f32,
        len: usize,
        out: &mut [Block; 2],
    ) {
        let [ol, or] = out;
        match mode {
            PanMode::EqualPower => {
                let frames = l.iter().zip(r.iter()).zip(self.pan.iter());
                for (((x_l, x_r), pan), (o_l, o_r)) in
                    frames.zip(ol.iter_mut().zip(or.iter_mut())).take(len)
                {
                    let y = equal_power(*x_l, *x_r, *pan);
                    *o_l = y[0];
                    *o_r = y[1];
                }
            }
            PanMode::Haas => {
                let max_delay = (haas_ms.clamp(0.0, HAAS_MAX_MS) * 0.001 * self.sample_rate) as f64;
                // Блок уже записан: абсолютный индекс первого кадра блока.
                let base = self.ring.write_pos().wrapping_sub(len as u64);
                let it = self
                    .pan
                    .iter()
                    .zip(ol.iter_mut().zip(or.iter_mut()))
                    .take(len)
                    .enumerate();
                for (i, (pan, (o_l, o_r))) in it {
                    let now = base.wrapping_add(i as u64) as f64;
                    let pan = pan.clamp(-1.0, 1.0) as f64;
                    // pan > 0 → задерживаем левый (звук «из правого»), и наоборот.
                    let off_l = self
                        .ring
                        .clamp_offset(MIN_OFFSET + pan.max(0.0) * max_delay);
                    let off_r = self
                        .ring
                        .clamp_offset(MIN_OFFSET + (-pan).max(0.0) * max_delay);
                    *o_l = self.ring.read_hermite(now - off_l)[0];
                    *o_r = self.ring.read_hermite(now - off_r)[1];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{Curve, CurveBank, CurveNode};

    #[test]
    fn center_is_identity() {
        let y = equal_power(0.3, -0.7, 0.0);
        assert!((y[0] - 0.3).abs() < 1e-5 && (y[1] + 0.7).abs() < 1e-5);
    }

    /// Один источник (только левый канал), панорама 0 → 1 проводит его из
    /// крайнего левого в крайнее правое. Мощность постоянна, в середине −3 дБ на канал.
    #[test]
    fn equal_power_law() {
        for k in 0..=100 {
            let pan = k as f32 / 100.0;
            let y = equal_power(1.0, 0.0, pan);
            let power = y[0] * y[0] + y[1] * y[1];
            assert!((power - 1.0).abs() < 1e-5, "pan {pan}: {power}");
        }
        let mid = equal_power(1.0, 0.0, 0.5);
        let db = 20.0 * mid[0].log10();
        assert!((db + 3.01).abs() < 0.01, "{db}");
    }

    fn tables_with_pan(y: f32) -> LfoTables {
        let mut bank = CurveBank::default();
        let mut c = Curve {
            nodes: vec![CurveNode::new(0.0, y), CurveNode::new(1.0, y)],
        };
        c.normalize();
        bank.pan = c;
        LfoTables::from_bank(&bank)
    }

    #[test]
    fn haas_delays_the_far_channel() {
        let sr = 48_000.0;
        let mut ps = PanShaper::new(sr);
        ps.snap(true, PanMode::Haas);
        let tables = tables_with_pan(0.0); // крайнее лево → задержан правый
        let p = PanParams {
            enabled: true,
            mode: PanMode::Haas,
            phase_start: 0.0,
            phase_inc: 0.0,
            depth: 1.0,
            haas_ms: 10.0,
            smooth_ms: 1.0,
        };
        let mut out_l = Vec::new();
        let mut out_r = Vec::new();
        for b in 0..20 {
            let mut l = [0.0f32; SUB_BLOCK];
            if b == 4 {
                l[0] = 1.0;
            }
            let mut r = l;
            ps.process_sub_block(&mut l, &mut r, &p, &tables);
            out_l.extend(l);
            out_r.extend(r);
        }
        let peak = |v: &[f32]| {
            v.iter()
                .enumerate()
                .fold(
                    (0, 0.0f32),
                    |a, (i, x)| if x.abs() > a.1 { (i, x.abs()) } else { a },
                )
                .0
        };
        let (pl, pr) = (peak(&out_l), peak(&out_r));
        assert_eq!(pl, 4 * SUB_BLOCK + 2);
        assert_eq!(pr, 4 * SUB_BLOCK + 2 + 480);
    }

    /// Свип задержки Хааса по LFO не даёт скачков (щелчков) на синусе.
    #[test]
    fn haas_sweep_is_click_free() {
        let sr = 48_000.0;
        let mut ps = PanShaper::new(sr);
        ps.snap(true, PanMode::Haas);
        let mut bank = CurveBank::default();
        let mut c = Curve {
            nodes: vec![
                CurveNode::new(0.0, 0.0),
                CurveNode::new(0.5, 1.0),
                CurveNode::new(1.0, 0.0),
            ],
        };
        c.normalize();
        bank.pan = c;
        let tables = LfoTables::from_bank(&bank);
        let mut p = PanParams {
            enabled: true,
            mode: PanMode::Haas,
            phase_start: 0.0,
            phase_inc: 1.0 / 24_000.0,
            depth: 1.0,
            haas_ms: 20.0,
            smooth_ms: 1.0,
        };
        let mut n = 0usize;
        let mut prev: Option<f32> = None;
        let mut max_diff = 0.0f32;
        for _ in 0..1500 {
            let mut l = [0.0f32; SUB_BLOCK];
            for s in l.iter_mut() {
                *s = (2.0 * std::f32::consts::PI * 200.0 * n as f32 / sr).sin();
                n += 1;
            }
            let mut r = l;
            ps.process_sub_block(&mut l, &mut r, &p, &tables);
            for &y in &r {
                if let Some(pv) = prev {
                    max_diff = max_diff.max((y - pv).abs());
                }
                prev = Some(y);
            }
            p.phase_start = (p.phase_start + p.phase_inc * SUB_BLOCK as f32).fract();
        }
        // Шаг чистого синуса 200 Гц ≈ 0.026; доплер свипа добавляет лишь проценты.
        assert!(max_diff < 0.035, "{max_diff}");
    }
}
