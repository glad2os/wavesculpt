//! Часы фазы LFO: синхронизация с хостом или ретриггер (MIDI / аудио).
//!
//! Все модули считают фазу сэмпла внутри куска как `phase_start + i·phase_inc`,
//! т.е. внутри куска фаза линейна. Поэтому ретриггер реализован разбиением:
//! `process()` режет суб-блок ровно на сэмпле события, вызывает `retrigger()`
//! и продолжает новый кусок с фазы 0. Модули об этом не знают.
//!
//! * `Host` — фаза = `beats / cycle_beats` (жёстко к сетке DAW).
//! * `Midi`, `Audio` — свободная фаза, сбрасываемая триггером в 0; скорость —
//!   из темпа, умноженная на модуляцию от Envelope Follower.
//! * One-shot — после одного цикла фаза замирает в конце кривой до следующего
//!   триггера (классический sidechain-«даккинг» на каждый удар).

/// Фаза «конец кривой» для one-shot (строго < 1, чтобы не завернуться в 0).
pub const ONE_SHOT_END: f64 = 1.0 - 1.0e-6;
/// После ретриггера сглаживание огибающих не короче этого — микро-кроссфейд
/// скачка кривой даже при Smooth = 0.1 мс.
pub const RETRIGGER_DECLICK_MS: f32 = 1.0;
/// Сколько длится «окно де-клика» после ретриггера.
const DECLICK_WINDOW_MS: f64 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    Host,
    Midi,
    Audio,
}

#[derive(Clone, Copy, Debug)]
pub struct Piece {
    pub phase_start: f32,
    pub phase_inc: f32,
    /// Кусок не должен быть длиннее (для one-shot: до конца цикла).
    pub max_len: usize,
    /// Внутри окна де-клика после ретриггера.
    pub declick: bool,
}

pub struct PhaseClock {
    /// Позиция хоста в долях (всегда идёт, даже в режимах триггера).
    pub beat_pos: f64,
    /// Свободная фаза в циклах (режимы Midi/Audio).
    trig_phase: f64,
    since_trigger: u64,
    sample_rate: f64,
}

impl PhaseClock {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            beat_pos: 0.0,
            trig_phase: ONE_SHOT_END,
            since_trigger: u64::MAX,
            sample_rate: sample_rate.max(1.0) as f64,
        }
    }

    pub fn retrigger(&mut self) {
        self.trig_phase = 0.0;
        self.since_trigger = 0;
    }

    /// Параметры фазы для следующего куска.
    /// `cycle_inc` — приращение фазы за сэмпл при нормальной скорости,
    /// `rate_mult` — множитель скорости (Envelope → Rate, только Midi/Audio).
    pub fn piece(
        &self,
        mode: SyncMode,
        cycle_beats: f64,
        cycle_inc: f64,
        rate_mult: f64,
        one_shot: bool,
    ) -> Piece {
        let declick = (self.since_trigger as f64) < DECLICK_WINDOW_MS * 0.001 * self.sample_rate;
        match mode {
            SyncMode::Host => Piece {
                phase_start: (self.beat_pos / cycle_beats.max(1.0e-9)).rem_euclid(1.0) as f32,
                phase_inc: cycle_inc as f32,
                max_len: usize::MAX,
                declick,
            },
            SyncMode::Midi | SyncMode::Audio => {
                let inc = cycle_inc * rate_mult.max(0.0);
                if one_shot {
                    if self.trig_phase >= ONE_SHOT_END {
                        return Piece {
                            phase_start: ONE_SHOT_END as f32,
                            phase_inc: 0.0,
                            max_len: usize::MAX,
                            declick,
                        };
                    }
                    // Режем кусок на конце цикла, чтобы фаза не «завернулась» внутри.
                    let left = ((ONE_SHOT_END - self.trig_phase) / inc.max(1.0e-12)).ceil();
                    let max_len = if left.is_finite() {
                        left.clamp(1.0, 1.0e9) as usize
                    } else {
                        usize::MAX
                    };
                    Piece {
                        phase_start: self.trig_phase as f32,
                        phase_inc: inc as f32,
                        max_len,
                        declick,
                    }
                } else {
                    Piece {
                        phase_start: self.trig_phase.rem_euclid(1.0) as f32,
                        phase_inc: inc as f32,
                        max_len: usize::MAX,
                        declick,
                    }
                }
            }
        }
    }

    /// Продвинуть часы на `len` сэмплов куска `piece`.
    pub fn advance(&mut self, len: usize, beats_per_sample: f64, piece: &Piece, one_shot: bool) {
        self.beat_pos += len as f64 * beats_per_sample;
        self.trig_phase += len as f64 * piece.phase_inc as f64;
        if one_shot {
            self.trig_phase = self.trig_phase.min(ONE_SHOT_END);
        } else if self.trig_phase >= 1.0 {
            self.trig_phase = self.trig_phase.rem_euclid(1.0);
        }
        self.since_trigger = self.since_trigger.saturating_add(len as u64);
    }

    /// Фаза «сейчас» для плейхеда GUI.
    pub fn display_phase(&self, mode: SyncMode, cycle_beats: f64) -> f32 {
        match mode {
            SyncMode::Host => (self.beat_pos / cycle_beats.max(1.0e-9)).rem_euclid(1.0) as f32,
            _ => self.trig_phase.rem_euclid(1.0) as f32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retrigger_resets_phase_exactly() {
        let mut c = PhaseClock::new(48_000.0);
        c.retrigger();
        let inc = 1.0 / 1000.0;
        let p = c.piece(SyncMode::Midi, 1.0, inc, 1.0, false);
        assert_eq!(p.phase_start, 0.0);
        assert!(p.declick);
        c.advance(37, 0.0, &p, false);
        let p = c.piece(SyncMode::Midi, 1.0, inc, 1.0, false);
        assert!((p.phase_start - 0.037).abs() < 1e-6);
        c.retrigger();
        assert_eq!(
            c.piece(SyncMode::Midi, 1.0, inc, 1.0, false).phase_start,
            0.0
        );
    }

    #[test]
    fn one_shot_stops_at_cycle_end() {
        let mut c = PhaseClock::new(48_000.0);
        c.retrigger();
        let inc = 1.0 / 100.0;
        let mut total = 0;
        loop {
            let p = c.piece(SyncMode::Audio, 1.0, inc, 1.0, true);
            if p.phase_inc == 0.0 {
                break;
            }
            let len = p.max_len.min(64);
            // В пределах куска фаза не переходит через 1.
            assert!(p.phase_start + p.phase_inc * (len as f32 - 1.0) < 1.0);
            c.advance(len, 0.0, &p, true);
            total += len;
        }
        assert_eq!(total, 100);
        assert!(c.display_phase(SyncMode::Audio, 1.0) > 0.999);
    }

    #[test]
    fn host_mode_follows_beats() {
        let mut c = PhaseClock::new(48_000.0);
        c.beat_pos = 2.5;
        let p = c.piece(SyncMode::Host, 1.0, 0.0, 1.0, false);
        assert!((p.phase_start - 0.5).abs() < 1e-6);
    }
}
