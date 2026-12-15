//! Общая огибающая LFO на control rate для «тяжёлых» модулей
//! (Drive, Crush): кривая → one-pole (τ = Smooth) каждые `CTRL_STEP` сэмплов,
//! дальше вызывающий код сам переводит `v` в свои коэффициенты (дБ, биты,
//! частоту) — трансцендентные функции считаются 8 раз на суб-блок, а внутри
//! сэмплового цикла остаётся только линейная интерполяция.

use super::shaper::{Block, SMOOTH_MAX_MS, SMOOTH_MIN_MS, SUB_BLOCK};

pub const CTRL_STEP: usize = 8;
pub const CTRL_SHIFT: u32 = 3;
pub const CTRL_POINTS: usize = SUB_BLOCK / CTRL_STEP;
const INV_STEP: f32 = 1.0 / CTRL_STEP as f32;

/// Значения в контрольных точках: `[0]` — конец предыдущего суб-блока.
pub type CtrlPoints = [f32; CTRL_POINTS + 1];

pub struct CtrlEnvelope {
    z: f32,
    primed: bool,
    pub v: CtrlPoints,
}

impl Default for CtrlEnvelope {
    fn default() -> Self {
        Self {
            z: 1.0,
            primed: false,
            v: [1.0; CTRL_POINTS + 1],
        }
    }
}

impl CtrlEnvelope {
    /// Сбросить: следующий `advance` встанет прямо на кривую, без свипа.
    pub fn unprime(&mut self) {
        self.primed = false;
    }

    /// Рассчитать контрольные точки суб-блока длиной `len`.
    /// Возвращает индекс последней использованной точки (для «конца блока»).
    #[inline]
    pub fn advance(
        &mut self,
        curve: impl Fn(f32) -> f32,
        phase_start: f32,
        phase_inc: f32,
        smooth_ms: f32,
        sample_rate: f32,
        len: usize,
    ) -> usize {
        if !self.primed {
            self.z = curve(phase_start).clamp(0.0, 1.0);
            self.primed = true;
        }
        let tau = smooth_ms.clamp(SMOOTH_MIN_MS, SMOOTH_MAX_MS) * 0.001 * sample_rate.max(1.0);
        let a = 1.0 - (-(CTRL_STEP as f32) / tau).exp();
        self.v[0] = self.z;
        for (j, slot) in self.v.iter_mut().skip(1).enumerate() {
            let phase = phase_start + phase_inc * ((j + 1) * CTRL_STEP) as f32;
            let target = curve(phase).clamp(0.0, 1.0);
            self.z += a * (target - self.z);
            *slot = self.z;
        }
        // Состояние на конце реально обработанной части суб-блока.
        let last = (((len.max(1) - 1) >> CTRL_SHIFT) + 1).min(CTRL_POINTS);
        self.z = self.v[last];
        last
    }
}

/// Линейная интерполяция значения контрольных точек в сэмпле `i` суб-блока.
#[inline(always)]
pub fn lerp_ctrl(points: &CtrlPoints, i: usize) -> f32 {
    let j = (i >> CTRL_SHIFT).min(CTRL_POINTS - 1);
    let frac = ((i & (CTRL_STEP - 1)) + 1) as f32 * INV_STEP;
    points[j] + (points[j + 1] - points[j]) * frac
}

/// Заполнить блок интерполированными значениями (для осциллографа и т.п.).
#[inline]
pub fn fill_block(points: &CtrlPoints, out: &mut Block, len: usize) {
    for (i, o) in out.iter_mut().take(len).enumerate() {
        *o = lerp_ctrl(points, i);
    }
}
