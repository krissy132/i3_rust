//! Rendering for the status bar using fontdue for UTF-8 text rendering.

use anyhow::{Context, Result};
use fontdue::LineMetrics;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, trace, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, GC, Gcontext, ImageFormat, ImageOrder, Pixmap,
    VisualClass, Visualid, Visualtype,
};
use x11rb::rust_connection::RustConnection;

use crate::config::{BarConfig, BarPadding};
use crate::font::{self, FontChain};
use crate::modules::ModuleOutput;

/// Maximum number of pixels in the bar's backing buffer.
///
/// At four bytes per pixel this caps the image buffer at 64 MiB. The limit is
/// checked before both the server-side pixmap and the client-side buffer are
/// created, so an accidental resolution or height change cannot cause an
/// unbounded allocation.
const MAX_RENDER_PIXELS: usize = 16 * 1024 * 1024;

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
    /// Height-independent metrics for the font that produced this glyph.
    line_metrics: Option<LineMetrics>,
    /// Glyph bitmap data (alpha values, 8 bits per pixel), top-to-bottom, left-to-right.
    bitmap: Vec<u8>,
}

/// The channel masks of the X11 visual used by the bar window.
#[derive(Clone, Copy, Debug)]
struct VisualMasks {
    red: u32,
    green: u32,
    blue: u32,
}

impl VisualMasks {
    /// Read and validate the RGB masks advertised by an X11 visual.
    fn from_visual(visual: &Visualtype) -> Result<Self> {
        if visual.class != VisualClass::TRUE_COLOR {
            anyhow::bail!(
                "Unsupported X11 visual class {:?}; the bar requires a TrueColor visual",
                visual.class
            );
        }

        let masks = Self {
            red: visual.red_mask,
            green: visual.green_mask,
            blue: visual.blue_mask,
        };

        for (name, mask) in [
            ("red", masks.red),
            ("green", masks.green),
            ("blue", masks.blue),
        ] {
            if mask == 0 {
                anyhow::bail!("X11 visual has an empty {} mask", name);
            }
            if Self::mask_layout(mask).is_none() {
                anyhow::bail!("X11 visual has a non-contiguous {} mask: {:#x}", name, mask);
            }
        }

        if masks.red & masks.green != 0
            || masks.red & masks.blue != 0
            || masks.green & masks.blue != 0
        {
            anyhow::bail!("X11 visual has overlapping RGB masks");
        }

        Ok(masks)
    }

    /// Return the shift and width of a contiguous, non-zero mask.
    fn mask_layout(mask: u32) -> Option<(u32, u32)> {
        if mask == 0 {
            return None;
        }

        let shift = mask.trailing_zeros();
        let width = mask.count_ones();
        let width_mask = if width == 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };

        (mask == width_mask << shift).then_some((shift, width))
    }

    /// Encode an internal 0xRRGGBB value according to the visual's masks.
    fn encode_rgb(self, rgb: u32) -> u32 {
        let red = ((rgb >> 16) & 0xFF) as u8;
        let green = ((rgb >> 8) & 0xFF) as u8;
        let blue = (rgb & 0xFF) as u8;

        Self::encode_component(red, self.red)
            | Self::encode_component(green, self.green)
            | Self::encode_component(blue, self.blue)
    }

    /// Scale an 8-bit color component to the width of a visual mask.
    fn encode_component(component: u8, mask: u32) -> u32 {
        let (shift, width) = Self::mask_layout(mask).unwrap_or((0, 0));
        let maximum = if width == 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };
        let scaled = ((u64::from(component) * u64::from(maximum) + 127) / 255) as u32;
        scaled << shift
    }
}

/// Statistics collected while rasterizing the glyphs of one render pass.
#[derive(Debug, Default)]
struct RenderStats {
    /// Largest glyph coverage value seen in this render pass.
    max_alpha: u8,
    /// Number of rendered glyphs with a non-empty coverage bitmap.
    non_empty_glyphs: usize,
}

/// Renderer for the status bar using fontdue for UTF-8 text rendering.
pub struct BarRenderer {
    conn: Arc<RustConnection>,
    window: x11rb::protocol::xproto::Window,
    gc: Gcontext,
    config: BarConfig,
    width: u32,
    height: u32,
    /// Primary font and lazily loaded fallback chain.
    fonts: FontChain,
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
    /// Image buffer for rendering (packed 0xRRGGBB values).
    image_buffer: Vec<u32>,
    /// Depth of the bar window and backing pixmap.
    depth: u8,
    /// RGB masks of the visual used by the bar window.
    visual_masks: VisualMasks,
    /// Screen number for multi-monitor setups.
    screen_num: usize,
}

impl BarRenderer {
    /// Validate dimensions and return the exact backing-buffer length.
    fn checked_buffer_len(width: u32, height: u32) -> Result<usize> {
        let pixels = width
            .checked_mul(height)
            .context("bar dimensions overflow the pixel count")?;
        let pixels = usize::try_from(pixels).context("bar pixel count does not fit into usize")?;
        if pixels > MAX_RENDER_PIXELS {
            anyhow::bail!(
                "bar backing buffer would contain {pixels} pixels; the limit is {MAX_RENDER_PIXELS}"
            );
        }
        Ok(pixels)
    }

    /// Allocate a fallible backing buffer without aborting the process on an
    /// allocator failure.
    fn new_image_buffer(width: u32, height: u32, background: u32) -> Result<Vec<u32>> {
        let len = Self::checked_buffer_len(width, height)?;
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(len)
            .context("could not reserve the bar backing buffer")?;
        buffer.resize(len, background);
        Ok(buffer)
    }

    /// Create a new renderer.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn: Arc<RustConnection>,
        window: x11rb::protocol::xproto::Window,
        colormap: x11rb::protocol::xproto::Colormap,
        visual: x11rb::protocol::xproto::Visualid,
        depth: u8,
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

        // Resolve the requested family from OpenType metadata and prepare a
        // lazy fallback chain for characters the primary font does not cover.
        let font_selection = font::resolve(&config.font_family)?;
        let fonts = FontChain::new(font_selection)?;

        // Create pixmap for double-buffered rendering using the correct screen.
        let pixmap = conn.generate_id()?;
        let screen_info = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| anyhow::anyhow!("Invalid screen number: {}", screen_num))?;
        if screen_info.root_depth != depth {
            anyhow::bail!(
                "Bar depth {} does not match screen depth {}",
                depth,
                screen_info.root_depth
            );
        }
        if screen_info.root_visual != visual {
            anyhow::bail!(
                "Bar visual {:?} does not match root visual {:?}",
                visual,
                screen_info.root_visual
            );
        }
        let visual_info = screen_info
            .allowed_depths
            .iter()
            .filter(|allowed_depth| allowed_depth.depth == depth)
            .flat_map(|allowed_depth| &allowed_depth.visuals)
            .find(|candidate| candidate.visual_id == visual)
            .ok_or_else(|| anyhow::anyhow!("X11 visual {:?} not found in screen setup", visual))?;
        let visual_masks = VisualMasks::from_visual(visual_info)?;

        // Validate every dimension and allocate the client-side buffer before
        // asking the X server for a pixmap. Both allocations are bounded.
        let pixmap_width =
            u16::try_from(initial_width).context("bar width does not fit into X11")?;
        let pixmap_height =
            u16::try_from(initial_height).context("bar height does not fit into X11")?;
        let image_buffer = Self::new_image_buffer(initial_width, initial_height, bg_rgb)?;
        conn.create_pixmap(depth, pixmap, window, pixmap_width, pixmap_height)?
            .check()?;

        let font_size = config.font_size as f64;

        Ok(Self {
            conn,
            window,
            gc,
            config,
            width: initial_width,
            height: initial_height,
            fonts,
            font_size,
            glyph_cache: HashMap::new(),
            bg_pixel,
            fg_pixel,
            bg_rgb,
            fg_rgb,
            pixmap: Some(pixmap),
            image_buffer,
            depth,
            visual_masks,
            screen_num,
        })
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
    fn get_glyph(&mut self, ch: char) -> Result<Option<GlyphCache>> {
        if let Some(glyph) = self.glyph_cache.get(&ch) {
            return Ok(Some(glyph.clone()));
        }

        let Some(font_match) = self.fonts.font_for_char(ch) else {
            tracing::warn!(
                character = ?ch,
                "no installed font contains a glyph for this character"
            );
            return Ok(None);
        };

        // Rasterize the selected primary or fallback font.
        let (metrics, bitmap) = font_match.font.rasterize(ch, self.font_size as f32);
        let line_metrics = font_match
            .font
            .horizontal_line_metrics(self.font_size as f32);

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
            line_metrics,
            bitmap,
        };

        trace!(
            "Glyph '{}': xmin={}, ymin={}, width={}, height={}, advance={}, font={}",
            ch,
            metrics.xmin,
            metrics.ymin,
            metrics.width,
            metrics.height,
            metrics.advance_width,
            font_match.path.display()
        );

        self.glyph_cache.insert(ch, cache.clone());
        Ok(Some(cache))
    }

    /// Render a text string to the image buffer at the given position.
    fn render_text_to_buffer(
        &mut self,
        text: &str,
        x: i32,
        color: u32,
        stats: &mut RenderStats,
    ) -> Result<i32> {
        let mut cursor_x = x;

        for ch in text.chars() {
            // Clone glyph data to avoid borrow checker issues. A character with
            // no real glyph is skipped instead of rendering `.notdef`.
            let Some(glyph) = self.get_glyph(ch)? else {
                continue;
            };

            if !glyph.bitmap.is_empty() {
                stats.non_empty_glyphs += 1;
            }
            let glyph_max_alpha = glyph.bitmap.iter().copied().max().unwrap_or(0);
            stats.max_alpha = stats.max_alpha.max(glyph_max_alpha);

            // Calculate glyph position:
            // fontdue's bitmap is top-to-bottom. The top of the bitmap corresponds to ymax.
            // ymax = ymin + height.
            // We want the baseline to be at baseline_y, so the top of the glyph (ymax)
            // should be at baseline_y - ymax = baseline_y - (ymin + height).
            let glyph_x = cursor_x + glyph.bearing_x;
            // Baselines depend on the current bar height, not on the height at
            // which the glyph bitmap happened to enter the cache.
            let glyph_baseline = Self::calculate_baseline(
                self.height,
                &self.config.padding,
                glyph.line_metrics.as_ref(),
            );
            let glyph_y = glyph_baseline - (glyph.bearing_y + glyph.height as i32);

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

    /// Resize the backing pixmap and image buffer.
    ///
    /// The replacement resources are prepared before the old ones are freed,
    /// so a rejected size or failed allocation leaves the current renderer
    /// unchanged.
    pub fn resize(&mut self, new_width: u32, new_height: u32) -> Result<()> {
        if new_width == self.width && new_height == self.height {
            return Ok(());
        }

        let pixmap_width = u16::try_from(new_width).context("bar width does not fit into X11")?;
        let pixmap_height =
            u16::try_from(new_height).context("bar height does not fit into X11")?;
        let new_image_buffer = Self::new_image_buffer(new_width, new_height, self.bg_rgb)?;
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
                pixmap_width,
                pixmap_height,
            )?
            .check()?;

        if let Some(old_pixmap) = self.pixmap.take() {
            let _ = self.conn.free_pixmap(old_pixmap);
        }
        self.width = new_width;
        self.height = new_height;
        self.pixmap = Some(pixmap);
        self.image_buffer = new_image_buffer;
        Ok(())
    }

    /// Handle configure notify (resize).
    pub fn handle_configure(
        &mut self,
        ev: &x11rb::protocol::xproto::ConfigureNotifyEvent,
    ) -> Result<()> {
        self.resize(u32::from(ev.width), u32::from(ev.height))
    }

    /// Calculate the vertical baseline for the font's line box.
    ///
    /// Fontdue uses a positive ascent and a negative descent. With that sign
    /// convention, centering the line box in the available area yields
    /// `(available_height + ascent + descent) / 2.0` as the baseline offset.
    fn calculate_baseline(height: u32, padding: &BarPadding, metrics: Option<&LineMetrics>) -> i32 {
        let available_height = height as f32 - padding.top as f32 - padding.bottom as f32;

        match metrics {
            Some(metrics) => (padding.top as f32
                + (available_height + metrics.ascent + metrics.descent) / 2.0)
                .round() as i32,
            None => (padding.top as f32 + available_height / 2.0).round() as i32,
        }
    }

    /// Render the bar with current module outputs.
    pub fn render(&mut self, modules: &HashMap<String, ModuleOutput>) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Ok(());
        }

        // Clear image buffer with background color (RGB value)
        self.image_buffer.fill(self.bg_rgb);

        let metrics = self
            .fonts
            .primary_font()
            .horizontal_line_metrics(self.font_size as f32);
        let baseline_y =
            Self::calculate_baseline(self.height, &self.config.padding, metrics.as_ref());
        if let Some(metrics) = metrics {
            let available_height = self.height as f32
                - self.config.padding.top as f32
                - self.config.padding.bottom as f32;
            debug!(
                "Font metrics: ascent={}, descent={}, line_height={}, available_height={}, baseline_y={}",
                metrics.ascent,
                metrics.descent,
                metrics.ascent - metrics.descent,
                available_height,
                baseline_y
            );
        } else {
            warn!(
                "No font metrics available, using fallback baseline_y={}",
                baseline_y
            );
        }

        // Render modules in order
        let mut x = self.config.padding.left as i32;
        let mut stats = RenderStats::default();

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
                    self.render_text_to_buffer(&output.text, x, text_color, &mut stats)?;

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

        if tracing::enabled!(tracing::Level::DEBUG) {
            let changed_pixels = self
                .image_buffer
                .iter()
                .filter(|&&pixel| pixel != self.bg_rgb)
                .count();
            let min_pixel = self
                .image_buffer
                .iter()
                .copied()
                .min()
                .unwrap_or(self.bg_rgb);
            let max_pixel = self
                .image_buffer
                .iter()
                .copied()
                .max()
                .unwrap_or(self.bg_rgb);
            debug!(
                "Render summary: max_alpha={}, non_empty_glyphs={}, changed_pixels={}, min_pixel={:#010x}, max_pixel={:#010x}",
                stats.max_alpha, stats.non_empty_glyphs, changed_pixels, min_pixel, max_pixel
            );
        }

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

        let width = u16::try_from(self.width).context("bar width does not fit into X11")?;
        let height = u16::try_from(self.height).context("bar height does not fit into X11")?;
        let depth = self.depth;
        let server_byte_order = self.conn.setup().image_byte_order;

        // Find the pixmap format for this depth to get the correct bits_per_pixel.
        let format = self
            .conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|format| format.depth == depth)
            .ok_or_else(|| anyhow::anyhow!("No pixmap format for depth {}", depth))?;
        let bits_per_pixel = format.bits_per_pixel as u32;
        let scanline_pad_bits = format.scanline_pad as u32;

        debug!(
            "Pixmap format for depth {}: bits_per_pixel={}, scanline_pad_bits={}, server_byte_order={:?}, red_mask={:#x}, green_mask={:#x}, blue_mask={:#x}",
            depth,
            bits_per_pixel,
            scanline_pad_bits,
            server_byte_order,
            self.visual_masks.red,
            self.visual_masks.green,
            self.visual_masks.blue
        );

        // Convert the internal 0xRRGGBB buffer to the visual's actual pixel layout.
        let data = Self::convert_buffer_to_x11_format(
            &self.image_buffer,
            width as usize,
            height as usize,
            bits_per_pixel,
            scanline_pad_bits,
            server_byte_order,
            self.visual_masks,
        )?;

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
                depth,
                &data,
            )?
            .check()?;

        // Copy pixmap to window. X11's argument order is source X/Y,
        // destination X/Y, width, height.
        self.conn
            .copy_area(pixmap, self.window, gc, 0, 0, 0, 0, width, height)?
            .check()?;

        self.conn.flush()?;
        Ok(())
    }

    /// Convert the internal image buffer to X11 ZPixmap format.
    fn convert_buffer_to_x11_format(
        pixels: &[u32],
        width: usize,
        height: usize,
        bits_per_pixel: u32,
        scanline_pad_bits: u32,
        server_byte_order: ImageOrder,
        visual_masks: VisualMasks,
    ) -> Result<Vec<u8>> {
        if !matches!(bits_per_pixel, 8 | 16 | 24 | 32) {
            anyhow::bail!("Unsupported X11 bits_per_pixel: {}", bits_per_pixel);
        }
        if !matches!(scanline_pad_bits, 8 | 16 | 32) {
            anyhow::bail!(
                "Unsupported X11 scanline padding: {} bits",
                scanline_pad_bits
            );
        }

        let required_pixels = width
            .checked_mul(height)
            .ok_or_else(|| anyhow::anyhow!("Image dimensions overflow"))?;
        if pixels.len() < required_pixels {
            anyhow::bail!(
                "Image buffer has {} pixels, but {} are required",
                pixels.len(),
                required_pixels
            );
        }

        // X11 specifies scanline_pad in bits. Round the complete scanline up
        // to that boundary before converting it to a byte stride.
        let scanline_bits = width
            .checked_mul(bits_per_pixel as usize)
            .ok_or_else(|| anyhow::anyhow!("Scanline size overflow"))?;
        let padded_scanline_bits =
            scanline_bits.div_ceil(scanline_pad_bits as usize) * scanline_pad_bits as usize;
        let stride_bytes = padded_scanline_bits / 8;
        let data_length = stride_bytes
            .checked_mul(height)
            .ok_or_else(|| anyhow::anyhow!("Image data size overflow"))?;
        let mut data = Vec::new();
        data.try_reserve_exact(data_length)
            .context("could not reserve the X11 image buffer")?;
        data.resize(data_length, 0);
        let bytes_per_pixel = (bits_per_pixel / 8) as usize;

        for py in 0..height {
            let row_start = py * stride_bytes;
            for px in 0..width {
                let pixel_index = py * width + px;
                let rgb = pixels.get(pixel_index).copied().unwrap_or(0);
                let pixel = visual_masks.encode_rgb(rgb);
                let offset = row_start + px * bytes_per_pixel;

                match (bits_per_pixel, server_byte_order) {
                    (8, _) => data[offset] = pixel as u8,
                    (16, ImageOrder::LSB_FIRST) => {
                        data[offset] = pixel as u8;
                        data[offset + 1] = (pixel >> 8) as u8;
                    }
                    (16, ImageOrder::MSB_FIRST) => {
                        data[offset] = (pixel >> 8) as u8;
                        data[offset + 1] = pixel as u8;
                    }
                    (24, ImageOrder::LSB_FIRST) => {
                        data[offset] = pixel as u8;
                        data[offset + 1] = (pixel >> 8) as u8;
                        data[offset + 2] = (pixel >> 16) as u8;
                    }
                    (24, ImageOrder::MSB_FIRST) => {
                        data[offset] = (pixel >> 16) as u8;
                        data[offset + 1] = (pixel >> 8) as u8;
                        data[offset + 2] = pixel as u8;
                    }
                    (32, ImageOrder::LSB_FIRST) => {
                        data[offset..offset + 4].copy_from_slice(&pixel.to_le_bytes())
                    }
                    (32, ImageOrder::MSB_FIRST) => {
                        data[offset..offset + 4].copy_from_slice(&pixel.to_be_bytes())
                    }
                    _ => anyhow::bail!("Unsupported X11 image byte order: {:?}", server_byte_order),
                }
            }
            // Bytes between the end of the last pixel and the next scanline
            // remain zero, as required for scanline padding.
        }

        Ok(data)
    }
}

/// Upload an RGB24 pixel buffer to a window through a depth/visual-matched
/// pixmap. Shared by the bar renderer and the WM's exit dialog so both use the
/// same X11 pixel-layout conversion and text infrastructure.
#[allow(clippy::too_many_arguments)]
pub fn upload_rgb_image(
    conn: &RustConnection,
    window: x11rb::protocol::xproto::Window,
    gc: Gcontext,
    pixmap: Pixmap,
    depth: u8,
    visual: Visualid,
    width: u16,
    height: u16,
    pixels: &[u32],
) -> Result<()> {
    let setup = conn.setup();
    let screen = setup
        .roots
        .iter()
        .find(|screen| screen.root_depth == depth && screen.root_visual == visual)
        .ok_or_else(|| anyhow::anyhow!("no screen matches depth {depth} and visual {visual:?}"))?;
    let visual_info = screen
        .allowed_depths
        .iter()
        .filter(|allowed| allowed.depth == depth)
        .flat_map(|allowed| &allowed.visuals)
        .find(|candidate| candidate.visual_id == visual)
        .ok_or_else(|| anyhow::anyhow!("visual {visual:?} not found in screen setup"))?;
    let visual_masks = VisualMasks::from_visual(visual_info)?;
    let format = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == depth)
        .ok_or_else(|| anyhow::anyhow!("No pixmap format for depth {depth}"))?;
    let data = BarRenderer::convert_buffer_to_x11_format(
        pixels,
        usize::from(width),
        usize::from(height),
        u32::from(format.bits_per_pixel),
        u32::from(format.scanline_pad),
        setup.image_byte_order,
        visual_masks,
    )?;
    conn.put_image(
        ImageFormat::Z_PIXMAP,
        pixmap,
        gc,
        width,
        height,
        0,
        0,
        0,
        depth,
        &data,
    )?
    .check()?;
    conn.copy_area(pixmap, window, gc, 0, 0, 0, 0, width, height)?
        .check()?;
    conn.flush()?;
    Ok(())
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
    fn backing_buffer_size_is_bounded() {
        assert_eq!(
            BarRenderer::checked_buffer_len(1920, 28).unwrap(),
            1920 * 28
        );
        assert!(
            BarRenderer::checked_buffer_len(MAX_RENDER_PIXELS as u32 + 1, 1).is_err(),
            "the pixel budget must be enforced"
        );
        assert!(
            BarRenderer::checked_buffer_len(u32::MAX, 2).is_err(),
            "dimension overflow must be rejected"
        );
    }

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
    fn test_x11_conversion_uses_visual_masks() {
        // This visual stores red in the low byte and blue in the high byte.
        let masks = VisualMasks {
            red: 0x0000FF,
            green: 0x00FF00,
            blue: 0xFF0000,
        };
        let data = BarRenderer::convert_buffer_to_x11_format(
            &[0x112233],
            1,
            1,
            24,
            32,
            ImageOrder::LSB_FIRST,
            masks,
        )
        .unwrap();

        assert_eq!(&data[..3], &[0x11, 0x22, 0x33]);
        assert_eq!(data[3], 0, "scanline padding must be zero");
    }

    #[test]
    fn test_x11_conversion_respects_server_byte_order() {
        let masks = VisualMasks {
            red: 0xFF0000,
            green: 0x00FF00,
            blue: 0x0000FF,
        };
        let lsb = BarRenderer::convert_buffer_to_x11_format(
            &[0x112233],
            1,
            1,
            32,
            32,
            ImageOrder::LSB_FIRST,
            masks,
        )
        .unwrap();
        let msb = BarRenderer::convert_buffer_to_x11_format(
            &[0x112233],
            1,
            1,
            32,
            32,
            ImageOrder::MSB_FIRST,
            masks,
        )
        .unwrap();

        assert_eq!(&lsb[..4], &[0x33, 0x22, 0x11, 0x00]);
        assert_eq!(&msb[..4], &[0x00, 0x11, 0x22, 0x33]);
    }

    #[test]
    fn test_x11_conversion_treats_scanline_pad_as_bits() {
        let masks = VisualMasks {
            red: 0xFF0000,
            green: 0x00FF00,
            blue: 0x0000FF,
        };
        let pixels = vec![0x112233; 6];
        let data = BarRenderer::convert_buffer_to_x11_format(
            &pixels,
            3,
            2,
            24,
            32,
            ImageOrder::LSB_FIRST,
            masks,
        )
        .unwrap();

        // Three 24-bit pixels occupy 72 bits and are padded to 96 bits (12 bytes).
        assert_eq!(data.len(), 24);
        assert_eq!(&data[0..3], &[0x33, 0x22, 0x11]);
        assert_eq!(&data[9..12], &[0, 0, 0]);
        assert_eq!(&data[12..15], &[0x33, 0x22, 0x11]);
        assert_eq!(&data[21..24], &[0, 0, 0]);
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

    /// Test that the baseline calculation centers the actual font line box.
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

        let metrics = font
            .horizontal_line_metrics(12.0)
            .expect("should have metrics");
        assert!(metrics.ascent > 0.0, "fontdue ascent must be positive");
        assert!(metrics.descent < 0.0, "fontdue descent must be negative");

        let bar_height = 28;
        let padding = BarPadding {
            left: 8,
            right: 8,
            top: 2,
            bottom: 2,
        };
        let baseline_y = BarRenderer::calculate_baseline(bar_height, &padding, Some(&metrics));

        // Derive the line box from the returned baseline and fontdue's actual
        // metrics. This checks the resulting position instead of repeating the
        // baseline formula in the test.
        let line_box_top = baseline_y as f32 - metrics.ascent;
        let line_box_bottom = baseline_y as f32 - metrics.descent;
        let line_box_center = (line_box_top + line_box_bottom) / 2.0;
        let available_center = (padding.top as f32 + (bar_height - padding.bottom) as f32) / 2.0;

        assert!(
            (line_box_center - available_center).abs() <= 1.0,
            "font line box center {line_box_center} is not centered in {available_center} (baseline={baseline_y}, ascent={}, descent={})",
            metrics.ascent,
            metrics.descent
        );
    }
}
