//! `TimeShaper` — манипуляция временем воспроизведения (скретч, реверс,
//! статтер, tape stop) через задержку чтения, управляемую кривой LFO.
//!
//! Модель: `offset[n] = MIN_OFFSET + (1 − lfo(phase[n])) · range`.
//! Верх кривой (y = 1) — «живой» звук, низ — максимально далеко в прошлом.
//! Скорость воспроизведения `rate = 1 − Δoffset/сэмпл`:
//! * горизонтальная линия → rate 1 (обычный звук с задержкой);
//! * спад кривой с наклоном, дающим Δoffset = +1 → rate 0 (заморозка, tape stop);
//! * Δoffset = +2 → rate −1 (реверс);
//! * вертикальная ступенька → прыжок головки (статтер) → кроссфейд двух головок.
//!
//! Аудио-поток: только арифметика над заранее выделенными структурами.

use nice_plug::prelude::{Smoother, SmoothingStyle};

use super::ring::{StereoRing, MIN_OFFSET};
use crate::curve::LfoTables;

pub const SUB_BLOCK: usize = super::shaper::SUB_BLOCK;
type Block = [f32; SUB_BLOCK];

/// Максимальная длина буфера: 4 такта 4/4 при 30 BPM = 16 долей · 2 с = 32 с.
pub const MAX_BUFFER_SECONDS: f64 = 4.0 * 4.0 * 60.0 / 30.0;
/// |Δoffset| за сэмпл выше порога — это прыжок, а не скретч (|rate| > 8×).
const JUMP_THRESHOLD: f64 = 8.0;
pub const XFADE_MIN_MS: f32 = 2.0;
pub const XFADE_MAX_MS: f32 = 5.0;
const MIX_RAMP_MS: f32 = 10.0;

const FADE_TABLE_LEN: usize = 256;

/// Параметры суб-блока (уже сглаженные).
#[derive(Clone, Copy, Debug)]
pub struct TimeParams {
    pub enabled: bool,
    pub phase_start: f32,
    pub phase_inc: f32,
    /// Глубина «назад во времени» в сэмплах для y = 0.
    pub range_samples: f64,
    pub mix: f32,
    pub xfade_ms: f32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Head {
    /// Задержка относительно текущего сэмпла, в кадрах (всегда ≥ MIN_OFFSET).
    offset: f64,
    /// Δoffset за сэмпл — нужна, чтобы «уходящая» головка продолжала
    /// двигаться с прежней скоростью, а не меняла высоту тона во время фейда.
    velocity: f64,
}

/// Двойная считывающая головка с raised-cosine кроссфейдом.
struct DualPlayhead {
    active: Head,
    fading_out: Head,
    fade_pos: u32,
    fade_len: u32,
    fading: bool,
    last_target: f64,
    initialized: bool,
}

impl DualPlayhead {
    fn new() -> Self {
        Self {
            active: Head {
                offset: MIN_OFFSET,
                velocity: 0.0,
            },
            fading_out: Head {
                offset: MIN_OFFSET,
                velocity: 0.0,
            },
            fade_pos: 0,
            fade_len: 1,
            fading: false,
            last_target: MIN_OFFSET,
            initialized: false,
        }
    }

    /// Продвинуть головки на один сэмпл к целевой задержке `target`
    /// (уже ограниченной `clamp_offset`). Возвращает прогресс фейда `0..1`
    /// или `None`, если фейда нет.
    #[inline(always)]
    fn step(&mut self, target: f64, ring: &StereoRing) -> Option<f32> {
        if !self.initialized {
            self.active = Head {
                offset: target,
                velocity: 0.0,
            };
            self.last_target = target;
            self.initialized = true;
            self.fading = false;
        }

        let delta = target - self.last_target;
        self.last_target = target;

        if delta.abs() > JUMP_THRESHOLD {
            // Прыжок. Если фейд уже идёт и новая головка ещё тише старой —
            // просто переносим новую (её вклад < 50 %, щелчок неслышим):
            // так ступенька, растянутая LUT на несколько сэмплов, даёт ОДИН фейд.
            let progress = self.fade_pos as f32 / self.fade_len.max(1) as f32;
            if !self.fading || progress >= 0.5 {
                self.fading_out = self.active;
                self.fade_pos = 0;
                self.fading = true;
            }
            // Новая головка стартует с нормальной скоростью.
            self.active = Head {
                offset: target,
                velocity: 0.0,
            };
        } else {
            self.active = Head {
                offset: target,
                velocity: delta,
            };
        }

        if self.fading {
            let o = &mut self.fading_out;
            o.offset = ring.clamp_offset(o.offset + o.velocity);
            let progress = self.fade_pos as f32 / self.fade_len.max(1) as f32;
            self.fade_pos += 1;
            if self.fade_pos >= self.fade_len {
                self.fading = false;
            }
            Some(progress)
        } else {
            None
        }
    }
}

pub struct TimeShaper {
    ring: StereoRing,
    heads: DualPlayhead,
    mix_smoother: Smoother<f32>,
    /// Raised cosine `0.5 − 0.5·cos(πx)`, `x ∈ [0, 1]`: гладкая первая
    /// производная на краях, сумма весов = 1 (для коррелированного сигнала —
    /// постоянная амплитуда). Таблица вместо cos() на каждом сэмпле.
    fade_table: [f32; FADE_TABLE_LEN + 1],
    sample_rate: f32,
    // SoA-буферы суб-блока.
    phase: Block,
    offset: [f64; SUB_BLOCK],
    mix: Block,
}

impl TimeShaper {
    /// Только из `initialize()`: аллоцирует кольцевой буфер под максимальный
    /// цикл (32 с) при текущей частоте дискретизации.
    /// 48 кГц → 2²¹ кадров (16 МиБ), 192 кГц → 2²³ кадров (64 МиБ).
    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(1.0);
        let min_frames = (MAX_BUFFER_SECONDS * sr as f64).ceil() as usize + SUB_BLOCK + 8;
        let fade_table = std::array::from_fn(|i| {
            let x = i as f32 / FADE_TABLE_LEN as f32;
            0.5 - 0.5 * (std::f32::consts::PI * x).cos()
        });
        let s = Self {
            ring: StereoRing::with_min_frames(min_frames),
            heads: DualPlayhead::new(),
            mix_smoother: Smoother::new(SmoothingStyle::Linear(MIX_RAMP_MS)),
            fade_table,
            sample_rate: sr,
            phase: [0.0; SUB_BLOCK],
            offset: [MIN_OFFSET; SUB_BLOCK],
            mix: [0.0; SUB_BLOCK],
        };
        s.mix_smoother.reset(0.0);
        s
    }

    pub fn reset(&mut self) {
        self.ring.clear();
        self.heads = DualPlayhead::new();
    }

    /// Мгновенно выставить wet-уровень (после загрузки состояния).
    pub fn snap_mix(&mut self, enabled: bool, mix: f32) {
        self.mix_smoother
            .reset(if enabled { mix.clamp(0.0, 1.0) } else { 0.0 });
    }

    pub fn buffer_frames(&self) -> u64 {
        self.ring.frames()
    }

    #[inline(always)]
    fn fade_gain(&self, x: f32) -> f32 {
        let pos = x.clamp(0.0, 1.0) * FADE_TABLE_LEN as f32;
        let i = (pos as usize).min(FADE_TABLE_LEN - 1);
        let f = pos - i as f32;
        match (self.fade_table.get(i), self.fade_table.get(i + 1)) {
            (Some(a), Some(b)) => a + (b - a) * f,
            _ => 1.0,
        }
    }

    /// Обработка суб-блока на месте (`len ≤ SUB_BLOCK`).
    pub fn process_sub_block(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        p: &TimeParams,
        tables: &LfoTables,
    ) {
        let len = l.len().min(r.len()).min(SUB_BLOCK);
        if len == 0 {
            return;
        }
        let (Some(l), Some(r)) = (l.get_mut(..len), r.get_mut(..len)) else {
            return;
        };

        // 1. Запись всегда — даже при выключенном модуле, чтобы при включении
        //    в буфере уже была история и не было «дыры» тишины.
        self.ring.write_block(l, r);

        // 2. Сглаженный wet (включение/выключение — рампа 10 мс).
        let target_mix = if p.enabled {
            p.mix.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.mix_smoother.set_target(self.sample_rate, target_mix);
        self.mix_smoother.next_block(&mut self.mix, len);
        let silent =
            self.mix_smoother.steps_left() <= 0 && self.mix_smoother.previous_value() <= 0.0;
        if silent {
            // Модуль полностью выключен: чтение не нужно. Головки заново
            // «прилипнут» к кривой при включении (fade-in уже даёт mix-рампа).
            self.heads.initialized = false;
            return;
        }

        // 3. Фазы и целевые задержки (через единственную точку clamp).
        let mut ph = p.phase_start;
        let range = p.range_samples.max(0.0);
        for (x, o) in self.phase.iter_mut().zip(self.offset.iter_mut()).take(len) {
            *x = ph;
            let lfo = tables.sample_time(ph) as f64;
            *o = self
                .ring
                .clamp_offset(MIN_OFFSET + (1.0 - lfo.clamp(0.0, 1.0)) * range);
            ph += p.phase_inc;
            if ph >= 1.0 {
                ph -= 1.0;
            }
        }

        // 4. Чтение двумя головками + кроссфейд + dry/wet.
        self.heads.fade_len =
            ((p.xfade_ms.clamp(XFADE_MIN_MS, XFADE_MAX_MS) * 0.001 * self.sample_rate) as u32)
                .max(1);
        // Абсолютный индекс первого кадра суб-блока (блок уже записан).
        let base = self.ring.write_pos().wrapping_sub(len as u64);

        let io = l.iter_mut().zip(r.iter_mut());
        let ctl = self.offset.iter().zip(self.mix.iter());
        for (k, ((sl, sr), (target, mix))) in io.zip(ctl).enumerate() {
            let now = base.wrapping_add(k as u64) as f64;
            let fade = self.heads.step(*target, &self.ring);
            // Головка не может обогнать запись: offset ≥ MIN_OFFSET ⇒
            // floor(now − offset) + 2 ≤ now — последний записанный кадр.
            let new = self.ring.read_hermite(now - self.heads.active.offset);
            let wet = match fade {
                Some(x) => {
                    let old = self.ring.read_hermite(now - self.heads.fading_out.offset);
                    let g = self.fade_gain(x);
                    [
                        old[0] + (new[0] - old[0]) * g,
                        old[1] + (new[1] - old[1]) * g,
                    ]
                }
                None => new,
            };
            *sl += (wet[0] - *sl) * *mix;
            *sr += (wet[1] - *sr) * *mix;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{Curve, CurveBank, CurveNode};

    fn tables_with_time(curve: Curve) -> LfoTables {
        let bank = CurveBank {
            time: curve,
            ..CurveBank::default()
        };
        LfoTables::from_bank(&bank)
    }

    fn run(
        ts: &mut TimeShaper,
        tables: &LfoTables,
        cycle: f32,
        range: f64,
        blocks: usize,
    ) -> Vec<f32> {
        let mut out = Vec::new();
        let mut phase = 0.0f32;
        let mut n = 0usize;
        for _ in 0..blocks {
            let mut l = [0.0f32; SUB_BLOCK];
            for s in l.iter_mut() {
                *s = (2.0 * std::f32::consts::PI * 220.0 * n as f32 / 48_000.0).sin();
                n += 1;
            }
            let mut r = l;
            let p = TimeParams {
                enabled: true,
                phase_start: phase,
                phase_inc: 1.0 / cycle,
                range_samples: range,
                mix: 1.0,
                xfade_ms: 3.0,
            };
            ts.process_sub_block(&mut l, &mut r, &p, tables);
            out.extend_from_slice(&l);
            phase = (phase + SUB_BLOCK as f32 / cycle).fract();
        }
        out
    }

    #[test]
    fn flat_top_curve_is_two_sample_delay() {
        let mut ts = TimeShaper::new(48_000.0);
        ts.snap_mix(true, 1.0);
        let out = run(
            &mut ts,
            &tables_with_time(Curve::flat()),
            4800.0,
            4800.0,
            20,
        );
        for (i, y) in out.iter().enumerate().skip(10) {
            let x = (2.0 * std::f32::consts::PI * 220.0 * (i as f32 - 2.0) / 48_000.0).sin();
            assert!((y - x).abs() < 1e-3, "i={i}: {y} vs {x}");
        }
    }

    /// Статтер: ступенчатая кривая → прыжки головки. Кроссфейд должен держать
    /// межсэмпловую разность на уровне обычного синуса 220 Гц (≈ 0.029).
    #[test]
    fn stutter_jumps_are_declicked() {
        let mut ts = TimeShaper::new(48_000.0);
        ts.snap_mix(true, 1.0);
        let mut stair = Curve {
            nodes: vec![
                CurveNode::new(0.0, 1.0),
                CurveNode::new(0.25, 1.0),
                CurveNode::new(0.25, 0.3),
                CurveNode::new(0.5, 0.3),
                CurveNode::new(0.5, 0.8),
                CurveNode::new(1.0, 0.8),
            ],
        };
        stair.normalize();
        let out = run(&mut ts, &tables_with_time(stair), 9600.0, 9600.0, 600);
        let max_diff = out
            .windows(2)
            .skip(20)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 0.06, "max diff {max_diff}");
    }
}
