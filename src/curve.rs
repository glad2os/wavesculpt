//! Движок кривых LFO: кусочные квадратичные кривые Безье + таблица (LUT)
//! для аудио-потока.
//!
//! Редактирование происходит в GUI над `Curve` (вектор узлов, допускает
//! аллокации). После каждого изменения GUI «запекает» кривую в
//! фиксированный массив `[f32; LUT_SIZE]` и публикует его через
//! `triple_buffer`. Аудио-поток видит только готовую таблицу: чтение —
//! это подмена указателя + линейная интерполяция, без аллокаций и блокировок.

use serde::{Deserialize, Serialize};

pub const NUM_BANDS: usize = 3;
pub const LUT_SIZE: usize = 2048; // степень двойки: индекс маскируется `& (LUT_SIZE-1)`
const LUT_MASK: usize = LUT_SIZE - 1;

/// Узел кривой. Сегмент `i` идёт от узла `i` к узлу `i+1`;
/// его контрольная точка Безье задана относительно прямоугольника сегмента:
/// `cx = x0 + u·(x1 − x0)`, `cy = y0 + v·(y1 − y0)`, `u, v ∈ [0, 1]`.
/// Так кривая всегда монотонна по X (однозначна как функция фазы) и не выходит
/// за пределы прямоугольника сегмента. `u = v = 0.5` — прямая.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct CurveNode {
    pub x: f32,
    pub y: f32,
    pub u: f32,
    pub v: f32,
}

impl CurveNode {
    pub fn new(x: f32, y: f32) -> Self {
        Self {
            x,
            y,
            u: 0.5,
            v: 0.5,
        }
    }
}

/// Предел узлов одной кривой. Запекание стоит O(2048 × узлы) на каждую из
/// девяти кривых, а редактор рисует их каждый кадр, поэтому состояние из
/// файла обрезается до этого числа, а редактор не даёт добавить больше.
pub const MAX_NODES: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Curve {
    /// Инвариант: `nodes.len() >= 2`, `nodes[0].x == 0`, `nodes.last().x == 1`,
    /// X строго не убывает. Значение в x=1 должно совпадать с x=0 для
    /// бесшовного цикла — это обеспечивает `normalize()`.
    pub nodes: Vec<CurveNode>,
}

impl Default for Curve {
    /// Классический sidechain-«пампинг»: провал в начале доли и плавный подъём.
    fn default() -> Self {
        let mut c = Curve {
            nodes: vec![
                CurveNode {
                    x: 0.0,
                    y: 0.0,
                    u: 0.5,
                    v: 0.5,
                },
                CurveNode {
                    x: 0.02,
                    y: 0.0,
                    u: 0.15,
                    v: 0.85,
                },
                CurveNode {
                    x: 0.55,
                    y: 1.0,
                    u: 0.5,
                    v: 0.5,
                },
                // Полная громкость до самого конца цикла и быстрый спад к
                // провалу следующей доли. Последний узел `normalize()` всё
                // равно опускает до y первого (0), поэтому без этого узла
                // кривая спадала бы линейно уже от 0.55.
                CurveNode {
                    x: 0.97,
                    y: 1.0,
                    u: 0.5,
                    v: 0.5,
                },
                CurveNode {
                    x: 1.0,
                    y: 0.0,
                    u: 0.5,
                    v: 0.5,
                },
            ],
        };
        c.normalize();
        c
    }
}

impl Curve {
    /// Горизонталь на уровне 0.5 — нейтраль для Pan (центр) и Width (×1).
    pub fn center() -> Self {
        let mut c = Curve {
            nodes: vec![CurveNode::new(0.0, 0.5), CurveNode::new(1.0, 0.5)],
        };
        c.normalize();
        c
    }

    pub fn flat() -> Self {
        let mut c = Curve {
            nodes: vec![CurveNode::new(0.0, 1.0), CurveNode::new(1.0, 1.0)],
        };
        c.normalize();
        c
    }

    /// Восстанавливает инварианты после редактирования/десериализации.
    pub fn normalize(&mut self) {
        if self.nodes.len() < 2 {
            *self = Curve {
                nodes: vec![CurveNode::new(0.0, 1.0), CurveNode::new(1.0, 1.0)],
            };
        }
        for n in &mut self.nodes {
            n.x = sanitize(n.x).clamp(0.0, 1.0);
            n.y = sanitize(n.y).clamp(0.0, 1.0);
            n.u = sanitize(n.u).clamp(0.0, 1.0);
            n.v = sanitize(n.v).clamp(0.0, 1.0);
        }
        self.nodes
            .sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        if self.nodes.len() > MAX_NODES {
            // Последний узел (x = 1) сохраняем, лишние — из середины.
            let tail = self.nodes.pop();
            self.nodes.truncate(MAX_NODES - 1);
            self.nodes.extend(tail);
        }
        let last = self.nodes.len() - 1;
        self.nodes[0].x = 0.0;
        self.nodes[last].x = 1.0;
        // Цикличность: конец равен началу.
        self.nodes[last].y = self.nodes[0].y;
    }

    /// Абсолютные координаты контрольной точки сегмента `i` (i < len-1).
    pub fn control_point(&self, i: usize) -> Option<(f32, f32)> {
        let a = self.nodes.get(i)?;
        let b = self.nodes.get(i + 1)?;
        Some((a.x + a.u * (b.x - a.x), a.y + a.v * (b.y - a.y)))
    }

    /// Значение кривой в фазе `x ∈ [0, 1]`.
    pub fn eval(&self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        // Последний сегмент, у которого x0 <= x.
        let idx = match self.nodes.iter().rposition(|n| n.x <= x) {
            Some(i) => i.min(self.nodes.len().saturating_sub(2)),
            None => 0,
        };
        let (Some(a), Some(b)) = (self.nodes.get(idx), self.nodes.get(idx + 1)) else {
            return 1.0;
        };
        let cx = a.x + a.u * (b.x - a.x);
        let cy = a.y + a.v * (b.y - a.y);
        let t = solve_quadratic_bezier_t(a.x, cx, b.x, x);
        let mt = 1.0 - t;
        mt * mt * a.y + 2.0 * mt * t * cy + t * t * b.y
    }

    /// «Запекание» в LUT для аудио-потока. Точки равномерно покрывают [0, 1).
    pub fn bake(&self, out: &mut [f32; LUT_SIZE]) {
        for (i, v) in out.iter_mut().enumerate() {
            *v = self.eval(i as f32 / LUT_SIZE as f32);
        }
    }
}

/// Решает `x(t) = (1−t)²·x0 + 2(1−t)t·cx + t²·x1` относительно `t ∈ [0, 1]`.
///
/// Раскрываем: `(x0 − 2cx + x1)·t² + 2(cx − x0)·t + (x0 − x) = 0`.
/// При `cx ∈ [x0, x1]` функция монотонна, корень в [0, 1] единственный.
/// Используем численно устойчивую форму `t = 2c / (−b − sqrt(D))`, чтобы
/// избежать катастрофического сокращения при `a → 0`.
#[inline]
pub fn solve_quadratic_bezier_t(x0: f32, cx: f32, x1: f32, x: f32) -> f32 {
    let span = x1 - x0;
    if span <= f32::EPSILON {
        return 0.0;
    }
    let a = x0 - 2.0 * cx + x1;
    let b = 2.0 * (cx - x0);
    let c = x0 - x;
    if a.abs() < 1.0e-7 {
        // Вырожденный (линейный по t) случай.
        if b.abs() < 1.0e-12 {
            return ((x - x0) / span).clamp(0.0, 1.0);
        }
        return (-c / b).clamp(0.0, 1.0);
    }
    let disc = (b * b - 4.0 * a * c).max(0.0);
    let sq = disc.sqrt();
    // Корень, отвечающий монотонной ветви: t = (−b + √D) / 2a = 2c / (−b − √D).
    let denom = -b - sq;
    let t = if denom.abs() > 1.0e-12 {
        2.0 * c / denom
    } else {
        (-b + sq) / (2.0 * a)
    };
    t.clamp(0.0, 1.0)
}

#[inline]
fn sanitize(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.5
    }
}

/// Набор «запечённых» LFO-таблиц для всех полос — единица обмена через
/// `triple_buffer`. Фиксированный размер: копирование/чтение без аллокаций.
#[derive(Clone)]
pub struct LfoTables {
    pub tables: [[f32; LUT_SIZE]; NUM_BANDS],
    /// Кривая TimeShaper: 1 = «живой» звук, 0 = максимальная задержка.
    pub time: [f32; LUT_SIZE],
    /// Кривая FilterShaper: 0 = f_min, 1 = f_max (экспоненциально).
    pub filter: [f32; LUT_SIZE],
    /// Кривая DriveShaper: 0 = Drive Min, 1 = Drive Max (в дБ).
    pub drive: [f32; LUT_SIZE],
    /// Кривая CrushShaper: 0 = чисто, 1 = Bits/Rate полностью.
    pub crush: [f32; LUT_SIZE],
    /// Кривая PanShaper: 0 = лево, 0.5 = центр, 1 = право.
    pub pan: [f32; LUT_SIZE],
    /// Кривая WidthShaper: ширина = 2·y.
    pub width: [f32; LUT_SIZE],
}

impl LfoTables {
    pub fn from_bank(bank: &CurveBank) -> Self {
        let mut t = LfoTables {
            tables: [[1.0; LUT_SIZE]; NUM_BANDS],
            time: [1.0; LUT_SIZE],
            filter: [1.0; LUT_SIZE],
            drive: [1.0; LUT_SIZE],
            crush: [1.0; LUT_SIZE],
            pan: [0.5; LUT_SIZE],
            width: [0.5; LUT_SIZE],
        };
        t.bake_from(bank);
        t
    }

    /// Только кривые громкости, Time — нейтральная (для тестов).
    pub fn from_curves(curves: &[Curve; NUM_BANDS]) -> Self {
        Self::from_bank(&CurveBank {
            curves: curves.clone(),
            time: Curve::flat(),
            filter: Curve::flat(),
            drive: Curve::flat(),
            crush: Curve::flat(),
            pan: Curve::center(),
            width: Curve::center(),
        })
    }

    pub fn bake_from(&mut self, bank: &CurveBank) {
        for (table, curve) in self.tables.iter_mut().zip(bank.curves.iter()) {
            curve.bake(table);
        }
        bank.time.bake(&mut self.time);
        bank.filter.bake(&mut self.filter);
        bank.drive.bake(&mut self.drive);
        bank.crush.bake(&mut self.crush);
        bank.pan.bake(&mut self.pan);
        bank.width.bake(&mut self.width);
    }

    #[inline(always)]
    pub fn sample_pan(&self, phase: f32) -> f32 {
        lut_lerp(&self.pan, phase)
    }

    #[inline(always)]
    pub fn sample_width(&self, phase: f32) -> f32 {
        lut_lerp(&self.width, phase)
    }

    #[inline(always)]
    pub fn sample_drive(&self, phase: f32) -> f32 {
        lut_lerp(&self.drive, phase)
    }

    #[inline(always)]
    pub fn sample_crush(&self, phase: f32) -> f32 {
        lut_lerp(&self.crush, phase)
    }

    #[inline(always)]
    pub fn sample_filter(&self, phase: f32) -> f32 {
        lut_lerp(&self.filter, phase)
    }

    #[inline(always)]
    pub fn sample_time(&self, phase: f32) -> f32 {
        lut_lerp(&self.time, phase)
    }

    /// Линейная интерполяция с заворотом фазы. Аудио-безопасно: индексы
    /// маскируются, а массив имеет фиксированный размер — паника невозможна,
    /// bounds-check устраняется компилятором.
    #[inline(always)]
    pub fn sample(&self, band: usize, phase: f32) -> f32 {
        match self.tables.get(band) {
            Some(table) => lut_lerp(table, phase),
            None => 1.0,
        }
    }
}

#[inline(always)]
fn lut_lerp(table: &[f32; LUT_SIZE], phase: f32) -> f32 {
    let pos = phase.rem_euclid(1.0) * LUT_SIZE as f32;
    let i0 = (pos as usize) & LUT_MASK;
    let i1 = (i0 + 1) & LUT_MASK;
    let frac = pos - pos.floor();
    let a = table[i0];
    let b = table[i1];
    a + (b - a) * frac
}

/// Персистентное состояние кривых (сохраняется в проект/пресет хоста).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CurveBank {
    pub curves: [Curve; NUM_BANDS],
    /// Кривая TimeShaper. `default` — совместимость со старыми проектами.
    #[serde(default = "Curve::flat")]
    pub time: Curve,
    /// Кривая FilterShaper.
    #[serde(default = "Curve::flat")]
    pub filter: Curve,
    #[serde(default = "Curve::flat")]
    pub drive: Curve,
    #[serde(default = "Curve::flat")]
    pub crush: Curve,
    #[serde(default = "Curve::center")]
    pub pan: Curve,
    #[serde(default = "Curve::center")]
    pub width: Curve,
}

/// Индекс кривой TimeShaper в редакторе (после полос громкости).
pub const TIME_CURVE: usize = NUM_BANDS;
/// Индекс кривой FilterShaper в редакторе.
pub const FILTER_CURVE: usize = NUM_BANDS + 1;
pub const DRIVE_CURVE: usize = NUM_BANDS + 2;
pub const CRUSH_CURVE: usize = NUM_BANDS + 3;
pub const PAN_CURVE: usize = NUM_BANDS + 4;
pub const WIDTH_CURVE: usize = NUM_BANDS + 5;
pub const NUM_CURVES: usize = NUM_BANDS + 6;

impl CurveBank {
    pub fn curve(&self, idx: usize) -> Option<&Curve> {
        match idx {
            TIME_CURVE => Some(&self.time),
            FILTER_CURVE => Some(&self.filter),
            DRIVE_CURVE => Some(&self.drive),
            CRUSH_CURVE => Some(&self.crush),
            PAN_CURVE => Some(&self.pan),
            WIDTH_CURVE => Some(&self.width),
            _ => self.curves.get(idx),
        }
    }

    pub fn curve_mut(&mut self, idx: usize) -> Option<&mut Curve> {
        match idx {
            TIME_CURVE => Some(&mut self.time),
            FILTER_CURVE => Some(&mut self.filter),
            DRIVE_CURVE => Some(&mut self.drive),
            CRUSH_CURVE => Some(&mut self.crush),
            PAN_CURVE => Some(&mut self.pan),
            WIDTH_CURVE => Some(&mut self.width),
            _ => self.curves.get_mut(idx),
        }
    }

    pub fn normalize(&mut self) {
        self.curves.iter_mut().for_each(Curve::normalize);
        self.time.normalize();
        self.filter.normalize();
        self.drive.normalize();
        self.crush.normalize();
        self.pan.normalize();
        self.width.normalize();
    }
}

impl Default for CurveBank {
    fn default() -> Self {
        Self {
            curves: [Curve::default(), Curve::flat(), Curve::flat()],
            time: Curve::flat(),
            filter: Curve::flat(),
            drive: Curve::flat(),
            crush: Curve::flat(),
            pan: Curve::center(),
            width: Curve::center(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_segment_is_linear() {
        let c = Curve {
            nodes: vec![CurveNode::new(0.0, 0.0), CurveNode::new(1.0, 0.0)],
        };
        assert!((c.eval(0.3) - 0.0).abs() < 1e-6);
        let mut c2 = Curve {
            nodes: vec![
                CurveNode::new(0.0, 0.0),
                CurveNode::new(0.5, 1.0),
                CurveNode::new(1.0, 0.0),
            ],
        };
        c2.normalize();
        assert!((c2.eval(0.25) - 0.5).abs() < 1e-4);
        assert!((c2.eval(0.75) - 0.5).abs() < 1e-4);
    }

    #[test]
    fn solver_inverts_bezier() {
        for &(x0, cx, x1) in &[(0.0, 0.1, 1.0), (0.2, 0.7, 0.9), (0.0, 1.0, 1.0)] {
            for k in 0..=20 {
                let t = k as f32 / 20.0;
                let mt = 1.0 - t;
                let x = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1;
                let t2 = solve_quadratic_bezier_t(x0, cx, x1, x);
                let x2 = (1.0 - t2) * (1.0 - t2) * x0 + 2.0 * (1.0 - t2) * t2 * cx + t2 * t2 * x1;
                assert!((x - x2).abs() < 1e-4, "{x0} {cx} {x1} t={t}");
            }
        }
    }

    #[test]
    fn normalize_caps_the_node_count() {
        let mut c = Curve {
            nodes: (0..10_000)
                .map(|i| CurveNode::new(i as f32 / 9_999.0, (i % 7) as f32 / 6.0))
                .collect(),
        };
        c.normalize();
        assert_eq!(c.nodes.len(), MAX_NODES);
        assert_eq!(c.nodes.first().map(|n| n.x), Some(0.0));
        assert_eq!(c.nodes.last().map(|n| n.x), Some(1.0));
        assert_eq!(c.nodes.last().map(|n| n.y), c.nodes.first().map(|n| n.y));
        assert!(c.nodes.windows(2).all(|w| w[0].x <= w[1].x));
    }

    /// Кривая по умолчанию — «пампинг»: провал в начале доли, подъём и полная
    /// громкость до конца цикла (а не треугольник, как было до узла 0.97).
    #[test]
    fn default_curve_pumps_and_holds_until_the_end() {
        let c = Curve::default();
        assert!(c.eval(0.0) < 0.01);
        assert!(c.eval(0.01) < 0.01);
        for x in [0.55, 0.7, 0.8, 0.9, 0.95] {
            assert!((c.eval(x) - 1.0).abs() < 1e-3, "{x}: {}", c.eval(x));
        }
        assert!(c.eval(0.99) < 0.5);
    }

}
