//! Стерео кольцевой буфер: выравнивание под кэш-линию, размер — степень двойки,
//! дробное чтение 4-точечным кубическим Эрмитом.
//!
//! Раскладка: кадры `[L, R]` чередуются (interleaved), по 8 кадров на
//! 64-байтную кэш-линию. Для Эрмита нужны 4 соседних кадра — это 32 байта,
//! то есть одна, максимум две кэш-линии на чтение обоих каналов.
//!
//! Индексация — только `& mask`, без `%`. Позиция записи — абсолютный счётчик
//! `u64` (переполнение через ~3 млн лет при 192 кГц), поэтому «относительное
//! время» считается обычным вычитанием, без логики заворота.

/// 8 стерео-кадров = 64 байта = одна кэш-линия.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct CacheLine([[f32; 2]; 8]);

const FRAMES_PER_LINE: u64 = 8;
const LINE_SHIFT: u32 = 3;
const LINE_MASK: u64 = FRAMES_PER_LINE - 1;

/// Минимальная задержка чтения. Эрмиту в позиции `p` нужен кадр
/// `floor(p) + 2`; при `p = n − 2` это ровно `n` — последний записанный кадр.
/// Значит, при `offset ≥ 2` головка чтения никогда не обгоняет запись.
pub const MIN_OFFSET: f64 = 2.0;
/// Запас у дальнего края: Эрмиту нужен кадр `floor(p) − 1`, и он не должен
/// совпасть с ячейкой, которую уже перезаписал свежий кадр.
const FAR_GUARD: u64 = 4;

pub struct StereoRing {
    lines: Box<[CacheLine]>,
    frames: u64,
    mask: u64,
    /// Абсолютный индекс следующего записываемого кадра.
    write_pos: u64,
}

impl StereoRing {
    /// Только из `initialize()`: здесь единственная аллокация.
    pub fn with_min_frames(min_frames: usize) -> Self {
        let frames = (min_frames.max(64) as u64).next_power_of_two();
        let lines =
            vec![CacheLine([[0.0; 2]; 8]); (frames / FRAMES_PER_LINE) as usize].into_boxed_slice();
        Self {
            lines,
            frames,
            mask: frames - 1,
            write_pos: 0,
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Максимальная допустимая задержка чтения в кадрах.
    #[inline]
    pub fn max_offset(&self) -> f64 {
        (self.frames - FAR_GUARD) as f64
    }

    /// Абсолютный индекс следующего записываемого кадра.
    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.write_pos
    }

    pub fn clear(&mut self) {
        self.lines
            .iter_mut()
            .for_each(|l| *l = CacheLine([[0.0; 2]; 8]));
        self.write_pos = 0;
    }

    /// Ограничение задержки в `[MIN_OFFSET, max_offset]`. NaN → `MIN_OFFSET`.
    /// Это единственная точка, через которую проходит любая задержка чтения.
    #[inline]
    pub fn clamp_offset(&self, offset: f64) -> f64 {
        if offset.is_nan() {
            MIN_OFFSET
        } else {
            offset.clamp(MIN_OFFSET, self.max_offset())
        }
    }

    #[inline(always)]
    fn slot_mut(&mut self, abs: u64) -> Option<&mut [f32; 2]> {
        let i = abs & self.mask;
        self.lines
            .get_mut((i >> LINE_SHIFT) as usize)
            .map(|line| &mut line.0[(i & LINE_MASK) as usize])
    }

    #[inline(always)]
    fn frame(&self, abs: u64) -> [f32; 2] {
        let i = abs & self.mask;
        // `i >> 3 < lines.len()` по построению (frames = lines.len() · 8),
        // `i & 7 < 8` — индексы контролируемые, `get` лишь формальность.
        match self.lines.get((i >> LINE_SHIFT) as usize) {
            Some(line) => line.0[(i & LINE_MASK) as usize],
            None => [0.0; 2],
        }
    }

    /// Запись блока кадров. Без аллокаций, O(len).
    #[inline]
    pub fn write_block(&mut self, l: &[f32], r: &[f32]) {
        for (a, b) in l.iter().zip(r.iter()) {
            let pos = self.write_pos;
            if let Some(slot) = self.slot_mut(pos) {
                *slot = [*a, *b];
            }
            self.write_pos = pos.wrapping_add(1);
        }
    }

    /// Чтение стерео-кадра в абсолютной дробной позиции `pos` (в кадрах).
    ///
    /// 4-точечный кубический Эрмит (Catmull-Rom, «x-form» Лорана де Сораса):
    /// ```text
    /// c0 = x0
    /// c1 = ½(x1 − x₋₁)
    /// c2 = x₋₁ − 2.5·x0 + 2·x1 − ½·x2
    /// c3 = ½(x2 − x₋₁) + 1.5·(x0 − x1)
    /// y  = ((c3·t + c2)·t + c1)·t + c0
    /// ```
    /// Непрерывность значения и первой производной на стыках сегментов
    /// убирает «ступенчатые» гармоники линейной интерполяции при скретче.
    #[inline(always)]
    pub fn read_hermite(&self, pos: f64) -> [f32; 2] {
        let ip = pos.floor();
        let t = (pos - ip) as f32;
        // Отрицательная позиция (буфер ещё не заполнен) корректно заворачивается
        // в уже обнулённую область — читается тишина.
        let i0 = (ip as i64) as u64;
        let xm1 = self.frame(i0.wrapping_sub(1));
        let x0 = self.frame(i0);
        let x1 = self.frame(i0.wrapping_add(1));
        let x2 = self.frame(i0.wrapping_add(2));
        [
            hermite(xm1[0], x0[0], x1[0], x2[0], t),
            hermite(xm1[1], x0[1], x1[1], x2[1], t),
        ]
    }
}

#[inline(always)]
pub fn hermite(xm1: f32, x0: f32, x1: f32, x2: f32, t: f32) -> f32 {
    let c1 = 0.5 * (x1 - xm1);
    let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
    let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
    ((c3 * t + c2) * t + c1) * t + x0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_power_of_two_and_aligned() {
        let r = StereoRing::with_min_frames(100_000);
        assert_eq!(r.frames(), 131_072);
        assert_eq!(r.lines.as_ptr() as usize % 64, 0);
    }

    #[test]
    fn hermite_is_exact_on_integer_positions_and_cubics() {
        // Эрмит точно воспроизводит полиномы до 2-й степени.
        let f = |x: f32| 0.3 * x * x - 2.0 * x + 1.0;
        let y = hermite(f(-1.0), f(0.0), f(1.0), f(2.0), 0.37);
        assert!((y - f(0.37)).abs() < 1e-4);
        assert_eq!(hermite(1.0, 2.0, 3.0, 4.0, 0.0), 2.0);
    }

    #[test]
    fn delayed_read_matches_input() {
        let mut r = StereoRing::with_min_frames(1024);
        let l: Vec<f32> = (0..300).map(|i| i as f32).collect();
        r.write_block(&l, &l);
        let newest = (r.write_pos() - 1) as f64;
        let v = r.read_hermite(newest - 10.0);
        assert!((v[0] - 289.0).abs() < 1e-4);
        let v = r.read_hermite(newest - MIN_OFFSET - 0.5);
        assert!((v[0] - 296.5).abs() < 1e-3);
    }

    #[test]
    fn offset_is_clamped() {
        let r = StereoRing::with_min_frames(1024);
        assert_eq!(r.clamp_offset(-5.0), MIN_OFFSET);
        assert_eq!(r.clamp_offset(f64::NAN), MIN_OFFSET);
        assert_eq!(r.clamp_offset(1.0e12), r.max_offset());
    }
}
