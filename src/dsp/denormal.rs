//! Подавление денормальных чисел (FTZ/DAZ) на время вызова `process()`.
//!
//! RAII-guard выставляет флаги управления FPU при создании и восстанавливает
//! исходное состояние при `Drop`, чтобы не влиять на остальной код хоста.
//! * x86_64: MXCSR, биты FTZ (15) и DAZ (6).
//! * aarch64: FPCR, бит FZ (24) — сбрасывает и входные, и выходные денормалы.

pub struct DenormalGuard {
    #[allow(dead_code)]
    saved: u64,
}

impl DenormalGuard {
    #[inline]
    pub fn new() -> Self {
        Self {
            saved: unsafe { enable_ftz() },
        }
    }
}

impl Default for DenormalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DenormalGuard {
    #[inline]
    fn drop(&mut self) {
        unsafe { restore(self.saved) }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(deprecated)]
unsafe fn enable_ftz() -> u64 {
    use std::arch::x86_64::{_mm_getcsr, _mm_setcsr};
    const FTZ: u32 = 1 << 15;
    const DAZ: u32 = 1 << 6;
    let old = _mm_getcsr();
    _mm_setcsr(old | FTZ | DAZ);
    old as u64
}

#[cfg(target_arch = "x86_64")]
#[allow(deprecated)]
unsafe fn restore(saved: u64) {
    std::arch::x86_64::_mm_setcsr(saved as u32);
}

#[cfg(target_arch = "aarch64")]
unsafe fn enable_ftz() -> u64 {
    const FZ: u64 = 1 << 24;
    let old: u64;
    std::arch::asm!("mrs {}, fpcr", out(reg) old, options(nomem, nostack, preserves_flags));
    std::arch::asm!("msr fpcr, {}", in(reg) old | FZ, options(nomem, nostack, preserves_flags));
    old
}

#[cfg(target_arch = "aarch64")]
unsafe fn restore(saved: u64) {
    std::arch::asm!("msr fpcr, {}", in(reg) saved, options(nomem, nostack, preserves_flags));
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn enable_ftz() -> u64 {
    0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn restore(_saved: u64) {}

/// Дополнительная страховка для платформ без FTZ: крошечный знакопеременный
/// сигнал (-400 dBFS) добавляется на вход рекурсивных фильтров. Знак
/// чередуется каждый сэмпл, поэтому DC-смещение не накапливается.
pub const ANTI_DENORMAL: f32 = 1.0e-20;
