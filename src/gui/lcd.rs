//! Монохромный «фосфорный LCD» (оформление в стиле Phosphor Kick /
//! comfyui-phosphor-lcd): весь интерфейс рисуется в логический растр
//! интенсивностей `0..=255` (0 — бумага, 255 — люминофор), затем добавляется
//! слабое 4-соседнее свечение, растр загружается в текстуру с nearest-
//! фильтрацией и поверх кладутся сканлайны.
//!
//! Всё здесь работает только в GUI-потоке.

use nih_plug_egui::egui::{self, pos2, Color32, ColorImage, Rect, TextureHandle, TextureOptions};

use super::font::{FONT6, GLYPH_H, GLYPH_W};

/// Логический размер экрана в LCD-пикселях.
pub const W: i32 = 580;
pub const H: i32 = 372;
/// Масштаб по умолчанию (размер окна = W·2 × H·2).
pub const SCALE: u32 = 2;

pub const INK: Color32 = Color32::from_rgb(0x5f, 0xe3, 0x7a);
pub const PAPER: Color32 = Color32::from_rgb(0x0b, 0x1a, 0x10);

/// Уровни яркости.
pub const FULL: u8 = 255;
pub const DIM: u8 = 120;
pub const FAINT: u8 = 70;

pub struct Lcd {
    px: Vec<u8>,
    glow: Vec<u8>,
    lut: [Color32; 256],
    image: ColorImage,
    texture: Option<TextureHandle>,
}

impl Default for Lcd {
    fn default() -> Self {
        let n = (W * H) as usize;
        let mut lut = [PAPER; 256];
        for (i, c) in lut.iter_mut().enumerate() {
            let t = i as f32 / 255.0;
            let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
            *c = Color32::from_rgb(
                mix(PAPER.r(), INK.r()),
                mix(PAPER.g(), INK.g()),
                mix(PAPER.b(), INK.b()),
            );
        }
        Self {
            px: vec![0; n],
            glow: vec![0; n],
            lut,
            image: ColorImage::new([W as usize, H as usize], PAPER),
            texture: None,
        }
    }
}

impl Lcd {
    pub fn clear(&mut self) {
        self.px.fill(0);
    }

    #[inline]
    pub fn set(&mut self, x: i32, y: i32, v: u8) {
        if x >= 0 && y >= 0 && x < W && y < H {
            if let Some(p) = self.px.get_mut((y * W + x) as usize) {
                *p = v;
            }
        }
    }

    /// Ставит пиксель, только если он ярче существующего.
    #[inline]
    pub fn add(&mut self, x: i32, y: i32, v: u8) {
        if x >= 0 && y >= 0 && x < W && y < H {
            if let Some(p) = self.px.get_mut((y * W + x) as usize) {
                *p = (*p).max(v);
            }
        }
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, v: u8) {
        for yy in y.max(0)..(y + h).min(H) {
            for xx in x.max(0)..(x + w).min(W) {
                self.set(xx, yy, v);
            }
        }
    }

    pub fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, v: u8) {
        self.fill(x, y, w, 1, v);
        self.fill(x, y + h - 1, w, 1, v);
        self.fill(x, y, 1, h, v);
        self.fill(x + w - 1, y, 1, h, v);
    }

    pub fn hline(&mut self, x: i32, y: i32, w: i32, v: u8) {
        self.fill(x, y, w, 1, v);
    }

    /// Отрезок Брезенхэма; `dash` > 0 — пунктир с периодом `2·dash`.
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, v: u8, dash: i32) {
        let (mut x, mut y) = (x0, y0);
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut n = 0;
        loop {
            if dash <= 0 || (n / dash) % 2 == 0 {
                self.add(x, y, v);
            }
            n += 1;
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Текст пиксельным шрифтом. Не-ASCII символы заменяются.
    pub fn text(&mut self, x: i32, y: i32, s: &str, scale: i32, v: u8) {
        let mut cx = x;
        for c in sanitize(s).chars() {
            let code = c as u32;
            let idx = if (32..=126).contains(&code) {
                code - 32
            } else {
                '?' as u32 - 32
            };
            if let Some(rows) = FONT6.get(idx as usize) {
                for (r, bits) in rows.iter().enumerate() {
                    for col in 0..GLYPH_W {
                        if bits & (32 >> col) != 0 {
                            self.fill(cx + col * scale, y + r as i32 * scale, scale, scale, v);
                        }
                    }
                }
            }
            cx += GLYPH_W * scale;
        }
    }

    pub fn centered(&mut self, cx: i32, y: i32, s: &str, v: u8) {
        let n = sanitize(s).chars().count() as i32;
        self.text(cx - n * GLYPH_W / 2, y, s, 1, v);
    }

    /// Кнопка-рамка; `on` — инверсная (залитая) кнопка.
    pub fn button(&mut self, x: i32, y: i32, w: i32, h: i32, s: &str, on: bool) {
        if on {
            self.fill(x, y, w, h, FULL);
        } else {
            self.frame(x, y, w, h, FULL);
        }
        self.centered(
            x + w / 2,
            y + (h - GLYPH_H) / 2,
            s,
            if on { 0 } else { FULL },
        );
    }

    /// Монохромная картинка-интенсивность `w×h`.
    pub fn blit(&mut self, x: i32, y: i32, w: i32, h: i32, data: &[u8]) {
        for (i, v) in data.iter().enumerate().take((w * h).max(0) as usize) {
            let i = i as i32;
            self.set(x + i % w, y + i / w, *v);
        }
    }

    /// Свечение + загрузка в текстуру + вывод с сканлайнами в `rect`.
    pub fn present(&mut self, ctx: &egui::Context, painter: &egui::Painter, rect: Rect) {
        // Слабый 4-соседний «разлив» люминофора; копия, чтобы яркие штрихи
        // оставались резкими (как в Phosphor Kick).
        self.glow.copy_from_slice(&self.px);
        let w = W as usize;
        for y in 1..(H as usize - 1) {
            for x in 1..(w - 1) {
                let i = y * w + x;
                let c = self.px.get(i).copied().unwrap_or(0);
                if c > 40 {
                    continue;
                }
                let n = |j: usize| self.px.get(j).copied().unwrap_or(0) as u32;
                let sum = n(i - 1) + n(i + 1) + n(i - w) + n(i + w);
                let g = (sum * 64 / 1000).min(255) as u8;
                if let Some(o) = self.glow.get_mut(i) {
                    *o = (*o).max(g);
                }
            }
        }
        for (dst, v) in self.image.pixels.iter_mut().zip(self.glow.iter()) {
            *dst = self.lut[*v as usize];
        }
        let image = self.image.clone();
        let tex = match &mut self.texture {
            Some(t) => {
                t.set(image, TextureOptions::NEAREST);
                t
            }
            None => self.texture.insert(ctx.load_texture(
                "wavesculpt-lcd",
                image,
                TextureOptions::NEAREST,
            )),
        };
        painter.image(
            tex.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );

        // Сканлайны: нижняя половина каждого LCD-пикселя слегка затемнена.
        let s = rect.height() / H as f32;
        let dark = Color32::from_black_alpha(33);
        for y in 0..H {
            let top = rect.top() + (y as f32 + 0.5) * s;
            painter.rect_filled(
                Rect::from_min_max(pos2(rect.left(), top), pos2(rect.right(), top + s * 0.5)),
                0.0,
                dark,
            );
        }
    }
}

impl Lcd {
    /// Забыть текстуру: она принадлежит egui-контексту окна, а при повторном
    /// открытии редактора nih_plug_egui создаёт новый контекст. Без этого
    /// кадры уходят в текстуру закрытого окна, и новое окно остаётся пустым.
    pub fn forget_texture(&mut self) {
        self.texture = None;
    }
}

#[cfg(test)]
impl Lcd {
    pub fn texture_id(&self) -> Option<egui::TextureId> {
        self.texture.as_ref().map(|t| t.id())
    }

    /// Последний собранный кадр (после свечения), RGB.
    pub fn image(&self) -> &ColorImage {
        &self.image
    }
}

/// Верхний регистр + замена символов, которых нет в шрифте.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '→' | '▶' => out.push('>'),
            '←' | '◀' => out.push('<'),
            '×' => out.push('X'),
            '−' | '–' | '—' => out.push('-'),
            '∞' => out.push_str("INF"),
            '°' => out.push_str("DEG"),
            c if c.is_ascii() => out.push(c.to_ascii_uppercase()),
            _ => out.push('?'),
        }
    }
    out
}

/// Перевод между логическими LCD-координатами и экраном.
#[derive(Clone, Copy)]
pub struct View {
    pub rect: Rect,
    pub scale: f32,
}

impl View {
    pub fn new(avail: Rect) -> Self {
        let scale = (avail.width() / W as f32)
            .min(avail.height() / H as f32)
            .max(0.25);
        let size = egui::vec2(W as f32 * scale, H as f32 * scale);
        let rect = Rect::from_center_size(avail.center(), size);
        Self { rect, scale }
    }

    pub fn to_screen(self, x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::from_min_size(
            self.rect.min + egui::vec2(x as f32, y as f32) * self.scale,
            egui::vec2(w as f32, h as f32) * self.scale,
        )
    }

    /// Экран → логические координаты (дробные).
    pub fn to_lcd(self, p: egui::Pos2) -> egui::Pos2 {
        pos2(
            (p.x - self.rect.left()) / self.scale,
            (p.y - self.rect.top()) / self.scale,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_maps_to_font() {
        assert_eq!(sanitize("1/4 bar → −3 dB"), "1/4 BAR > -3 DB");
        assert!(sanitize("ш").chars().all(|c| c == '?'));
    }

    #[test]
    fn text_and_button_stay_in_bounds() {
        let mut l = Lcd::default();
        l.text(W - 3, H - 3, "OVERFLOW", 2, FULL);
        l.button(-10, -10, 40, 20, "X", true);
        l.line(-5, -5, W + 5, H + 5, FULL, 2);
        assert!(l.px.contains(&FULL));
    }
}
