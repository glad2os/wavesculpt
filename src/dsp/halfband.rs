//! Полифазные half-band IIR фильтры для 2x передискретизации
//! (схема Валленберга / «HIIR» Лорана де Сораса).
//!
//! Half-band ФНЧ раскладывается на две параллельные цепочки all-pass
//! первого порядка (в домене z²):
//! ```text
//! H(z) = ½ · [A0(z²) + z⁻¹·A1(z²)],   Ai(z) = Π (aₖ + z⁻¹)/(1 + aₖ·z⁻¹)
//! ```
//! * апсэмплинг: вход подаётся в обе цепочки, их выходы — чётный и нечётный
//!   сэмплы на удвоенной частоте (полифазная форма: всё считается на
//!   низкой частоте, умножений на нули нет);
//! * даунсэмплинг: чётный/нечётный входы идут в разные цепочки, выход —
//!   полусумма.
//!
//! Каждая секция — `y = a·(x − y₋₁) + x₋₁`: одно умножение, два сложения.
//! IIR-реализация даёт почти минимально-фазовую характеристику: задержка
//! в полосе пропускания — единицы сэмплов, против десятков у линейно-фазовых FIR.
//!
//! **SIMD-раскладка `f32x4`:** `[L·путь0, R·путь0, L·путь1, R·путь1]`.
//! Обе цепочки имеют одинаковое число секций, поэтому один вектор
//! обрабатывает оба канала и обе полифазные ветви — все 4 лейна заняты.
//!
//! Коэффициенты рассчитываются из эллиптического прототипа (алгоритм
//! `PolyphaseIir2Designer` де Сораса) по числу коэффициентов и ширине
//! переходной полосы. Расчёт — в `new()`, т.е. в `initialize()`.

use std::f64::consts::PI;
use wide::f32x4;

/// Максимум пар коэффициентов (12 коэффициентов, ≈ −100 дБ подавления).
pub const MAX_PAIRS: usize = 6;

/// Набор коэффициентов half-band фильтра: `pairs[i] = [c₂ᵢ, c₂ᵢ, c₂ᵢ₊₁, c₂ᵢ₊₁]`.
#[derive(Clone, Copy)]
pub struct HalfbandDesign {
    pairs: [f32x4; MAX_PAIRS],
    n_pairs: usize,
}

impl HalfbandDesign {
    /// `n_coefs` — чётное число коэффициентов (2…12),
    /// `transition` — ширина переходной полосы в долях fs (0 < tb < 0.5),
    /// полоса пропускания `[0, 0.25 − tb]·fs`.
    pub fn new(n_coefs: usize, transition: f64) -> Self {
        let n_coefs = (n_coefs.clamp(2, MAX_PAIRS * 2) / 2) * 2;
        let coefs = compute_coefs(n_coefs, transition.clamp(1.0e-4, 0.49));
        let mut pairs = [f32x4::ZERO; MAX_PAIRS];
        for (p, [a, b]) in pairs.iter_mut().zip(coefs.as_chunks::<2>().0) {
            let (a, b) = (*a as f32, *b as f32);
            *p = f32x4::from([a, a, b, b]);
        }
        Self {
            pairs,
            n_pairs: n_coefs / 2,
        }
    }

    pub fn coefficients(&self) -> Vec<f32> {
        self.pairs[..self.n_pairs]
            .iter()
            .flat_map(|p| {
                let a = p.to_array();
                [a[0], a[2]]
            })
            .collect()
    }
}

/// Состояние цепочек all-pass (`x₋₁`, `y₋₁` на секцию).
#[derive(Clone, Copy)]
struct AllpassChain {
    design: HalfbandDesign,
    x: [f32x4; MAX_PAIRS],
    y: [f32x4; MAX_PAIRS],
}

impl AllpassChain {
    fn new(design: HalfbandDesign) -> Self {
        Self {
            design,
            x: [f32x4::ZERO; MAX_PAIRS],
            y: [f32x4::ZERO; MAX_PAIRS],
        }
    }

    fn reset(&mut self) {
        self.x = [f32x4::ZERO; MAX_PAIRS];
        self.y = [f32x4::ZERO; MAX_PAIRS];
    }

    #[inline(always)]
    fn process(&mut self, mut s: f32x4) -> f32x4 {
        let n = self.design.n_pairs.min(MAX_PAIRS);
        for ((c, x), y) in self
            .design
            .pairs
            .iter()
            .zip(self.x.iter_mut())
            .zip(self.y.iter_mut())
            .take(n)
        {
            let t = (s - *y) * *c + *x;
            *x = s;
            *y = t;
            s = t;
        }
        s
    }
}

/// Стерео 2x апсэмплер: 1 входной кадр → 2 выходных.
#[derive(Clone, Copy)]
pub struct Upsampler2x {
    chain: AllpassChain,
}

impl Upsampler2x {
    pub fn new(design: HalfbandDesign) -> Self {
        Self {
            chain: AllpassChain::new(design),
        }
    }

    pub fn reset(&mut self) {
        self.chain.reset();
    }

    /// Возвращает `[L0, R0, L1, R1]` — два кадра на удвоенной частоте.
    #[inline(always)]
    pub fn process(&mut self, l: f32, r: f32) -> f32x4 {
        self.chain.process(f32x4::from([l, r, l, r]))
    }
}

/// Стерео 2x даунсэмплер: 2 входных кадра → 1 выходной.
#[derive(Clone, Copy)]
pub struct Downsampler2x {
    chain: AllpassChain,
}

impl Downsampler2x {
    pub fn new(design: HalfbandDesign) -> Self {
        Self {
            chain: AllpassChain::new(design),
        }
    }

    pub fn reset(&mut self) {
        self.chain.reset();
    }

    /// Вход `[L0, R0, L1, R1]` (кадр 0 — раньше), выход `[L, R]`.
    #[inline(always)]
    pub fn process(&mut self, frames: f32x4) -> [f32; 2] {
        let f = frames.to_array();
        // Путь 0 получает более поздний сэмпл, путь 1 — более ранний.
        let y = self
            .chain
            .process(f32x4::from([f[2], f[3], f[0], f[1]]))
            .to_array();
        [0.5 * (y[0] + y[2]), 0.5 * (y[1] + y[3])]
    }
}

// ─────────────── Расчёт коэффициентов (эллиптический прототип) ───────────────

fn compute_coefs(n_coefs: usize, transition: f64) -> Vec<f64> {
    let (k, q) = transition_params(transition);
    let order = (n_coefs * 2 + 1) as f64;
    (0..n_coefs).map(|i| coef(i, k, q, order)).collect()
}

fn transition_params(transition: f64) -> (f64, f64) {
    let mut k = ((1.0 - transition * 2.0) * PI / 4.0).tan();
    k *= k;
    let kksqrt = (1.0 - k * k).powf(0.25);
    let e = 0.5 * (1.0 - kksqrt) / (1.0 + kksqrt);
    let e2 = e * e;
    let e4 = e2 * e2;
    let q = e * (1.0 + e4 * (2.0 + e4 * (15.0 + 150.0 * e4)));
    (k, q)
}

fn coef(index: usize, k: f64, q: f64, order: f64) -> f64 {
    let c = (index + 1) as f64;
    let num = acc_num(q, order, c) * q.powf(0.25);
    let den = acc_den(q, order, c) + 0.5;
    let ww = num / den;
    let wwsq = ww * ww;
    let x = ((1.0 - wwsq * k) * (1.0 - wwsq / k)).sqrt() / (1.0 + wwsq);
    (1.0 - x) / (1.0 + x)
}

fn acc_num(q: f64, order: f64, c: f64) -> f64 {
    let mut acc = 0.0;
    let mut sign = 1.0;
    for i in 0..64 {
        let fi = i as f64;
        let term = q.powf(fi * (fi + 1.0)) * ((fi * 2.0 + 1.0) * c * PI / order).sin() * sign;
        acc += term;
        sign = -sign;
        if term.abs() <= 1.0e-100 {
            break;
        }
    }
    acc
}

fn acc_den(q: f64, order: f64, c: f64) -> f64 {
    let mut acc = 0.0;
    let mut sign = -1.0;
    for i in 1..64 {
        let fi = i as f64;
        let term = q.powf(fi * fi) * (fi * 2.0 * c * PI / order).cos() * sign;
        acc += term;
        sign = -sign;
        if term.abs() <= 1.0e-100 {
            break;
        }
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Амплитуда цепочки «апсэмплинг → даунсэмплинг» и отдельно — подавление
    /// образов (images) апсэмплера, измеренные на синусе.
    fn upsampled_tone_db(design: HalfbandDesign, freq_norm: f64) -> (f64, f64) {
        // Синус на частоте freq_norm·fs → апсэмплинг 2x. Вычисляем DFT на
        // частоте сигнала и на частоте его зеркального образа (fs − f) в 2x-домене.
        let mut up = Upsampler2x::new(design);
        let n = 8192;
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let x = (2.0 * PI * freq_norm * i as f64).sin() as f32;
            let v = up.process(x, x).to_array();
            out.push(v[0] as f64);
            out.push(v[2] as f64);
        }
        let dft = |f: f64| {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, y) in out.iter().enumerate().skip(1024) {
                let ph = 2.0 * PI * f * i as f64;
                re += y * ph.cos();
                im += y * ph.sin();
            }
            (re * re + im * im).sqrt()
        };
        let sig = dft(freq_norm / 2.0);
        let image = dft(0.5 - freq_norm / 2.0);
        (20.0 * sig.log10(), 20.0 * (image / sig).log10())
    }

    #[test]
    fn coefficients_are_stable_allpass() {
        let d = HalfbandDesign::new(8, 0.05);
        for c in d.coefficients() {
            assert!(c > 0.0 && c < 1.0, "{c}");
        }
    }

    #[test]
    fn upsampler_rejects_images() {
        let d = HalfbandDesign::new(8, 0.05);
        // 1 кГц и 15 кГц при 48 кГц.
        for f in [1000.0 / 48_000.0, 15_000.0 / 48_000.0] {
            let (_, image_db) = upsampled_tone_db(d, f);
            assert!(image_db < -60.0, "f={f}: image {image_db} dB");
        }
    }

    #[test]
    fn up_down_roundtrip_is_transparent_in_passband() {
        let d = HalfbandDesign::new(8, 0.05);
        let mut up = Upsampler2x::new(d);
        let mut down = Downsampler2x::new(d);
        let f = 3000.0 / 48_000.0;
        let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
        for i in 0..20_000 {
            let x = (2.0 * PI * f * i as f64).sin() as f32;
            let y = down.process(up.process(x, x));
            if i > 2000 {
                e_in += (x as f64).powi(2);
                e_out += (y[0] as f64).powi(2);
            }
        }
        let db = 10.0 * (e_out / e_in).log10();
        assert!(db.abs() < 0.05, "{db} dB");
    }

    /// Даунсэмплер подавляет содержимое выше исходного Найквиста
    /// (именно это убирает алиасинг гармоник от вейвшейпера).
    #[test]
    fn downsampler_rejects_ultrasonics() {
        let d = HalfbandDesign::new(8, 0.05);
        let mut down = Downsampler2x::new(d);
        // Тон 30 кГц на частоте 96 кГц: после децимации без фильтра он бы
        // отразился в 18 кГц.
        let f = 30_000.0 / 96_000.0;
        let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
        for i in 0..20_000 {
            let a = (2.0 * PI * f * (2 * i) as f64).sin() as f32;
            let b = (2.0 * PI * f * (2 * i + 1) as f64).sin() as f32;
            let y = down.process(f32x4::from([a, a, b, b]));
            if i > 2000 {
                e_in += (a as f64).powi(2);
                e_out += (y[0] as f64).powi(2);
            }
        }
        let db = 10.0 * (e_out / e_in).log10();
        assert!(db < -60.0, "{db} dB");
    }
}
