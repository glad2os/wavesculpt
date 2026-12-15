//! `CrushShaper` — снижение разрядности и частоты дискретизации.
//!
//! Кривая LFO задаёт «количество» эффекта `v ∈ [0, 1]`:
//! * `v = 0` — чисто (24 бита, исходная частота);
//! * `v = 1` — параметры Bits и Rate полностью.
//!
//! **Биты без ступенек параметра.** Число уровней `L = 2^(bits−1)` считается из
//! дробного `bits`, поэтому шаг квантования `1/L` меняется непрерывно
//! (12.0 → 11.5 → 11.0 бит — плавное сужение сетки, а не скачок 12 → 11).
//! `bits_eff = 24 − v·(24 − Bits)`.
//!
//! **Децимация — Sample & Hold с дробным накопителем фазы.**
//! `acc += rate/fs` каждый сэмпл; при `acc ≥ 1` берётся новый отсчёт.
//! Момент «захвата» лежит между сэмплами: прошло `acc/ratio` сэмплов с
//! пересечения, и вход в этот момент восстанавливается линейно
//! `x_cap = x + (x₋₁ − x)·(acc/ratio)`. Так нецелое отношение частот
//! (48 000 / 7 350 = 6.53…) не даёт джиттера длины ступенек.
//! Опционально — первый порядок удержания (линейная интерполяция между
//! захватами, «треугольник» вместо «ступеньки»): спектральные образы
//! подавляются по sinc² вместо sinc, ультразвуковой «шорох» заметно тише.
//! Ценой — задержка на одну ступеньку.

use nice_plug::prelude::{Smoother, SmoothingStyle};

use super::ctrl::{fill_block, lerp_ctrl, CtrlEnvelope, CtrlPoints, CTRL_POINTS};
use super::shaper::{Block, SUB_BLOCK};
use crate::curve::LfoTables;

const MIX_RAMP_MS: f32 = 10.0;
pub const BITS_MIN: f32 = 1.0;
pub const BITS_MAX: f32 = 24.0;
pub const RATE_MIN_HZ: f32 = 50.0;

#[derive(Clone, Copy, Debug)]
pub struct CrushParams {
    pub enabled: bool,
    pub phase_start: f32,
    pub phase_inc: f32,
    /// Разрядность при v = 1, `1..24` (дробная).
    pub bits: f32,
    /// Частота дискретизации при v = 1, Гц.
    pub rate_hz: f32,
    /// Линейная интерполяция между ступеньками S&H.
    pub smooth_steps: bool,
    pub mix: f32,
    pub smooth_ms: f32,
}

pub struct CrushShaper {
    envelope: CtrlEnvelope,
    levels_ctrl: CtrlPoints,
    ratio_ctrl: CtrlPoints,
    acc: f32,
    held: [f32; 2],
    held_prev: [f32; 2],
    x_prev: [f32; 2],
    mix_smoother: Smoother<f32>,
    sample_rate: f32,
    active: bool,
    mix: Block,
    /// Траектория `v` — для осциллографа.
    pub env: Block,
}

impl CrushShaper {
    pub fn new(sample_rate: f32) -> Self {
        let s = Self {
            envelope: CtrlEnvelope::default(),
            levels_ctrl: [1.0; CTRL_POINTS + 1],
            ratio_ctrl: [1.0; CTRL_POINTS + 1],
            acc: 0.0,
            held: [0.0; 2],
            held_prev: [0.0; 2],
            x_prev: [0.0; 2],
            mix_smoother: Smoother::new(SmoothingStyle::Linear(MIX_RAMP_MS)),
            sample_rate: sample_rate.max(1.0),
            active: false,
            mix: [0.0; SUB_BLOCK],
            env: [0.0; SUB_BLOCK],
        };
        s.mix_smoother.reset(0.0);
        s
    }

    pub fn reset(&mut self) {
        self.acc = 0.0;
        self.held = [0.0; 2];
        self.held_prev = [0.0; 2];
        self.x_prev = [0.0; 2];
        self.envelope.unprime();
        self.active = false;
    }

    pub fn snap_mix(&mut self, enabled: bool, mix: f32) {
        self.mix_smoother
            .reset(if enabled { mix.clamp(0.0, 1.0) } else { 0.0 });
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn process_sub_block(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &CrushParams,
        tables: &LfoTables,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        if len == 0 {
            return;
        }
        let target_mix = if p.enabled {
            p.mix.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.mix_smoother.set_target(self.sample_rate, target_mix);
        self.mix_smoother.next_block(&mut self.mix, len);
        if self.mix_smoother.steps_left() <= 0 && self.mix_smoother.previous_value() <= 0.0 {
            if self.active {
                self.reset();
            }
            return;
        }
        self.active = true;

        // Контрольные точки: v → уровни квантования и отношение частот (exp2/log2
        // только здесь, 9 раз на суб-блок).
        self.envelope.advance(
            |ph| tables.sample_crush(ph),
            p.phase_start,
            p.phase_inc,
            p.smooth_ms,
            self.sample_rate,
            len,
        );
        let bits = p.bits.clamp(BITS_MIN, BITS_MAX);
        let rate_log2 = (p.rate_hz.clamp(RATE_MIN_HZ, self.sample_rate) / self.sample_rate).log2();
        for ((lv, ra), v) in self
            .levels_ctrl
            .iter_mut()
            .zip(self.ratio_ctrl.iter_mut())
            .zip(self.envelope.v.iter())
        {
            let bits_eff = BITS_MAX - v * (BITS_MAX - bits);
            *lv = (bits_eff - 1.0).exp2();
            // v = 0 → ratio 1 (каждый сэмпл), v = 1 → rate/fs; экспоненциально.
            *ra = (v * rate_log2).exp2().clamp(1.0e-4, 1.0);
        }
        fill_block(&self.envelope.v, &mut self.env, len);

        let hold_mix = if p.smooth_steps { 1.0 } else { 0.0 };
        for (i, ((sl, sr), mix)) in l
            .iter_mut()
            .zip(r.iter_mut())
            .zip(self.mix.iter())
            .take(len)
            .enumerate()
        {
            let ratio = lerp_ctrl(&self.ratio_ctrl, i);
            let levels = lerp_ctrl(&self.levels_ctrl, i);
            let x = [*sl, *sr];

            // ── Sample & Hold с дробным накопителем ──
            self.acc += ratio;
            if self.acc >= 1.0 {
                self.acc -= 1.0;
                // Сколько сэмплов назад было пересечение (0..1).
                let back = (self.acc / ratio).min(1.0);
                self.held_prev = self.held;
                self.held = [
                    x[0] + (self.x_prev[0] - x[0]) * back,
                    x[1] + (self.x_prev[1] - x[1]) * back,
                ];
            }
            self.x_prev = x;

            // Ступенька или треугольник (first-order hold) — выбор без ветки.
            let t = self.acc * hold_mix;
            let y = [
                self.held[0] + (self.held_prev[0] - self.held[0]) * (hold_mix - t),
                self.held[1] + (self.held_prev[1] - self.held[1]) * (hold_mix - t),
            ];

            // ── Квантование: шаг 1/L, L дробное → непрерывная регулировка ──
            let inv = 1.0 / levels;
            let q = [(y[0] * levels).round() * inv, (y[1] * levels).round() * inv];

            *sl = x[0] + (q[0] - x[0]) * *mix;
            *sr = x[1] + (q[1] - x[1]) * *mix;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{Curve, CurveBank};

    fn tables_full_crush() -> LfoTables {
        // y = 1 → полный эффект
        let bank = CurveBank {
            crush: Curve::flat(),
            ..CurveBank::default()
        };
        LfoTables::from_bank(&bank)
    }

    fn params(bits: f32, rate: f32, smooth: bool) -> CrushParams {
        CrushParams {
            enabled: true,
            phase_start: 0.0,
            phase_inc: 0.0,
            bits,
            rate_hz: rate,
            smooth_steps: smooth,
            mix: 1.0,
            smooth_ms: 1.0,
        }
    }

    fn run(c: &mut CrushShaper, p: &CrushParams, input: &[f32]) -> Vec<f32> {
        let tables = tables_full_crush();
        let mut out = Vec::new();
        for chunk in input.chunks(SUB_BLOCK) {
            let mut l = chunk.to_vec();
            let mut r = chunk.to_vec();
            c.process_sub_block(&mut l, &mut r, p, &tables);
            out.extend(l);
        }
        out
    }

    #[test]
    fn quantizes_to_expected_grid() {
        let mut c = CrushShaper::new(48_000.0);
        c.snap_mix(true, 1.0);
        let input: Vec<f32> = (0..4096).map(|i| (i as f32 / 4096.0) * 2.0 - 1.0).collect();
        let out = run(&mut c, &params(4.0, 48_000.0, false), &input);
        // 4 бита: L = 8, сетка 1/8.
        for y in &out[256..] {
            let k = y * 8.0;
            assert!((k - k.round()).abs() < 1e-5, "{y}");
        }
    }

    #[test]
    fn bits_change_continuously() {
        // Ошибка квантования монотонно растёт при плавном уменьшении бит.
        let input: Vec<f32> = (0..8192).map(|i| (i as f32 * 0.0137).sin() * 0.9).collect();
        let mut last = 0.0f64;
        for tenth in (40..=80).rev() {
            let bits = tenth as f32 / 10.0;
            let mut c = CrushShaper::new(48_000.0);
            c.snap_mix(true, 1.0);
            let out = run(&mut c, &params(bits, 48_000.0, false), &input);
            let err: f64 = out
                .iter()
                .zip(&input)
                .skip(256)
                .map(|(a, b)| ((a - b) as f64).powi(2))
                .sum();
            assert!(err >= last * 0.9, "bits {bits}: {err} < {last}");
            last = err;
        }
    }

    #[test]
    fn sample_and_hold_holds_fractional_periods() {
        // 48 кГц → 7 350 Гц: 6.53 сэмпла на ступеньку.
        let mut c = CrushShaper::new(48_000.0);
        c.snap_mix(true, 1.0);
        let input: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 0.001).sin() * 0.5)
            .collect();
        let out = run(&mut c, &params(24.0, 7_350.0, false), &input);
        let changes = out.windows(2).skip(512).filter(|w| w[0] != w[1]).count();
        let expected = (48_000 - 513) as f64 * 7_350.0 / 48_000.0;
        assert!(
            (changes as f64 - expected).abs() / expected < 0.01,
            "{changes} vs {expected}"
        );
    }

    #[test]
    fn linear_hold_is_smoother_than_steps() {
        let input: Vec<f32> = (0..16_384).map(|i| (i as f32 * 0.02).sin() * 0.8).collect();
        let roughness = |smooth: bool| {
            let mut c = CrushShaper::new(48_000.0);
            c.snap_mix(true, 1.0);
            let out = run(&mut c, &params(24.0, 4_000.0, smooth), &input);
            out.windows(2)
                .skip(512)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0f32, f32::max)
        };
        assert!(roughness(true) < roughness(false) * 0.5);
    }
}
