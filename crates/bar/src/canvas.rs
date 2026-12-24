//! Small RGB24 software canvas for dialogs, reusing the bar's fontdue/font
//! resolution pipeline. It intentionally contains no window-system state.

use std::collections::HashMap;

use anyhow::{Context, Result};
use fontdue::LineMetrics;
use x11rb::protocol::xproto::{Gcontext, Pixmap, Visualid, Window};
use x11rb::rust_connection::RustConnection;

use crate::font::{self, FontChain};
use crate::render::upload_rgb_image;

#[derive(Clone)]
struct Glyph {
    width: u32,
    height: u32,
    bearing_x: i32,
    bearing_y: i32,
    advance: i32,
    line_metrics: Option<LineMetrics>,
    bitmap: Vec<u8>,
}

/// A simple client-side RGB24 drawing surface.
pub struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    fonts: FontChain,
    font_size: f32,
    glyph_cache: HashMap<char, Glyph>,
}

impl Canvas {
    pub fn new(
        width: u16,
        height: u16,
        background_rgb: u32,
        font_family: &str,
        font_size: f32,
    ) -> Result<Self> {
        let width_u32 = u32::from(width);
        let height_u32 = u32::from(height);
        let len = (width_u32 as usize)
            .checked_mul(height_u32 as usize)
            .context("canvas dimensions overflow")?;
        if width == 0 || height == 0 {
            anyhow::bail!("canvas dimensions must be non-zero");
        }
        let selection = font::resolve(font_family)?;
        let fonts = FontChain::new(selection)?;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(len)
            .context("could not reserve canvas buffer")?;
        pixels.resize(len, background_rgb & 0x00ff_ffff);
        Ok(Self {
            width: width_u32,
            height: height_u32,
            pixels,
            fonts,
            font_size,
            glyph_cache: HashMap::new(),
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    fn put_pixel(&mut self, x: i32, y: i32, color: u32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let index = (y as usize) * (self.width as usize) + x as usize;
        if let Some(pixel) = self.pixels.get_mut(index) {
            *pixel = color & 0x00ff_ffff;
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, width: i32, height: i32, color: u32) {
        if width <= 0 || height <= 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(width).min(self.width as i32);
        let y1 = y.saturating_add(height).min(self.height as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                self.put_pixel(px, py, color);
            }
        }
    }

    pub fn stroke_rect(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        thickness: i32,
        color: u32,
    ) {
        if thickness <= 0 || width <= 0 || height <= 0 {
            return;
        }
        self.fill_rect(x, y, width, thickness, color);
        self.fill_rect(x, y + height - thickness, width, thickness, color);
        self.fill_rect(x, y, thickness, height, color);
        self.fill_rect(x + width - thickness, y, thickness, height, color);
    }

    fn get_glyph(&mut self, ch: char) -> Result<Option<Glyph>> {
        if let Some(glyph) = self.glyph_cache.get(&ch) {
            return Ok(Some(glyph.clone()));
        }
        let Some(font_match) = self.fonts.font_for_char(ch) else {
            return Ok(None);
        };
        let (metrics, bitmap) = font_match.font.rasterize(ch, self.font_size);
        let line_metrics = font_match.font.horizontal_line_metrics(self.font_size);
        let glyph = Glyph {
            width: metrics.width as u32,
            height: metrics.height as u32,
            bearing_x: metrics.xmin as i32,
            bearing_y: metrics.ymin as i32,
            advance: metrics.advance_width as i32,
            line_metrics,
            bitmap,
        };
        self.glyph_cache.insert(ch, glyph.clone());
        Ok(Some(glyph))
    }

    /// Width of a single line in pixels.
    pub fn measure_text(&mut self, text: &str) -> Result<i32> {
        let mut width = 0;
        for ch in text.chars() {
            if let Some(glyph) = self.get_glyph(ch)? {
                width += glyph.advance;
            }
        }
        Ok(width)
    }

    /// Draw one line of UTF-8 text with the baseline at `baseline_y`.
    pub fn draw_text(&mut self, text: &str, x: i32, baseline_y: i32, color: u32) -> Result<i32> {
        let mut cursor_x = x;
        for ch in text.chars() {
            let Some(glyph) = self.get_glyph(ch)? else {
                continue;
            };
            let glyph_x = cursor_x + glyph.bearing_x;
            let glyph_y = baseline_y - (glyph.bearing_y + glyph.height as i32);
            self.draw_glyph(&glyph, glyph_x, glyph_y, color);
            cursor_x += glyph.advance;
        }
        Ok(cursor_x - x)
    }

    fn draw_glyph(&mut self, glyph: &Glyph, x: i32, y: i32, color: u32) {
        let r = ((color >> 16) & 0xff) as u16;
        let g = ((color >> 8) & 0xff) as u16;
        let b = (color & 0xff) as u16;
        for gy in 0..glyph.height as i32 {
            for gx in 0..glyph.width as i32 {
                let px = x + gx;
                let py = y + gy;
                if px < 0 || py < 0 || px >= self.width as i32 || py >= self.height as i32 {
                    continue;
                }
                let bitmap_index = (gy * glyph.width as i32 + gx) as usize;
                let Some(&alpha_byte) = glyph.bitmap.get(bitmap_index) else {
                    continue;
                };
                let alpha = u16::from(alpha_byte);
                if alpha == 0 {
                    continue;
                }
                let index = (py as usize) * (self.width as usize) + px as usize;
                let Some(bg) = self.pixels.get(index).copied() else {
                    continue;
                };
                let bg_r = ((bg >> 16) & 0xff) as u16;
                let bg_g = ((bg >> 8) & 0xff) as u16;
                let bg_b = (bg & 0xff) as u16;
                let inv = 255 - alpha;
                let out_r = (r * alpha + bg_r * inv) / 255;
                let out_g = (g * alpha + bg_g * inv) / 255;
                let out_b = (b * alpha + bg_b * inv) / 255;
                if let Some(pixel) = self.pixels.get_mut(index) {
                    *pixel = (u32::from(out_r) << 16) | (u32::from(out_g) << 8) | u32::from(out_b);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: Gcontext,
        pixmap: Pixmap,
        depth: u8,
        visual: Visualid,
    ) -> Result<()> {
        upload_rgb_image(
            conn,
            window,
            gc,
            pixmap,
            depth,
            visual,
            self.width as u16,
            self.height as u16,
            &self.pixels,
        )
    }

    /// Line metrics of the primary font at the configured size (ascent is
    /// positive, descent negative, matching fontdue).
    pub fn line_metrics(&self) -> Option<LineMetrics> {
        self.fonts
            .primary_font()
            .horizontal_line_metrics(self.font_size)
    }
}
