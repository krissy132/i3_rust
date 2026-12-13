//! Rendering for the status bar using fontdue for UTF-8 text rendering.

use anyhow::{Context, Result};
use fontdue::{Font, FontSettings};
use std::collections::HashMap;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, GC, Gcontext, ImageFormat, Pixmap, Rectangle,
};
use x11rb::rust_connection::RustConnection;

use crate::config::BarConfig;
use crate::modules::ModuleOutput;

/// A cached glyph bitmap.
#[derive(Clone)]
struct GlyphCache {
    /// Glyph width in pixels.
    width: u32,
    /// Glyph height in pixels.
    height: u32,
    /// Glyph bearing X (left offset).
    bearing_x: i32,
    /// Glyph bearing Y (top offset).
    bearing_y: i32,
    /// Glyph advance width.
    advance: i32,
    /// Glyph bitmap data (alpha values, 8 bits per pixel).
    bitmap: Vec<u8>,
}

/// Renderer for the status bar using fontdue for UTF-8 text rendering.
pub struct BarRenderer {
    conn: Arc<RustConnection>,
    window: x11rb::protocol::xproto::Window,
    gc: Gcontext,
    config: BarConfig,
    width: u32,
    height: u32,
    /// Fontdue font for text rendering.
    font: Font,
    /// Font size in points.
    font_size: f64,
    /// Glyph cache: character -> glyph data.
    glyph_cache: HashMap<char, GlyphCache>,
    /// Background pixel value.
    bg_pixel: u32,
    /// Foreground pixel value.
    fg_pixel: u32,
    /// Pixmap for double-buffered rendering.
    pixmap: Option<Pixmap>,
    /// Image buffer for rendering (RGB24, native byte order).
    image_buffer: Vec<u32>,
    /// Screen number for multi-monitor setups.
    screen_num: usize,
}

impl BarRenderer {
    /// Create a new renderer.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn: Arc<RustConnection>,
        window: x11rb::protocol::xproto::Window,
        colormap: x11rb::protocol::xproto::Colormap,
        _visual: x11rb::protocol::xproto::Visualid,
        _depth: u8,
        config: BarConfig,
        initial_width: u32,
        initial_height: u32,
        screen_num: usize,
    ) -> Result<Self> {
        // Parse colors
        let bg_pixel = Self::parse_color(&config.background, &conn, colormap)?;
        let fg_pixel = Self::parse_color(&config.foreground, &conn, colormap)?;

        // Create GC
        let gc: Gcontext = conn.generate_id()?;
        conn.create_gc(
            gc,
            window,
            &x11rb::protocol::xproto::CreateGCAux::new()
                .foreground(fg_pixel)
                .background(bg_pixel)
                .graphics_exposures(0),
        )?;

        // Set window background
        let aux = ChangeWindowAttributesAux::new().background_pixel(bg_pixel);
        conn.change_window_attributes(window, &aux)?.check()?;

        // Load font using fontdue
        let font_path = Self::find_font_path(&config.font_family)?;
        let font_data = std::fs::read(&font_path).context("Failed to read font file")?;
        let font = Font::from_bytes(font_data, FontSettings::default())
            .map_err(|e| anyhow::anyhow!("Failed to load font: {}", e))?;

        // Create pixmap for double-buffered rendering using the correct screen
        let pixmap = conn.generate_id()?;
        let screen_info = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| anyhow::anyhow!("Invalid screen number: {}", screen_num))?;
        let screen_depth = screen_info.root_depth;
        conn.create_pixmap(
            screen_depth,
            pixmap,
            window,
            initial_width as u16,
            initial_height as u16,
        )?
        .check()?;

        // Image buffer for rendering (RGB24 packed in u32)
        let image_buffer = vec![bg_pixel; (initial_width * initial_height) as usize];
        let font_size = config.font_size as f64;

        Ok(Self {
            conn,
            window,
            gc,
            config,
            width: initial_width,
            height: initial_height,
            font,
            font_size,
            glyph_cache: HashMap::new(),
            bg_pixel,
            fg_pixel,
            pixmap: Some(pixmap),
            image_buffer,
            screen_num,
        })
    }

    /// Find a TTF font file for the given font family.
    fn find_font_path(family: &str) -> Result<std::path::PathBuf> {
        // Common font directories
        let font_dirs = [
            "/usr/share/fonts",
            "/usr/local/share/fonts",
            "/run/current-system/sw/share/fonts", // NixOS
            "~/.fonts",
            "~/.local/share/fonts",
        ];

        // Font file patterns to try (in order of preference)
        let patterns = [
            format!("**/*{}*.ttf", family),
            format!("**/*{}*.TTF", family),
            "**/DejaVuSans.ttf".to_string(),
            "**/DejaVuSansMono.ttf".to_string(),
            "**/NotoSans-Regular.ttf".to_string(),
            "**/LiberationSans-Regular.ttf".to_string(),
            "**/monospace.ttf".to_string(),
            "**/*.ttf".to_string(),
        ];

        for dir in &font_dirs {
            let dir_path = shellexpand::tilde(dir);
            for pattern in &patterns {
                let full_pattern = format!("{}/{}", dir_path, pattern);
                if let Ok(matches) = glob::glob(&full_pattern) {
                    for entry in matches.flatten() {
                        if entry.exists() {
                            return Ok(entry);
                        }
                    }
                }
            }
        }

        anyhow::bail!("No suitable TTF font found for family: {}", family);
    }

    /// Parse a hex color string to X11 pixel value.
    fn parse_color(
        color: &str,
        conn: &RustConnection,
        colormap: x11rb::protocol::xproto::Colormap,
    ) -> Result<u32> {
        let color = color.trim_start_matches('#');
        if color.len() != 6 {
            return Ok(0);
        }
        let r = u16::from_str_radix(&color[0..2], 16).unwrap_or(0) << 8;
        let g = u16::from_str_radix(&color[2..4], 16).unwrap_or(0) << 8;
        let b = u16::from_str_radix(&color[4..6], 16).unwrap_or(0) << 8;

        let reply = conn.alloc_color(colormap, r, g, b)?.reply()?;
        Ok(reply.pixel)
    }

    /// Get or load a glyph from cache.
    fn get_glyph(&mut self, ch: char) -> Result<&GlyphCache> {
        if self.glyph_cache.contains_key(&ch) {
            return Ok(self.glyph_cache.get(&ch).unwrap());
        }

        // Rasterize glyph using fontdue
        let (metrics, bitmap) = self.font.rasterize(ch, self.font_size as f32);

        let cache = GlyphCache {
            width: metrics.width as u32,
            height: metrics.height as u32,
            bearing_x: metrics.xmin as i32,
            bearing_y: metrics.ymin as i32,
            advance: metrics.advance_width as i32,
            bitmap,
        };

        self.glyph_cache.insert(ch, cache);
        Ok(self.glyph_cache.get(&ch).unwrap())
    }

    /// Render a text string to the image buffer at the given position.
    fn render_text_to_buffer(
        &mut self,
        text: &str,
        x: i32,
        baseline_y: i32,
        color: u32,
    ) -> Result<i32> {
        let mut cursor_x = x;

        for ch in text.chars() {
            // Clone glyph data to avoid borrow checker issues
            let glyph = self.get_glyph(ch)?.clone();

            // Calculate glyph position
            // fontdue's ymin is negative for glyphs that extend above baseline
            let glyph_x = cursor_x + glyph.bearing_x;
            let glyph_y = baseline_y - glyph.bearing_y;

            // Draw glyph bitmap to image buffer (with alpha blending)
            self.draw_glyph(&glyph, glyph_x, glyph_y, color)?;

            cursor_x += glyph.advance;
        }

        Ok(cursor_x - x)
    }

    /// Draw a glyph bitmap to the image buffer.
    fn draw_glyph(&mut self, glyph: &GlyphCache, x: i32, y: i32, color: u32) -> Result<()> {
        let width = self.width as i32;
        let height = self.height as i32;

        // Extract color components (RGB24)
        let r = ((color >> 16) & 0xFF) as u16;
        let g = ((color >> 8) & 0xFF) as u16;
        let b = (color & 0xFF) as u16;

        for gy in 0..glyph.height as i32 {
            for gx in 0..glyph.width as i32 {
                let px = x + gx;
                let py = y + gy;

                if px < 0 || px >= width || py < 0 || py >= height {
                    continue;
                }

                let bitmap_idx = (gy * glyph.width as i32 + gx) as usize;
                if bitmap_idx >= glyph.bitmap.len() {
                    continue;
                }

                let alpha = glyph.bitmap[bitmap_idx] as u16;
                if alpha == 0 {
                    continue;
                }

                let buf_idx = (py * width + px) as usize;
                if buf_idx >= self.image_buffer.len() {
                    continue;
                }

                // Alpha blend with background
                let bg = self.image_buffer[buf_idx];
                let bg_r = ((bg >> 16) & 0xFF) as u16;
                let bg_g = ((bg >> 8) & 0xFF) as u16;
                let bg_b = (bg & 0xFF) as u16;

                let inv_a = 255 - alpha;

                let out_r = (r * alpha + bg_r * inv_a) / 255;
                let out_g = (g * alpha + bg_g * inv_a) / 255;
                let out_b = (b * alpha + bg_b * inv_a) / 255;

                self.image_buffer[buf_idx] =
                    (out_r as u32) << 16 | (out_g as u32) << 8 | (out_b as u32);
            }
        }

        Ok(())
    }

    /// Handle configure notify (resize).
    pub fn handle_configure(
        &mut self,
        ev: &x11rb::protocol::xproto::ConfigureNotifyEvent,
    ) -> Result<()> {
        let new_width = ev.width as u32;
        let new_height = ev.height as u32;

        if new_width != self.width || new_height != self.height {
            self.width = new_width;
            self.height = new_height;

            // Recreate pixmap and buffer
            if let Some(old_pixmap) = self.pixmap.take() {
                let _ = self.conn.free_pixmap(old_pixmap);
            }

            let pixmap = self.conn.generate_id()?;
            let screen_info = self
                .conn
                .setup()
                .roots
                .get(self.screen_num)
                .ok_or_else(|| anyhow::anyhow!("Invalid screen number: {}", self.screen_num))?;
            let screen_depth = screen_info.root_depth;
            self.conn
                .create_pixmap(
                    screen_depth,
                    pixmap,
                    self.window,
                    new_width as u16,
                    new_height as u16,
                )?
                .check()?;

            self.pixmap = Some(pixmap);
            self.image_buffer = vec![self.bg_pixel; (new_width * new_height) as usize];
        }

        Ok(())
    }

    /// Render the bar with current module outputs.
    pub fn render(&mut self, modules: &HashMap<String, ModuleOutput>) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Ok(());
        }

        // Clear image buffer with background color
        self.image_buffer.fill(self.bg_pixel);

        // Render modules in order
        let mut x = self.config.padding.left as i32;
        // Calculate baseline: center vertically, adjust for font metrics
        let metrics = self.font.horizontal_line_metrics(self.font_size as f32);
        let baseline_y = if let Some(m) = metrics {
            (self.height as i32 + (m.ascent as i32 - m.descent as i32)) / 2
        } else {
            self.height as i32 / 2
        };

        // Collect module names to avoid borrow checker issues
        let module_names: Vec<String> = self
            .config
            .modules
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.name.clone())
            .collect();

        for module_name in module_names {
            if let Some(output) = modules.get(&module_name) {
                if output.text.is_empty() {
                    continue;
                }

                // Use module-specific colors if provided
                let text_color = output
                    .fg
                    .as_ref()
                    .and_then(|c| Self::parse_color_str(c).ok())
                    .unwrap_or(self.fg_pixel);

                // Render text to buffer
                let text_width =
                    self.render_text_to_buffer(&output.text, x, baseline_y, text_color)?;

                x +=
                    text_width + self.config.padding.left as i32 + self.config.padding.right as i32;
            }
        }

        // Upload buffer to pixmap and copy to window
        self.upload_and_present()?;

        Ok(())
    }

    /// Parse a hex color string to u32 pixel value (without X11 allocation).
    fn parse_color_str(color: &str) -> Result<u32> {
        let color = color.trim_start_matches('#');
        if color.len() != 6 {
            return Ok(0);
        }
        let r = u32::from_str_radix(&color[0..2], 16).unwrap_or(0);
        let g = u32::from_str_radix(&color[2..4], 16).unwrap_or(0);
        let b = u32::from_str_radix(&color[4..6], 16).unwrap_or(0);
        Ok((r << 16) | (g << 8) | b)
    }

    /// Upload the image buffer to the pixmap and copy to window.
    fn upload_and_present(&self) -> Result<()> {
        let Some(pixmap) = self.pixmap else {
            return Ok(());
        };

        let width = self.width as u16;
        let height = self.height as u16;
        let screen_info = self
            .conn
            .setup()
            .roots
            .get(self.screen_num)
            .ok_or_else(|| anyhow::anyhow!("Invalid screen number: {}", self.screen_num))?;
        let depth = screen_info.root_depth;

        // Convert buffer to bytes (32-bit, native byte order)
        // X11 expects the data in the format matching the depth
        let data: Vec<u8> = self
            .image_buffer
            .iter()
            .flat_map(|&pixel| pixel.to_ne_bytes())
            .collect();

        // Put image to pixmap
        let gc = self.gc;
        self.conn
            .put_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                gc,
                width,
                height,
                0,
                0,
                0,
                depth as u8,
                &data,
            )?
            .check()?;

        // Copy pixmap to window
        self.conn
            .copy_area(
                pixmap,
                self.window,
                gc,
                0,
                0,
                width as i16,
                height as i16,
                0,
                0,
            )?
            .check()?;

        self.conn.flush()?;
        Ok(())
    }
}

impl Drop for BarRenderer {
    fn drop(&mut self) {
        if let Some(pixmap) = self.pixmap.take() {
            let _ = self.conn.free_pixmap(pixmap);
        }
        let _ = self.conn.free_gc(self.gc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_color_str() {
        assert_eq!(BarRenderer::parse_color_str("#1e1e2e").unwrap(), 0x1e1e2e);
        assert_eq!(BarRenderer::parse_color_str("#cdd6f4").unwrap(), 0xcdd6f4);
        assert_eq!(BarRenderer::parse_color_str("#78a9ff").unwrap(), 0x78a9ff);
        assert_eq!(BarRenderer::parse_color_str("#ff0000").unwrap(), 0xff0000);
        assert_eq!(BarRenderer::parse_color_str("#00ff00").unwrap(), 0x00ff00);
        assert_eq!(BarRenderer::parse_color_str("#0000ff").unwrap(), 0x0000ff);
    }

    #[test]
    fn test_utf8_glyph_rendering() {
        // Test that fontdue can rasterize common UTF-8 characters
        // This verifies the font supports the glyphs we need for the bar
        // Duplicate the font finding logic since it's a private method
        let font_dirs = [
            "/usr/share/fonts",
            "/usr/local/share/fonts",
            "/run/current-system/sw/share/fonts", // NixOS
            "~/.fonts",
            "~/.local/share/fonts",
        ];
        let patterns = [
            "**/DejaVuSans.ttf".to_string(),
            "**/DejaVuSansMono.ttf".to_string(),
            "**/NotoSans-Regular.ttf".to_string(),
            "**/LiberationSans-Regular.ttf".to_string(),
            "**/monospace.ttf".to_string(),
            "**/*.ttf".to_string(),
        ];

        let mut font_path = None;
        for dir in &font_dirs {
            let dir_path = shellexpand::tilde(dir);
            for pattern in &patterns {
                let full_pattern = format!("{}/{}", dir_path, pattern);
                if let Ok(matches) = glob::glob(&full_pattern) {
                    for entry in matches.flatten() {
                        if entry.exists() {
                            font_path = Some(entry);
                            break;
                        }
                    }
                }
                if font_path.is_some() {
                    break;
                }
            }
            if font_path.is_some() {
                break;
            }
        }
        let font_path = font_path.expect("should find a font for testing");
        let font_data = std::fs::read(&font_path).expect("should read font file");
        let font = Font::from_bytes(font_data, FontSettings::default()).expect("should load font");

        // Test ASCII
        let (metrics, bitmap) = font.rasterize('A', 12.0);
        assert!(metrics.width > 0, "ASCII 'A' should have width");
        assert!(!bitmap.is_empty(), "ASCII 'A' should have bitmap");

        // Test Latin-1 (umlauts)
        let (metrics, bitmap) = font.rasterize('ü', 12.0);
        assert!(metrics.width > 0, "Latin-1 'ü' should have width");
        assert!(!bitmap.is_empty(), "Latin-1 'ü' should have bitmap");

        // Test common emoji (may not be in all fonts, but shouldn't panic)
        let (metrics, _bitmap) = font.rasterize('🔋', 12.0);
        // Emoji might have 0 width if not in font, but shouldn't crash
        let _ = metrics.width;

        // Test other common bar characters
        for ch in ['│', '▌', '▐', '█', '▀', '▄', '⚡', '🔋', '🪫'] {
            let (metrics, _bitmap) = font.rasterize(ch, 12.0);
            // Just verify it doesn't panic - some fonts may not have all glyphs
            let _ = metrics.width;
        }
    }
}
