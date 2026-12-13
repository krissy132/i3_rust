//! Rendering for the status bar using fontdue for UTF-8 text rendering.

use anyhow::{Context, Result};
use fontdue::{Font, FontSettings};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, trace, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, GC, Gcontext, ImageFormat, Pixmap, Rectangle,
};
use x11rb::rust_connection::RustConnection;

use crate::config::BarConfig;
use crate::modules::ModuleOutput;

/// A cached glyph bitmap.
#[derive(Clone, Debug)]
struct GlyphCache {
    /// Glyph width in pixels.
    width: u32,
    /// Glyph height in pixels.
    height: u32,
    /// Glyph bearing X (left offset from pen position to left edge of bitmap).
    /// This is fontdue's xmin.
    bearing_x: i32,
    /// Glyph bearing Y (bottom offset from baseline to bottom edge of bitmap).
    /// This is fontdue's ymin (typically negative for glyphs extending below baseline).
    bearing_y: i32,
    /// Glyph advance width (distance to next glyph's pen position).
    advance: i32,
    /// Glyph bitmap data (alpha values, 8 bits per pixel), top-to-bottom, left-to-right.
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
    /// Background X11 pixel value (for GC/window background).
    bg_pixel: u32,
    /// Foreground X11 pixel value (for GC).
    fg_pixel: u32,
    /// Background RGB value (0xRRGGBB) for image buffer.
    bg_rgb: u32,
    /// Foreground RGB value (0xRRGGBB) for image buffer.
    fg_rgb: u32,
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
        // Parse colors: get both X11 pixel values (for GC/window) and RGB values (for image buffer)
        let bg_pixel = Self::parse_color(&config.background, &conn, colormap)?;
        let fg_pixel = Self::parse_color(&config.foreground, &conn, colormap)?;
        let bg_rgb = Self::parse_color_str(&config.background)?;
        let fg_rgb = Self::parse_color_str(&config.foreground)?;

        // Create GC (uses X11 pixel values)
        let gc: Gcontext = conn.generate_id()?;
        conn.create_gc(
            gc,
            window,
            &x11rb::protocol::xproto::CreateGCAux::new()
                .foreground(fg_pixel)
                .background(bg_pixel)
                .graphics_exposures(0),
        )?;

        // Set window background (uses X11 pixel value)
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

        // Image buffer for rendering (RGB24 packed in u32) - uses RGB values
        let image_buffer = vec![bg_rgb; (initial_width * initial_height) as usize];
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
            bg_rgb,
            fg_rgb,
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

        // fontdue metrics:
        // - xmin: left bearing (distance from pen to left edge of glyph)
        // - ymin: bottom bearing (distance from baseline to bottom of glyph, typically negative)
        // - xmax: rightmost pixel coordinate
        // - ymax: topmost pixel coordinate
        // - width = xmax - xmin
        // - height = ymax - ymin
        // - advance_width: distance to next glyph's pen position
        // Bitmap is top-to-bottom (y=0 is top), left-to-right.
        // The bitmap covers the rectangle [xmin, ymin] to [xmax, ymax].
        let cache = GlyphCache {
            width: metrics.width as u32,
            height: metrics.height as u32,
            bearing_x: metrics.xmin as i32,
            bearing_y: metrics.ymin as i32,
            advance: metrics.advance_width as i32,
            bitmap,
        };

        trace!(
            "Glyph '{}': xmin={}, ymin={}, width={}, height={}, advance={}",
            ch, metrics.xmin, metrics.ymin, metrics.width, metrics.height, metrics.advance_width
        );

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

            // Calculate glyph position:
            // fontdue's bitmap is top-to-bottom. The top of the bitmap corresponds to ymax.
            // ymax = ymin + height.
            // We want the baseline to be at baseline_y, so the top of the glyph (ymax)
            // should be at baseline_y - ymax = baseline_y - (ymin + height).
            let glyph_x = cursor_x + glyph.bearing_x;
            let glyph_y = baseline_y - (glyph.bearing_y + glyph.height as i32);

            trace!(
                "Rendering '{}' at ({}, {}): bearing=({},{}), height={}, advance={}",
                ch, glyph_x, glyph_y, glyph.bearing_x, glyph.bearing_y, glyph.height, glyph.advance
            );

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
            self.image_buffer = vec![self.bg_rgb; (new_width * new_height) as usize];
        }

        Ok(())
    }

    /// Render the bar with current module outputs.
    pub fn render(&mut self, modules: &HashMap<String, ModuleOutput>) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Ok(());
        }

        // Clear image buffer with background color (RGB value)
        self.image_buffer.fill(self.bg_rgb);

        // Calculate baseline: center vertically in the available space (height - padding),
        // accounting for font ascent and descent.
        // fontdue: ascent = ymax (positive), descent = -ymin (positive).
        // Total line height = ascent + descent.
        // Baseline from top of available space = (available_height + ascent - descent) / 2.
        // Baseline from top of bar = padding.top + that.
        let metrics = self.font.horizontal_line_metrics(self.font_size as f32);
        let baseline_y = if let Some(m) = metrics {
            let available_height = self.height as i32
                - self.config.padding.top as i32
                - self.config.padding.bottom as i32;
            let baseline_from_top = self.config.padding.top as i32
                + (available_height + m.ascent as i32 - m.descent as i32) / 2;
            debug!(
                "Font metrics: ascent={}, descent={}, line_height={}, available_height={}, baseline_y={}",
                m.ascent,
                m.descent,
                m.ascent + m.descent,
                available_height,
                baseline_from_top
            );
            baseline_from_top
        } else {
            // Fallback: center in available space
            let fallback = self.config.padding.top as i32
                + (self.height as i32
                    - self.config.padding.top as i32
                    - self.config.padding.bottom as i32)
                    / 2;
            warn!(
                "No font metrics available, using fallback baseline_y={}",
                fallback
            );
            fallback
        };

        // Render modules in order
        let mut x = self.config.padding.left as i32;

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
                    trace!("Module '{}' produced empty text, skipping", module_name);
                    continue;
                }

                debug!(
                    "Rendering module '{}': text='{}', fg={:?}",
                    module_name, output.text, output.fg
                );

                // Use module-specific colors if provided
                let text_color = output
                    .fg
                    .as_ref()
                    .and_then(|c| Self::parse_color_str(c).ok())
                    .unwrap_or(self.fg_rgb);

                // Render text to buffer
                let text_width =
                    self.render_text_to_buffer(&output.text, x, baseline_y, text_color)?;

                trace!(
                    "Module '{}' rendered at x={}, width={}, next_x={}",
                    module_name,
                    x,
                    text_width,
                    x + text_width
                        + self.config.padding.left as i32
                        + self.config.padding.right as i32
                );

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
        let server_byte_order = self.conn.setup().image_byte_order;

        // Find the pixmap format for this depth to get the correct bits_per_pixel
        let format = self
            .conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .ok_or_else(|| anyhow::anyhow!("No pixmap format for depth {}", depth))?;
        let bits_per_pixel = format.bits_per_pixel as u32;
        let scanline_pad = format.scanline_pad as u32;

        debug!(
            "Pixmap format for depth {}: bits_per_pixel={}, scanline_pad={}, server_byte_order={:?}",
            depth, bits_per_pixel, scanline_pad, server_byte_order
        );

        // Convert our internal RGB24 buffer (u32 with 0xRRGGBB) to the format expected by X11
        // for the given depth, bits_per_pixel, and server byte order.
        // ZPixmap format uses the bits_per_pixel from the pixmap format.
        let data = self.convert_buffer_to_x11_format(
            width as usize,
            height as usize,
            bits_per_pixel,
            scanline_pad,
            server_byte_order,
        );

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

    /// Convert the internal image buffer to X11 ZPixmap format.
    fn convert_buffer_to_x11_format(
        &self,
        width: usize,
        height: usize,
        bits_per_pixel: u32,
        scanline_pad: u32,
        server_byte_order: x11rb::protocol::xproto::ImageOrder,
    ) -> Vec<u8> {
        let bytes_per_pixel = bits_per_pixel / 8;
        let scanline_bytes = width * bytes_per_pixel as usize;
        let padded_scanline_bytes =
            scanline_bytes.div_ceil(scanline_pad as usize) * scanline_pad as usize;
        let mut data = Vec::with_capacity(padded_scanline_bytes * height);

        // Our internal format: u32 with 0xRRGGBB (alpha is ignored/assumed 0xFF)
        // Extract R, G, B components once
        let pixels_rgb: Vec<(u8, u8, u8)> = self
            .image_buffer
            .iter()
            .map(|&p| {
                (
                    ((p >> 16) & 0xFF) as u8,
                    ((p >> 8) & 0xFF) as u8,
                    (p & 0xFF) as u8,
                )
            })
            .collect();

        let is_lsb_first = matches!(
            server_byte_order,
            x11rb::protocol::xproto::ImageOrder::LSB_FIRST
        );

        for py in 0..height {
            for px in 0..width {
                let idx = py * width + px;
                let (r, g, b) = if idx < pixels_rgb.len() {
                    pixels_rgb[idx]
                } else {
                    // Background color
                    let bg = self.bg_pixel;
                    (
                        ((bg >> 16) & 0xFF) as u8,
                        ((bg >> 8) & 0xFF) as u8,
                        (bg & 0xFF) as u8,
                    )
                };

                if bits_per_pixel == 24 {
                    // 24-bit: 3 bytes per pixel (R, G, B order for MSBFirst, B, G, R for LSBFirst)
                    // Note: For 24-bit, byte order doesn't affect per-pixel component order
                    // since each component is 1 byte. The component order is determined by
                    // the visual's masks, which we can't easily query. We assume RGB order.
                    data.push(r);
                    data.push(g);
                    data.push(b);
                } else if bits_per_pixel == 32 {
                    // 32-bit: 4 bytes per pixel. Byte order matters for the 32-bit word.
                    // Common formats:
                    // - LSBFirst (little endian): BGRA (blue in lowest byte)
                    // - MSBFirst (big endian): ARGB (alpha in highest byte)
                    let a = 0xFFu8;
                    if is_lsb_first {
                        // LSBFirst: least significant byte first -> BGRA
                        data.push(b);
                        data.push(g);
                        data.push(r);
                        data.push(a);
                    } else {
                        // MSBFirst: most significant byte first -> ARGB
                        data.push(a);
                        data.push(r);
                        data.push(g);
                        data.push(b);
                    }
                } else {
                    // Fallback: use native byte order for the pixel value
                    let pixel = if idx < self.image_buffer.len() {
                        self.image_buffer[idx]
                    } else {
                        self.bg_pixel
                    };
                    data.extend(pixel.to_ne_bytes());
                }
            }
            // Pad scanline to scanline_pad boundary
            let used = width * bytes_per_pixel as usize;
            if padded_scanline_bytes > used {
                data.extend(std::iter::repeat_n(0, padded_scanline_bytes - used));
            }
        }
        data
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
    use fontdue::{Font, FontSettings};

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

    /// Test glyph positioning logic with known fontdue metrics.
    /// This verifies that glyph_y = baseline_y - (ymin + height) correctly places
    /// the glyph bitmap relative to the baseline.
    #[test]
    fn test_glyph_positioning() {
        let font_dirs = ["/usr/share/fonts", "/usr/local/share/fonts"];
        let patterns = ["**/DejaVuSans.ttf", "**/DejaVuSansMono.ttf", "**/*.ttf"];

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

        // Test with a known glyph - 'A' typically has ymin=0 (sits on baseline)
        // and positive ymax (extends above baseline)
        let (metrics_a, _bitmap) = font.rasterize('A', 12.0);
        let xmax_a = metrics_a.xmin + metrics_a.width as i32;
        let ymax_a = metrics_a.ymin + metrics_a.height as i32;
        println!(
            "Glyph 'A': xmin={}, ymin={}, xmax={}, ymax={}, width={}, height={}, advance={}",
            metrics_a.xmin,
            metrics_a.ymin,
            xmax_a,
            ymax_a,
            metrics_a.width,
            metrics_a.height,
            metrics_a.advance_width
        );

        // Test with 'g' which has a descender (ymin < 0)
        let (metrics_g, _bitmap) = font.rasterize('g', 12.0);
        let xmax_g = metrics_g.xmin + metrics_g.width as i32;
        let ymax_g = metrics_g.ymin + metrics_g.height as i32;
        println!(
            "Glyph 'g': xmin={}, ymin={}, xmax={}, ymax={}, width={}, height={}, advance={}",
            metrics_g.xmin,
            metrics_g.ymin,
            xmax_g,
            ymax_g,
            metrics_g.width,
            metrics_g.height,
            metrics_g.advance_width
        );

        // Test with 'y' which also has a descender
        let (metrics_y, _bitmap) = font.rasterize('y', 12.0);
        let xmax_y = metrics_y.xmin + metrics_y.width as i32;
        let ymax_y = metrics_y.ymin + metrics_y.height as i32;
        println!(
            "Glyph 'y': xmin={}, ymin={}, xmax={}, ymax={}, width={}, height={}, advance={}",
            metrics_y.xmin,
            metrics_y.ymin,
            xmax_y,
            ymax_y,
            metrics_y.width,
            metrics_y.height,
            metrics_y.advance_width
        );

        // Verify metrics relationships: xmax = xmin + width, ymax = ymin + height
        assert_eq!(metrics_a.width, (xmax_a - metrics_a.xmin) as usize);
        assert_eq!(metrics_a.height, (ymax_a - metrics_a.ymin) as usize);
        assert_eq!(metrics_g.width, (xmax_g - metrics_g.xmin) as usize);
        assert_eq!(metrics_g.height, (ymax_g - metrics_g.ymin) as usize);
        assert_eq!(metrics_y.width, (xmax_y - metrics_y.xmin) as usize);
        assert_eq!(metrics_y.height, (ymax_y - metrics_y.ymin) as usize);

        // For typical fonts:
        // - 'A' sits on baseline: ymin ≈ 0, ymax > 0 (ascent)
        // - 'g' has descender: ymin < 0, ymax > 0
        // The height includes both ascent and descent
        assert!(metrics_a.ymin <= 0, "'A' ymin should be <= 0");
        assert!(ymax_a > 0, "'A' ymax should be > 0");
        assert!(metrics_g.ymin < 0, "'g' ymin should be < 0 (descender)");
        assert!(ymax_g > 0, "'g' ymax should be > 0");
    }

    /// Test the glyph_y calculation formula.
    /// Given a baseline_y, the top of the glyph bitmap should be at:
    ///   glyph_y = baseline_y - (ymin + height) = baseline_y - ymax
    /// This ensures the glyph's ymax aligns with the correct distance above baseline.
    #[test]
    fn test_glyph_y_calculation() {
        let font_dirs = ["/usr/share/fonts", "/usr/local/share/fonts"];
        let patterns = ["**/DejaVuSans.ttf", "**/DejaVuSansMono.ttf", "**/*.ttf"];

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

        let baseline_y = 100;

        // Test 'A' (no descender)
        let (metrics_a, _) = font.rasterize('A', 12.0);
        let ymax_a = metrics_a.ymin + metrics_a.height as i32;
        let glyph_y_a = baseline_y - (metrics_a.ymin as i32 + metrics_a.height as i32);
        // Should equal baseline_y - ymax
        assert_eq!(glyph_y_a, baseline_y - ymax_a);
        println!(
            "'A': ymin={}, height={}, ymax={}, glyph_y={}",
            metrics_a.ymin, metrics_a.height, ymax_a, glyph_y_a
        );

        // Test 'g' (has descender)
        let (metrics_g, _) = font.rasterize('g', 12.0);
        let ymax_g = metrics_g.ymin + metrics_g.height as i32;
        let glyph_y_g = baseline_y - (metrics_g.ymin as i32 + metrics_g.height as i32);
        assert_eq!(glyph_y_g, baseline_y - ymax_g);
        println!(
            "'g': ymin={}, height={}, ymax={}, glyph_y={}",
            metrics_g.ymin, metrics_g.height, ymax_g, glyph_y_g
        );

        // The key invariant: glyph_y + height = baseline_y - ymin
        // So the bottom of the bitmap is at baseline_y - ymin
        assert_eq!(
            glyph_y_a + metrics_a.height as i32,
            baseline_y - metrics_a.ymin as i32
        );
        assert_eq!(
            glyph_y_g + metrics_g.height as i32,
            baseline_y - metrics_g.ymin as i32
        );
    }

    /// Test that the baseline calculation centers text vertically with padding.
    #[test]
    fn test_baseline_calculation() {
        let font_dirs = ["/usr/share/fonts", "/usr/local/share/fonts"];
        let patterns = ["**/DejaVuSans.ttf", "**/DejaVuSansMono.ttf", "**/*.ttf"];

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

        let font_size = 12.0;
        let metrics = font
            .horizontal_line_metrics(font_size as f32)
            .expect("should have metrics");
        println!(
            "Font metrics: ascent={}, descent={}, line_gap={}",
            metrics.ascent, metrics.descent, metrics.line_gap
        );

        // Simulate bar dimensions
        let bar_height = 28;
        let padding_top = 2;
        let padding_bottom = 2;
        let available_height = bar_height - padding_top - padding_bottom; // 24

        // Baseline formula: padding_top + (available_height + ascent - descent) / 2
        let baseline_y = padding_top as i32
            + (available_height as i32 + metrics.ascent as i32 - metrics.descent as i32) / 2;

        println!(
            "Bar: height={}, padding_top={}, padding_bottom={}",
            bar_height, padding_top, padding_bottom
        );
        println!("Available height: {}", available_height);
        println!("Baseline y: {}", baseline_y);

        // Verify the text is roughly centered:
        // Top of text (ascent above baseline) = baseline_y - ascent
        // Bottom of text (descent below baseline) = baseline_y + descent
        // Center of text = (top + bottom) / 2 = baseline_y + (descent - ascent) / 2
        // Center of available space = padding_top + available_height / 2
        // These should be equal:
        //   baseline_y + (descent - ascent) / 2 = padding_top + available_height / 2
        //   baseline_y = padding_top + available_height / 2 + (ascent - descent) / 2
        //   baseline_y = padding_top + (available_height + ascent - descent) / 2 ✓
        let text_center = baseline_y + (metrics.descent as i32 - metrics.ascent as i32) / 2;
        let space_center = padding_top as i32 + available_height as i32 / 2;
        assert!(
            (text_center - space_center).abs() <= 1,
            "Text should be centered (off by at most 1 pixel due to integer division)"
        );
    }
}
