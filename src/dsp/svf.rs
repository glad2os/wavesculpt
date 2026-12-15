//! ZDF (TPT) State Variable Filter по Andrew Simper (Cytomic), 8 SIMD-полос.
//!
//! Каждая полоса (`lane`) имеет собственные коэффициенты и собственную матрицу
//! выхода, т.е. один экземпляр `SvfX8` за одну итерацию считает, например,
//! LP(L), LP(R), HP(L), HP(R), AP(L), AP(R) — шесть разных фильтров сразу.
//!
//! Уравнения (trapezoidal integration, zero-delay feedback):
//! ```text
//! g  = tan(π·fc/fs),  k = 1/Q
//! a1 = 1 / (1 + g·(g + k)),  a2 = g·a1,  a3 = g·a2
//! v3 = x − ic2
//! v1 = a1·ic1 + a2·v3          (band-pass)
//! v2 = ic2 + a2·ic1 + a3·v3    (low-pass)
//! ic1 = 2·v1 − ic1,  ic2 = 2·v2 − ic2
//! y  = m0·x + m1·v1 + m2·v2
//! ```
//! Матрица выхода (m0, m1, m2):
//! LP = (0, 0, 1), BP = (0, 1, 0), HP = (1, −k, −1), AP = (1, −2k, 0), PASS = (1, 0, 0).

use std::f32::consts::PI;
use wide::f32x8;

pub const BUTTERWORTH_K: f32 = std::f32::consts::SQRT_2; // 1/Q, Q = 1/√2

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvfMode {
    Lowpass,
    Highpass,
    Allpass,
    Pass,
    Off,
}

impl SvfMode {
    #[inline]
    fn mix(self, k: f32) -> (f32, f32, f32) {
        match self {
            SvfMode::Lowpass => (0.0, 0.0, 1.0),
            SvfMode::Highpass => (1.0, -k, -1.0),
            SvfMode::Allpass => (1.0, -2.0 * k, 0.0),
            SvfMode::Pass => (1.0, 0.0, 0.0),
            SvfMode::Off => (0.0, 0.0, 0.0),
        }
    }
}

#[derive(Clone, Copy)]
pub struct SvfX8 {
    // Коэффициенты (SoA: каждый вектор — один коэффициент для 8 полос).
    a1: f32x8,
    a2: f32x8,
    a3: f32x8,
    m0: f32x8,
    m1: f32x8,
    m2: f32x8,
    // Состояние интеграторов.
    ic1: f32x8,
    ic2: f32x8,
    modes: [SvfMode; 8],
}

impl SvfX8 {
    pub fn new(modes: [SvfMode; 8]) -> Self {
        let mut s = Self {
            a1: f32x8::ZERO,
            a2: f32x8::ZERO,
            a3: f32x8::ZERO,
            m0: f32x8::ZERO,
            m1: f32x8::ZERO,
            m2: f32x8::ZERO,
            ic1: f32x8::ZERO,
            ic2: f32x8::ZERO,
            modes,
        };
        s.set_cutoff(1000.0, 48_000.0, BUTTERWORTH_K);
        s
    }

    pub fn reset(&mut self) {
        self.ic1 = f32x8::ZERO;
        self.ic2 = f32x8::ZERO;
    }

    /// Пересчёт коэффициентов. Вызывается раз в суб-блок (tan() дорогой).
    /// Не аллоцирует, не паникует.
    #[inline]
    pub fn set_cutoff(&mut self, cutoff_hz: f32, sample_rate: f32, k: f32) {
        let nyq_safe = 0.49 * sample_rate;
        let fc = cutoff_hz.clamp(10.0, nyq_safe);
        let g = (PI * fc / sample_rate).tan();
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        self.a1 = f32x8::splat(a1);
        self.a2 = f32x8::splat(a2);
        self.a3 = f32x8::splat(a3);

        let mut m0 = [0.0f32; 8];
        let mut m1 = [0.0f32; 8];
        let mut m2 = [0.0f32; 8];
        for (i, mode) in self.modes.iter().enumerate() {
            let (a, b, c) = mode.mix(k);
            m0[i] = a;
            m1[i] = b;
            m2[i] = c;
        }
        self.m0 = f32x8::from(m0);
        self.m1 = f32x8::from(m1);
        self.m2 = f32x8::from(m2);
    }

    #[inline(always)]
    pub fn tick(&mut self, x: f32x8) -> f32x8 {
        let v3 = x - self.ic2;
        let v1 = self.a1 * self.ic1 + self.a2 * v3;
        let v2 = self.ic2 + self.a2 * self.ic1 + self.a3 * v3;
        let two = f32x8::splat(2.0);
        self.ic1 = two * v1 - self.ic1;
        self.ic2 = two * v2 - self.ic2;
        self.m0 * x + self.m1 * v1 + self.m2 * v2
    }
}
