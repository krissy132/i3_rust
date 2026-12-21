//! UI styling for the i3neu GUI — Breeze/Kirigami design language.
//!
//! The frontend follows the design documented in `GUI_REVERSE_ENGINEERING.md`
//! (reverse engineering of the Plasma System Settings window): Kirigami design
//! tokens (§3), Breeze colors (§4), the sidebar/header geometry of
//! `Main.qml`/`CategoriesPage.qml` (§5) and the `CustomTitle`/button-bar
//! geometry of `ModuleView` (§6).
//!
//! All colors, spacing and text styles live here. Changing the look of the
//! whole application happens in this one file — the page modules only use
//! [`egui::Style`] and [`egui::Visuals`] produced by [`GuiStyle`].

use eframe::egui;
use egui::epaint::{CornerRadius, Stroke};

// ---------------------------------------------------------------------------
// Design tokens (Kirigami standard values — GUI_REVERSE_ENGINEERING.md §3)
// ---------------------------------------------------------------------------

/// Kirigami grid unit (18 px at the 10 pt system font).
pub const GRID_UNIT: f32 = 18.0;
/// `Kirigami.Units.smallSpacing` — spacing inside rows and headers.
pub const SMALL_SPACING: f32 = 4.0;
/// `Kirigami.Units.mediumSpacing`.
pub const MEDIUM_SPACING: f32 = 6.0;
/// `Kirigami.Units.largeSpacing` — separator margins, badge size, indent step.
pub const LARGE_SPACING: f32 = 8.0;
/// `Kirigami.Units.cornerRadius` — the radius of buttons and fields.
pub const CORNER_RADIUS: f32 = 5.0;
/// Fixed sidebar width: 15 × gridUnit (270 px, §5.2).
pub const SIDEBAR_WIDTH: f32 = 15.0 * GRID_UNIT;
/// Height of the sidebar and content headers. The original derives it from a
/// hidden tool button (`ToolButton.implicitHeight + 2 × smallSpacing`,
/// rasterized to whole pixels); at 10 pt that is ≈ 40–44 px. Both headers use
/// this one value so they are exactly equal and aligned (§3).
pub const HEADER_HEIGHT: f32 = 44.0;
/// Left margin of the content header title: 1 gridUnit, aligned with the QML
/// title (§6.1).
pub const TITLE_LEFT_MARGIN: f32 = GRID_UNIT;
/// Icon size tokens (`Kirigami.Units.iconSizes`).
pub const ICON_SMALL: f32 = 16.0;
pub const ICON_SMALL_MEDIUM: f32 = 22.0;
pub const ICON_MEDIUM: f32 = 32.0;
pub const ICON_ENORMOUS: f32 = 128.0;
/// Warning badge: 8 × 8 px (`largeSpacing`, §5.5).
pub const BADGE_SIZE: f32 = LARGE_SPACING;
/// Height of a category row in the sidebar (`CategoryItem` delegate).
pub const ROW_HEIGHT: f32 = 36.0;
/// Height of the bottom button bar (the `QDialogButtonBox` area, §6.3).
pub const BOTTOM_BAR_HEIGHT: f32 = 48.0;
/// Fade duration of the "no search results" placeholder (`longDuration`,
/// §5.3).
pub const FADE_SECONDS: f32 = 0.2;
/// `balance` of the HSV interpolation that paints the 1 px separator lines:
/// `separator = lerp(windowColor, textColor, 0.2)` (§4).
pub const SEPARATOR_BALANCE: f32 = 0.2;
/// Tooltip delay: `Kirigami.Units.toolTipDelay` (700 ms), §1.6/§2.10.
pub const TOOLTIP_DELAY_MS: f32 = 700.0;

// ---------------------------------------------------------------------------
// Breeze palette
// ---------------------------------------------------------------------------

/// A self-contained Breeze color palette for the i3neu GUI.
///
/// The anchor values are the ones documented in `GUI_REVERSE_ENGINEERING.md`
/// §4 (Breeze light is fully documented there; the dark values follow the
/// common Breeze-Dark sources). Everything derived from them — the muted text
/// color, the hover tint and the 1 px separator color — is computed so both
/// themes stay consistent.
#[derive(Debug, Clone, PartialEq)]
pub struct GuiStyle {
    /// `true` for the dark palette (drives `Visuals::dark_mode`).
    dark_mode: bool,
    /// Window/header background (Breeze `Window`): sidebar, headers, button bar.
    pub background: egui::Color32,
    /// View background (Breeze `View`): content area, input fields, buttons.
    pub surface: egui::Color32,
    /// Primary text color (Breeze `WindowText`).
    pub text: egui::Color32,
    /// Secondary/muted text color (section headers, hints, status info).
    pub text_muted: egui::Color32,
    /// Plasma blue: selection background, links, active/pressed widgets.
    pub accent: egui::Color32,
    /// Text on top of the selection background.
    pub selection_text: egui::Color32,
    /// Row hover tint (25 % selection over the view color).
    pub hover: egui::Color32,
    /// 1 px separator lines: `lerp_hsv(background, text, 0.2)` (§4).
    pub separator: egui::Color32,
    /// Color for success/positive states.
    pub success: egui::Color32,
    /// Color for error/negative states.
    pub error: egui::Color32,
    /// Warning color (changed-settings badge, warnings).
    pub warning: egui::Color32,
}

impl GuiStyle {
    /// Breeze Dark palette (§4 anchor values marked with * in the document).
    fn dark() -> Self {
        Self::with_anchors(
            true,
            egui::Color32::from_rgb(0x31, 0x36, 0x3b),
            egui::Color32::from_rgb(0x23, 0x26, 0x29),
            egui::Color32::from_rgb(0xfc, 0xfc, 0xfc),
        )
    }

    /// Breeze Light palette (§4 anchor values).
    fn light() -> Self {
        Self::with_anchors(
            false,
            egui::Color32::from_rgb(0xef, 0xf0, 0xf1),
            egui::Color32::from_rgb(0xfc, 0xfc, 0xfc),
            egui::Color32::from_rgb(0x23, 0x26, 0x29),
        )
    }

    /// Builds a palette from the four documented anchor colors; everything
    /// else (muted text, hover tint, separator, status colors) is derived
    /// from them.
    fn with_anchors(
        dark_mode: bool,
        background: egui::Color32,
        surface: egui::Color32,
        text: egui::Color32,
    ) -> Self {
        Self {
            dark_mode,
            background,
            surface,
            text,
            // Muted text: 35 % of the way from text toward the window color.
            text_muted: mix_rgb(text, background, 0.35),
            // Plasma blue — identical in both Breeze themes (§4).
            accent: egui::Color32::from_rgb(0x3d, 0xae, 0xe9),
            selection_text: egui::Color32::from_rgb(0xfc, 0xfc, 0xfc),
            // Hover: 25 % selection over the view color (DecorationHover analog).
            hover: mix_rgb(surface, egui::Color32::from_rgb(0x3d, 0xae, 0xe9), 0.25),
            // 1 px separator: HSV interpolation, balance 0.2 (§4).
            separator: mix_hsv(background, text, SEPARATOR_BALANCE),
            success: egui::Color32::from_rgb(0x27, 0xae, 0x60),
            error: egui::Color32::from_rgb(0xda, 0x44, 0x53),
            // Breeze orange — readable as text and as an 8 px badge dot in
            // both themes.
            warning: egui::Color32::from_rgb(0xd3, 0x54, 0x00),
        }
    }

    /// The palette for an active egui theme.
    pub fn for_theme(theme: egui::Theme) -> Self {
        match theme {
            egui::Theme::Dark => Self::dark(),
            egui::Theme::Light => Self::light(),
        }
    }

    /// Installs the Breeze styles for **both** themes into the context, so the
    /// layout stays identical and only the colors change when the system
    /// theme changes. The app picks the matching palette for its own drawing
    /// via [`GuiStyle::for_theme`] and [`egui::Context::theme`].
    pub fn install(ctx: &egui::Context) {
        let dark = Self::dark();
        let mut dark_style = egui::Style::default();
        dark.apply_visuals(&mut dark_style);
        dark.apply_spacing(&mut dark_style);
        ctx.set_style_of(egui::Theme::Dark, dark_style);

        let light = Self::light();
        let mut light_style = egui::Style::default();
        light.apply_visuals(&mut light_style);
        light.apply_spacing(&mut light_style);
        ctx.set_style_of(egui::Theme::Light, light_style);
    }

    /// Apply this palette's colors to an egui [`Style`].
    fn apply_visuals(&self, style: &mut egui::Style) {
        let v = &mut style.visuals;
        v.dark_mode = self.dark_mode;
        // Menus and popups use the window color set (§4); panels and the
        // central area use the view color.
        v.window_fill = self.background;
        v.panel_fill = self.surface;
        v.window_stroke = Stroke::new(1.0, self.separator);
        v.window_corner_radius = CornerRadius::same(CORNER_RADIUS as u8);
        v.menu_corner_radius = CornerRadius::same(4);
        v.extreme_bg_color = self.surface;
        v.faint_bg_color = self.surface;
        v.text_edit_bg_color = Some(self.surface);
        v.hyperlink_color = self.accent;
        v.weak_text_color = Some(self.text_muted);
        v.warn_fg_color = self.warning;
        v.error_fg_color = self.error;
        v.selection.bg_fill = self.accent;
        v.selection.stroke = Stroke::new(1.0, self.selection_text);

        let radius = CornerRadius::same(CORNER_RADIUS as u8);
        let text_stroke = Stroke::new(1.0, self.text);
        let border_stroke = Stroke::new(1.0, self.separator);
        let accent_stroke = Stroke::new(1.0, self.accent);
        let selection_stroke = Stroke::new(1.0, self.selection_text);

        // Non-interactive: labels and `ui.separator()` lines.
        v.widgets.noninteractive.bg_fill = self.surface;
        v.widgets.noninteractive.weak_bg_fill = self.surface;
        v.widgets.noninteractive.fg_stroke = text_stroke;
        v.widgets.noninteractive.bg_stroke = border_stroke;
        v.widgets.noninteractive.corner_radius = radius;

        // Inactive buttons/fields: view color with a 1 px border (Breeze).
        v.widgets.inactive.bg_fill = self.surface;
        v.widgets.inactive.weak_bg_fill = self.surface;
        v.widgets.inactive.fg_stroke = text_stroke;
        v.widgets.inactive.bg_stroke = border_stroke;
        v.widgets.inactive.corner_radius = radius;

        // Hovered: light blue tint, blue border.
        v.widgets.hovered.bg_fill = self.surface;
        v.widgets.hovered.weak_bg_fill = self.hover;
        v.widgets.hovered.fg_stroke = text_stroke;
        v.widgets.hovered.bg_stroke = accent_stroke;
        v.widgets.hovered.corner_radius = radius;

        // Pressed/open: filled with the selection blue.
        v.widgets.active.bg_fill = self.accent;
        v.widgets.active.weak_bg_fill = self.accent;
        v.widgets.active.fg_stroke = selection_stroke;
        v.widgets.active.bg_stroke = accent_stroke;
        v.widgets.active.corner_radius = radius;

        v.widgets.open.bg_fill = self.accent;
        v.widgets.open.weak_bg_fill = self.accent;
        v.widgets.open.fg_stroke = selection_stroke;
        v.widgets.open.bg_stroke = accent_stroke;
        v.widgets.open.corner_radius = radius;
    }

    /// Apply Kirigami-derived spacing to an egui [`Style`].
    fn apply_spacing(&self, style: &mut egui::Style) {
        // Rows/headers use smallSpacing; form content uses medium/large.
        style.spacing.item_spacing = egui::vec2(LARGE_SPACING, MEDIUM_SPACING);
        // The layout is fully custom (panels paint their own frames).
        style.spacing.window_margin = egui::Margin::ZERO;
        style.spacing.menu_margin = egui::Margin::symmetric(8, 4);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.slider_width = 200.0;
        // One indent step per depth = the smallMedium icon size (§5.3/§5.4).
        style.spacing.indent = ICON_SMALL_MEDIUM;
        style.spacing.interact_size = egui::vec2(ICON_SMALL_MEDIUM, ICON_SMALL_MEDIUM);
        style.spacing.combo_width = 220.0;
        // Tooltips are delayed by 700 ms (`toolTipDelay`), §1.6/§2.10.
        style.interaction.tooltip_delay = TOOLTIP_DELAY_MS / 1000.0;
    }
}

impl Default for GuiStyle {
    fn default() -> Self {
        Self::dark()
    }
}

// ---------------------------------------------------------------------------
// Color math
// ---------------------------------------------------------------------------

/// Linear per-channel RGB interpolation: `a × (1 − t) + b × t`.
fn mix_rgb(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    egui::Color32::from_rgb(
        lerp_u8(a.r(), b.r(), t),
        lerp_u8(a.g(), b.g(), t),
        lerp_u8(a.b(), b.b(), t),
    )
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).round() as u8
}

/// HSV interpolation with the shortest hue path — the interpolation the
/// `CustomTitle` separator uses (`balance = 0.2`, §4/§6.1).
fn mix_hsv(a: egui::Color32, b: egui::Color32, balance: f32) -> egui::Color32 {
    let (ha, sa, va) = rgb_to_hsv(a);
    let (hb, sb, vb) = rgb_to_hsv(b);
    let mut dh = hb - ha;
    if dh > 0.5 {
        dh -= 1.0;
    } else if dh < -0.5 {
        dh += 1.0;
    }
    let h = (ha + balance * dh).rem_euclid(1.0);
    let s = sa + balance * (sb - sa);
    let v = va + balance * (vb - va);
    let [r, g, b] = hsv_to_rgb(h, s, v);
    egui::Color32::from_rgb(r, g, b)
}

fn rgb_to_hsv(c: egui::Color32) -> (f32, f32, f32) {
    let r = c.r() as f32 / 255.0;
    let g = c.g() as f32 / 255.0;
    let b = c.b() as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let h = if delta < f32::EPSILON {
        0.0
    } else if max == r {
        ((g - b) / delta).rem_euclid(6.0) / 6.0
    } else if max == g {
        ((b - r) / delta + 2.0) / 6.0
    } else {
        ((r - g) / delta + 4.0) / 6.0
    };
    let s = if max < f32::EPSILON { 0.0 } else { delta / max };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0);
    let i = (h * 6.0).floor();
    let f = h * 6.0 - i;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);
    let (r, g, b) = match i as i32 % 6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_palette_uses_the_documented_breeze_anchors() {
        let style = GuiStyle::light();
        assert_eq!(style.background, egui::Color32::from_rgb(0xef, 0xf0, 0xf1));
        assert_eq!(style.surface, egui::Color32::from_rgb(0xfc, 0xfc, 0xfc));
        assert_eq!(style.text, egui::Color32::from_rgb(0x23, 0x26, 0x29));
        assert_eq!(style.accent, egui::Color32::from_rgb(0x3d, 0xae, 0xe9));
        assert_eq!(
            style.selection_text,
            egui::Color32::from_rgb(0xfc, 0xfc, 0xfc)
        );
        assert!(!style.dark_mode);
    }

    #[test]
    fn dark_palette_uses_the_documented_breeze_anchors() {
        let style = GuiStyle::dark();
        assert_eq!(style.background, egui::Color32::from_rgb(0x31, 0x36, 0x3b));
        assert_eq!(style.surface, egui::Color32::from_rgb(0x23, 0x26, 0x29));
        assert_eq!(style.text, egui::Color32::from_rgb(0xfc, 0xfc, 0xfc));
        assert_eq!(style.accent, egui::Color32::from_rgb(0x3d, 0xae, 0xe9));
        assert!(style.dark_mode);
    }

    #[test]
    fn default_style_is_the_dark_breeze_palette() {
        let style = GuiStyle::default();
        assert_eq!(style, GuiStyle::dark());
        assert!(style.background.r() < 64);
        assert!(style.accent.b() > style.accent.r());
        assert!(style.accent.b() > style.accent.g());
    }

    #[test]
    fn for_theme_picks_the_matching_palette() {
        assert_eq!(GuiStyle::for_theme(egui::Theme::Dark), GuiStyle::dark());
        assert_eq!(GuiStyle::for_theme(egui::Theme::Light), GuiStyle::light());
    }

    #[test]
    fn tooltip_delay_is_700ms() {
        let style = GuiStyle::dark();
        let mut egui_style = egui::Style::default();
        style.apply_spacing(&mut egui_style);
        assert!(
            (egui_style.interaction.tooltip_delay - TOOLTIP_DELAY_MS / 1000.0).abs() < f32::EPSILON,
            "tooltip delay must be 700 ms"
        );
    }

    #[test]
    fn separator_is_a_greyish_blend_between_window_and_text() {
        for style in [GuiStyle::dark(), GuiStyle::light()] {
            let sep = style.separator;
            // The separator is near-neutral. The HSV interpolation shifts the
            // hue slightly toward blue (210° → 240° in Breeze), so allow a
            // small channel spread instead of demanding exact grey.
            let spread = sep.r().max(sep.g()).max(sep.b()) - sep.r().min(sep.g()).min(sep.b());
            assert!(spread <= 20, "separator must be near-grey: {sep:?}");
            // ... and lies between the window and text luminance.
            let lum = |c: egui::Color32| {
                0.2126 * c.r() as f32 + 0.7152 * c.g() as f32 + 0.0722 * c.b() as f32
            };
            let (lo, hi) = (
                lum(style.background).min(lum(style.text)),
                lum(style.background).max(lum(style.text)),
            );
            let l = lum(sep);
            assert!(
                l >= lo - 1.0 && l <= hi + 1.0,
                "separator {sep:?} out of range"
            );
        }
    }

    #[test]
    fn mix_hsv_is_identity_and_obeys_balance() {
        let a = egui::Color32::from_rgb(0x31, 0x36, 0x3b);
        let b = egui::Color32::from_rgb(0xfc, 0xfc, 0xfc);
        // balance = 0 returns `a`, balance = 1 returns `b`.
        assert_eq!(mix_hsv(a, b, 0.0), a);
        assert_eq!(mix_hsv(a, b, 1.0), b);
        // balance = 0.2 stays much closer to `a` than to `b`.
        let mid = mix_hsv(a, b, 0.2);
        let dist = |x: egui::Color32, y: egui::Color32| {
            let dr = x.r() as f32 - y.r() as f32;
            let dg = x.g() as f32 - y.g() as f32;
            let db = x.b() as f32 - y.b() as f32;
            (dr * dr + dg * dg + db * db).sqrt()
        };
        assert!(dist(mid, a) < dist(mid, b));
    }

    #[test]
    fn hsv_roundtrip_preserves_colors() {
        for rgb in [
            [0xef, 0xf0, 0xf1],
            [0x23, 0x26, 0x29],
            [0x3d, 0xae, 0xe9],
            [0x00, 0x00, 0x00],
            [0xff, 0xff, 0xff],
            [0x78, 0xa9, 0xff],
        ] {
            let c = egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
            let (h, s, v) = rgb_to_hsv(c);
            assert_eq!(hsv_to_rgb(h, s, v), rgb, "roundtrip failed for {c:?}");
        }
    }

    #[test]
    fn hover_tint_lies_between_view_and_selection() {
        for style in [GuiStyle::dark(), GuiStyle::light()] {
            let lum = |c: egui::Color32| {
                0.2126 * c.r() as f32 + 0.7152 * c.g() as f32 + 0.0722 * c.b() as f32
            };
            let (lo, hi) = (
                lum(style.surface).min(lum(style.accent)),
                lum(style.surface).max(lum(style.accent)),
            );
            let l = lum(style.hover);
            assert!(l >= lo - 1.0 && l <= hi + 1.0);
        }
    }
}
