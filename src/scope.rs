//! Lock-free мост «аудио → GUI» для осциллографа.
//!
//! Аудио-поток не шлёт каждый сэмпл: он копит min/max (dry и wet) за окно
//! децимации и отправляет компактный `ScopePacket` вместе с фазой LFO.
//! Окно децимации подбирается так, чтобы один цикл LFO дал ≈ `SCOPE_BINS`
//! пакетов — по одному на столбец экрана, независимо от темпа и sample rate.
//!
//! GUI раскладывает пакеты по столбцам `bin = floor(phase · SCOPE_BINS)`,
//! перезаписывая старые значения. Так экранный буфер всегда содержит ровно
//! один (последний) цикл LFO.

use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::curve::NUM_BANDS;

/// Дополнительные огибающие модулей (позиция на их кривых, `0..1`).
pub const AUX_FILTER: usize = 0;
pub const AUX_DRIVE: usize = 1;
pub const AUX_CRUSH: usize = 2;
pub const AUX_PAN: usize = 3;
pub const AUX_WIDTH: usize = 4;
pub const NUM_AUX: usize = 5;

pub const SCOPE_BINS: usize = 512;
/// ~1 секунда пакетов даже при самых коротких циклах и маленьком буфере DAW.
pub const SCOPE_RING_CAPACITY: usize = 8192;

#[derive(Clone, Copy, Debug, Default)]
pub struct ScopePacket {
    pub phase: f32,
    pub dry_min: f32,
    pub dry_max: f32,
    pub wet_min: f32,
    pub wet_max: f32,
    /// Итоговая огибающая громкости каждой полосы (после one-pole сглаживания,
    /// Dry/Wet и Bypass полосы). Берётся минимум за окно децимации, чтобы
    /// короткие провалы сайдчейна не терялись между пакетами.
    pub env: [f32; NUM_BANDS],
    /// Сглаженные траектории Filter / Drive / Crush в домене кривой (`0..1`),
    /// NaN — модуль выключен.
    pub aux: [f32; NUM_AUX],
}

pub fn scope_channel() -> (Producer<ScopePacket>, Consumer<ScopePacket>) {
    RingBuffer::new(SCOPE_RING_CAPACITY)
}

/// Атомарный f32 через битовое представление (для плейхеда).
#[derive(Default)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    #[inline]
    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
    #[inline]
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Состояние транспорта, опубликованное аудио-потоком для GUI.
#[derive(Default)]
pub struct TransportShared {
    pub phase: AtomicF32,
    pub tempo: AtomicF32,
    pub playing: AtomicBool,
    /// Уровень Envelope Follower (0..1, после Env Gain).
    pub envelope: AtomicF32,
    /// Счётчик срабатываний триггера (GUI мигает при изменении).
    pub triggers: AtomicU32,
}

/// Накопитель min/max в аудио-потоке. Чистые арифметические операции,
/// никаких аллокаций.
pub struct ScopeCollector {
    dry_min: f32,
    dry_max: f32,
    wet_min: f32,
    wet_max: f32,
    env_min: [f32; NUM_BANDS],
    aux_last: [f32; NUM_AUX],
    count: u32,
    decimation: u32,
}

impl Default for ScopeCollector {
    fn default() -> Self {
        Self {
            dry_min: f32::MAX,
            dry_max: f32::MIN,
            wet_min: f32::MAX,
            wet_max: f32::MIN,
            env_min: [f32::MAX; NUM_BANDS],
            aux_last: [f32::NAN; NUM_AUX],
            count: 0,
            decimation: 64,
        }
    }
}

impl ScopeCollector {
    /// `cycle_samples` — длина цикла LFO в сэмплах при текущем темпе.
    #[inline]
    pub fn set_cycle_length(&mut self, cycle_samples: f64) {
        let d = (cycle_samples / SCOPE_BINS as f64).round();
        self.decimation = if d.is_finite() {
            d.clamp(1.0, 1.0e6) as u32
        } else {
            64
        };
    }

    #[inline(always)]
    pub fn push(
        &mut self,
        dry: f32,
        wet: f32,
        env: [f32; NUM_BANDS],
        aux: [f32; NUM_AUX],
        phase: f32,
        tx: Option<&mut Producer<ScopePacket>>,
    ) {
        self.dry_min = self.dry_min.min(dry);
        self.dry_max = self.dry_max.max(dry);
        self.wet_min = self.wet_min.min(wet);
        self.wet_max = self.wet_max.max(wet);
        for (m, e) in self.env_min.iter_mut().zip(env) {
            *m = m.min(e);
        }
        self.aux_last = aux;
        self.count += 1;
        if self.count >= self.decimation {
            if let Some(tx) = tx {
                // Если GUI закрыт или не успевает — пакет просто теряется.
                let _ = tx.push(ScopePacket {
                    phase,
                    dry_min: self.dry_min,
                    dry_max: self.dry_max,
                    wet_min: self.wet_min,
                    wet_max: self.wet_max,
                    env: self.env_min,
                    aux: self.aux_last,
                });
            }
            self.dry_min = f32::MAX;
            self.dry_max = f32::MIN;
            self.wet_min = f32::MAX;
            self.wet_max = f32::MIN;
            self.env_min = [f32::MAX; NUM_BANDS];
            self.count = 0;
        }
    }
}

/// Экранный буфер GUI: ровно один цикл LFO, индексируемый фазой.
pub struct ScopeScreen {
    pub bins: Vec<Option<ScopePacket>>,
}

impl Default for ScopeScreen {
    fn default() -> Self {
        Self {
            bins: vec![None; SCOPE_BINS],
        }
    }
}

impl ScopeScreen {
    /// Вычитывает все накопленные пакеты (GUI-поток, неблокирующе).
    pub fn drain(&mut self, rx: &mut Consumer<ScopePacket>) {
        while let Ok(p) = rx.pop() {
            let bin = ((p.phase.rem_euclid(1.0) * SCOPE_BINS as f32) as usize).min(SCOPE_BINS - 1);
            if let Some(slot) = self.bins.get_mut(bin) {
                *slot = Some(p);
            }
        }
    }

    pub fn clear(&mut self) {
        self.bins.iter_mut().for_each(|b| *b = None);
    }
}
