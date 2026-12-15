//! Детектор огибающей (Envelope Follower) и детектор транзиентов (Audio Trigger).
//!
//! **Баллистика.** Однополюсный сглаживатель с раздельными коэффициентами:
//! ```text
//! coeff = exp(−1 / (t_ms · 0.001 · fs))
//! env   = x + coeff · (env − x),   coeff = attack, если x > env, иначе release
//! ```
//! За время `t` огибающая проходит 63 % пути к новому уровню.
//! * Peak — детектирует `max(|L|, |R|)`;
//! * RMS — сглаживает мощность `(L² + R²)/2`, на выходе `sqrt` (среднеквадратичное).
//!
//! **Транзиенты.** Две пиковые огибающие одного сигнала: быстрая (0.1/8 мс)
//! мгновенно реагирует на удар, медленная (15/150 мс) отстаёт. Атака — когда
//! `fast > slow · Threshold` и `fast` выше порога шума. Защита от двойных
//! срабатываний:
//! * **гистерезис (armed)** — новое срабатывание возможно только после того,
//!   как условие хотя бы раз стало ложным (удар «закончился»);
//! * **Hold** — после срабатывания детектор глух `Hold` мс (хвост бочки,
//!   флэм, второй пик от резонанса корпуса).

/// `exp(−1/(t·fs))` — коэффициент баллистики.
#[inline]
pub fn ballistic_coeff(time_ms: f32, sample_rate: f32) -> f32 {
    let samples = (time_ms.max(0.01) * 0.001 * sample_rate.max(1.0)).max(1.0e-3);
    (-1.0 / samples).exp()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetectorMode {
    Peak,
    Rms,
}

/// Значения ниже −300 дБ (по мощности) обнуляются — денормалов в хвосте нет
/// даже без FTZ.
const FLUSH: f32 = 1.0e-30;

#[derive(Clone, Copy, Debug)]
pub struct EnvelopeFollower {
    /// Состояние: амплитуда (Peak) или мощность (RMS).
    state: f32,
    attack: f32,
    release: f32,
    mode: DetectorMode,
}

impl EnvelopeFollower {
    pub fn new(attack_ms: f32, release_ms: f32, sample_rate: f32, mode: DetectorMode) -> Self {
        let mut f = Self {
            state: 0.0,
            attack: 0.0,
            release: 0.0,
            mode,
        };
        f.configure(attack_ms, release_ms, sample_rate, mode);
        f
    }

    /// Пересчёт коэффициентов: 2 × `exp` на вызов, вызывается раз в суб-блок.
    #[inline]
    pub fn configure(
        &mut self,
        attack_ms: f32,
        release_ms: f32,
        sample_rate: f32,
        mode: DetectorMode,
    ) {
        self.attack = ballistic_coeff(attack_ms, sample_rate);
        self.release = ballistic_coeff(release_ms, sample_rate);
        if mode != self.mode {
            // Смена домена (амплитуда ↔ мощность): переводим состояние.
            self.state = match mode {
                DetectorMode::Rms => self.state * self.state,
                DetectorMode::Peak => self.state.max(0.0).sqrt(),
            };
            self.mode = mode;
        }
    }

    pub fn reset(&mut self) {
        self.state = 0.0;
    }

    /// Текущий уровень огибающей (амплитуда, ≥ 0).
    #[inline(always)]
    pub fn value(&self) -> f32 {
        match self.mode {
            DetectorMode::Peak => self.state,
            DetectorMode::Rms => self.state.max(0.0).sqrt(),
        }
    }

    #[inline(always)]
    pub fn tick(&mut self, l: f32, r: f32) -> f32 {
        let x = match self.mode {
            DetectorMode::Peak => l.abs().max(r.abs()),
            DetectorMode::Rms => 0.5 * (l * l + r * r),
        };
        let a = if x > self.state {
            self.attack
        } else {
            self.release
        };
        self.state = x + a * (self.state - x);
        self.state
    }

    /// Прогнать блок, вернуть уровень на его конце.
    #[inline]
    pub fn process(&mut self, l: &[f32], r: &[f32]) -> f32 {
        for (a, b) in l.iter().zip(r.iter()) {
            self.tick(*a, *b);
        }
        if self.state < FLUSH {
            self.state = 0.0;
        }
        self.value()
    }
}

pub struct TransientDetector {
    fast: EnvelopeFollower,
    slow: EnvelopeFollower,
    ratio: f32,
    floor: f32,
    hold: u32,
    holdoff: u32,
    armed: bool,
    sample_rate: f32,
}

/// Абсолютный порог: тише −50 dBFS не триггерим (шум, хвосты ревербера).
const FLOOR_DB: f32 = -50.0;

impl TransientDetector {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(1.0);
        let mut d = Self {
            fast: EnvelopeFollower::new(0.1, 8.0, sr, DetectorMode::Peak),
            slow: EnvelopeFollower::new(15.0, 150.0, sr, DetectorMode::Peak),
            ratio: 2.0,
            floor: 10f32.powf(FLOOR_DB / 20.0),
            hold: 0,
            holdoff: 0,
            armed: true,
            sample_rate: sr,
        };
        d.configure(6.0, 100.0);
        d
    }

    /// `threshold_db` — насколько быстрая огибающая должна превысить медленную,
    /// `hold_ms` — «мёртвое время» после срабатывания.
    pub fn configure(&mut self, threshold_db: f32, hold_ms: f32) {
        self.ratio = 10f32.powf(threshold_db.clamp(0.5, 36.0) / 20.0);
        self.hold = (hold_ms.max(0.0) * 0.001 * self.sample_rate) as u32;
    }

    pub fn reset(&mut self) {
        self.fast.reset();
        self.slow.reset();
        self.holdoff = 0;
        self.armed = true;
    }

    /// Сканирует сэмплы по порядку и останавливается на первом срабатывании.
    /// Возвращает его индекс; сэмплы `0..=i` поглощены детектором, следующий
    /// вызов должен начать с `i + 1`. `None` — поглощён весь блок.
    #[inline]
    pub fn scan(&mut self, l: &[f32], r: &[f32]) -> Option<usize> {
        for (i, (a, b)) in l.iter().zip(r.iter()).enumerate() {
            let f = self.fast.tick(*a, *b);
            let s = self.slow.tick(*a, *b);
            self.holdoff = self.holdoff.saturating_sub(1);
            let hot = f > s * self.ratio && f > self.floor;
            if hot {
                if self.armed && self.holdoff == 0 {
                    self.armed = false;
                    self.holdoff = self.hold;
                    return Some(i);
                }
            } else {
                self.armed = true;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attack_and_release_time_constants() {
        let sr = 48_000.0;
        let mut f = EnvelopeFollower::new(10.0, 100.0, sr, DetectorMode::Peak);
        let ones = vec![1.0f32; 480]; // 10 мс
        let v = f.process(&ones, &ones);
        assert!((v - 0.632).abs() < 0.01, "attack {v}");
        let full = vec![1.0f32; 48_000];
        f.process(&full, &full);
        let zeros = vec![0.0f32; 4800]; // 100 мс
        let v = f.process(&zeros, &zeros);
        assert!((v - 0.368).abs() < 0.01, "release {v}");
    }

    #[test]
    fn rms_of_sine_is_0707() {
        let sr = 48_000.0;
        let mut f = EnvelopeFollower::new(50.0, 50.0, sr, DetectorMode::Rms);
        let x: Vec<f32> = (0..96_000)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / sr).sin())
            .collect();
        let v = f.process(&x, &x);
        assert!((v - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02, "{v}");
    }

    /// «Бочка»: затухающий синус 60 Гц с повторным пиком через 25 мс (флэм),
    /// удары каждые 500 мс, плюс шум −60 дБ. Ожидаем ровно один триггер на удар,
    /// не позже 1 мс от начала.
    #[test]
    fn kick_triggers_once_per_hit() {
        let sr = 48_000.0f32;
        let n = (sr * 4.0) as usize;
        let mut seed = 7u32;
        let mut x = vec![0.0f32; n];
        let hits: Vec<usize> = (0..8).map(|k| 1000 + k * 24_000).collect();
        for (i, s) in x.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *s = ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.002;
            for &h in &hits {
                for (onset, amp) in [(h, 0.9f32), (h + 1200, 0.7)] {
                    if i >= onset {
                        let t = (i - onset) as f32 / sr;
                        *s +=
                            amp * (-t * 18.0).exp() * (2.0 * std::f32::consts::PI * 60.0 * t).sin();
                    }
                }
            }
        }
        let mut d = TransientDetector::new(sr);
        d.configure(6.0, 100.0);
        let mut found = Vec::new();
        let mut pos = 0;
        while pos < n {
            match d.scan(&x[pos..], &x[pos..]) {
                Some(i) => {
                    found.push(pos + i);
                    pos += i + 1;
                }
                None => break,
            }
        }
        assert_eq!(found.len(), hits.len(), "{found:?}");
        for (f, h) in found.iter().zip(&hits) {
            assert!(*f >= *h && *f - *h < 48, "hit {h} detected at {f}");
        }
    }
}
