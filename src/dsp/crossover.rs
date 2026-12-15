//! Фазово-когерентный 3-полосный кроссовер Linkwitz-Riley 4-го порядка (24 дБ/окт).
//!
//! LR4 = два каскадных Баттерворта 2-го порядка (Q = 1/√2). Сумма LP4+HP4 одной
//! точки раздела — это all-pass 2-го порядка с тем же fc и Q = 1/√2, поэтому
//! низкая полоса дополнительно пропускается через AP(f2): тогда
//! `low + mid + high` = AP(f1)·AP(f2)·x, т.е. плоская АЧХ и согласованная фаза.
//!
//! Раскладка SIMD-полос (f32x8):
//! ```text
//! Стадия A (f1), вход  [ L,    R,    L,     R,     0,    0,    0, 0 ]
//!                выход [ lowL, lowR, restL, restR, -,    -,    -, - ]
//! Стадия B (f2), вход  [ restL,restR,restL, restR, lowL, lowR, 0, 0 ]
//!                выход [ midL, midR, highL, highR, lowL',lowR',-, - ]
//! ```
//! Каждая стадия — два каскадных `SvfX8`. В стадии B полосы 4/5 в первом
//! каскаде работают как all-pass, во втором — как pass-through.
//! Итого: 4 SIMD-тика на стерео-сэмпл вместо 14 скалярных фильтров.
//!
//! Свободные лейны несут dry для Global Mix: в стадии A полосы 6/7 — AP(f1),
//! в стадии B полосы 6/7 — AP(f2). Так dry получает ту же фазу, что и сумма
//! полос, и смешивание dry с wet не даёт провалов на частотах раздела
//! (без этого Mix 50 % при нулевой глубине давал −19 дБ на f1 и f2).

use super::svf::{SvfMode, SvfX8, BUTTERWORTH_K};
use wide::f32x8;

use SvfMode::{Allpass as AP, Highpass as HP, Lowpass as LP, Off, Pass};

pub struct Lr4Crossover3 {
    a1: SvfX8,
    a2: SvfX8,
    b1: SvfX8,
    b2: SvfX8,
    sample_rate: f32,
}

/// Результат одного сэмпла в раскладке «готово к умножению на гейны полос»:
/// `[lowL, lowR, midL, midR, highL, highR, 0, 0]`.
pub type BandsX8 = f32x8;

impl Lr4Crossover3 {
    pub fn new() -> Self {
        Self {
            a1: SvfX8::new([LP, LP, HP, HP, Off, Off, AP, AP]),
            a2: SvfX8::new([LP, LP, HP, HP, Off, Off, Pass, Pass]),
            b1: SvfX8::new([LP, LP, HP, HP, AP, AP, AP, AP]),
            b2: SvfX8::new([LP, LP, HP, HP, Pass, Pass, Pass, Pass]),
            sample_rate: 48_000.0,
        }
    }

    pub fn set_sample_rate(&mut self, sr: f32) {
        self.sample_rate = sr.max(1.0);
    }

    pub fn reset(&mut self) {
        self.a1.reset();
        self.a2.reset();
        self.b1.reset();
        self.b2.reset();
    }

    /// Вызывается раз в суб-блок со сглаженными частотами раздела.
    #[inline]
    pub fn set_frequencies(&mut self, f_low: f32, f_high: f32) {
        // Гарантируем порядок точек раздела (минимум 1 октава между ними
        // не требуется, но f_high > f_low обязательно).
        let f_high = f_high.max(f_low * 1.25);
        let sr = self.sample_rate;
        self.a1.set_cutoff(f_low, sr, BUTTERWORTH_K);
        self.a2.set_cutoff(f_low, sr, BUTTERWORTH_K);
        self.b1.set_cutoff(f_high, sr, BUTTERWORTH_K);
        self.b2.set_cutoff(f_high, sr, BUTTERWORTH_K);
    }

    #[inline(always)]
    pub fn tick(&mut self, l: f32, r: f32) -> BandsX8 {
        self.tick_with_dry(l, r, 0.0, 0.0).0
    }

    /// Как `tick`, плюс dry (`dl`, `dr`) через AP(f1)·AP(f2) в свободных
    /// лейнах — бесплатно, те же SIMD-тики.
    #[inline(always)]
    pub fn tick_with_dry(&mut self, l: f32, r: f32, dl: f32, dr: f32) -> (BandsX8, [f32; 2]) {
        let xa = f32x8::from([l, r, l, r, 0.0, 0.0, dl, dr]);
        let ya = self.a2.tick(self.a1.tick(xa));
        let a = ya.to_array();

        let xb = f32x8::from([a[2], a[3], a[2], a[3], a[0], a[1], a[6], a[7]]);
        let yb = self.b2.tick(self.b1.tick(xb));
        let b = yb.to_array();

        (
            f32x8::from([b[4], b[5], b[0], b[1], b[2], b[3], 0.0, 0.0]),
            [b[6], b[7]],
        )
    }
}

impl Default for Lr4Crossover3 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Сумма полос должна иметь единичную амплитуду (all-pass) на любой частоте.
    #[test]
    fn bands_sum_is_allpass() {
        let sr = 48_000.0;
        for &freq in &[50.0f32, 200.0, 1000.0, 2500.0, 8000.0] {
            let mut xo = Lr4Crossover3::new();
            xo.set_sample_rate(sr);
            xo.set_frequencies(200.0, 2500.0);
            let n = 48_000;
            // RMS, а не пик: на высоких частотах дискретные пики зависят от
            // фазы сэмплирования, которую all-pass как раз сдвигает.
            let mut e_in = 0.0f64;
            let mut e_out = 0.0f64;
            for i in 0..n {
                let x = (2.0 * std::f32::consts::PI * freq * i as f32 / sr).sin();
                let b = xo.tick(x, x).to_array();
                let sum = b[0] + b[2] + b[4];
                if i > n / 2 {
                    e_in += (x as f64) * (x as f64);
                    e_out += (sum as f64) * (sum as f64);
                }
            }
            let db = 10.0 * (e_out / e_in).log10();
            assert!(db.abs() < 0.05, "freq {freq}: {db} dB");
        }
    }
}
