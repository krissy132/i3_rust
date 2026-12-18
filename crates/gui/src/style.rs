//! UI styling for the i3neu GUI.
//!
//! All colors, spacing and text styles live here. Changing the look of the
//! whole application happens in this one file — the page modules only use
//! [`egui::Style`] and [`egui::Visuals`] produced by [`GuiStyle`].

use eframe::egui;
use egui::epaint::CornerRadius;

/// A self-contained style description for the i3neu GUI.
///
/// This is the single place to tweak the application's appearance. Later
/// it can be extended to load/save a user-chosen theme (dark/light,
/// accent color, etc.) from the config file.
#[derive(Debug, Clone)]
pub struct GuiStyle {
    /// Base background color.
    pub background: egui::Color32,
    /// Surface color for panels and windows (slightly lighter than background).
    pub surface: egui::Color32,
    /// Primary text color.
    pub text: egui::Color32,
    /// Secondary/muted text color.
    pub text_muted: egui::Color32,
    /// Accent color used for buttons, links, active states.
    pub accent: egui::Color32,
    /// Border color for panels and input fields.
    pub border: egui::Color32,
    /// Color for success/positive states.
    pub success: egui::Color32,
    /// Color for error/negative states.
    pub error: egui::Color32,
    /// Warning color.
    pub warning: egui::Color32,
}

impl GuiStyle {
    /// Dark theme inspired by modern tiling-WM configs (Catppuccin mocha-like).
    fn dark() -> Self {
        Self {
            background: egui::Color32::from_rgb(0x23, 0x23, 0x2e),
            surface: egui::Color32::from_rgb(0x2d, 0x2d, 0x3a),
            text: egui::Color32::from_rgb(0xe0, 0xe0, 0xe0),
            text_muted: egui::Color32::from_rgb(0x90, 0x90, 0xa0),
            accent: egui::Color32::from_rgb(0x78, 0xa9, 0xff),
            border: egui::Color32::from_rgb(0x3d, 0x3d, 0x4a),
            success: egui::Color32::from_rgb(0x8e, 0xc9, 0xa2),
            error: egui::Color32::from_rgb(0xef, 0x6f, 0x6f),
            warning: egui::Color32::from_rgb(0xe5, 0xc8, 0x90),
        }
    }

    /// Light theme: KDE System Settings look — light gray background,
    /// subtle borders, compact spacing.
    fn light() -> Self {
        Self {
            background: egui::Color32::from_rgb(0xee, 0xee, 0xf0),
            surface: egui::Color32::from_rgb(0xf5, 0xf5, 0xf7),
            text: egui::Color32::from_rgb(0x20, 0x20, 0x28),
            text_muted: egui::Color32::from_rgb(0x70, 0x70, 0x80),
            accent: egui::Color32::from_rgb(0x3d, 0x5a, 0xee),
            border: egui::Color32::from_rgb(0xd0, 0xd0, 0xda),
            success: egui::Color32::from_rgb(0x2e, 0x7d, 0x4a),
            error: egui::Color32::from_rgb(0xc0, 0x39, 0x2b),
            warning: egui::Color32::from_rgb(0xb9, 0x77, 0x0e),
        }
    }
}

impl Default for GuiStyle {
    fn default() -> Self {
        Self::dark()
    }
}

impl GuiStyle {
    /// Apply this style to an egui context for both dark and light themes,
    /// so the layout stays identical and only the colors change.
    pub fn apply_to_ctx(&self, ctx: &egui::Context) {
        // Dark theme: this style's colors.
        let mut dark_style = egui::Style::default();
        self.apply_visuals(&mut dark_style);
        self.apply_spacing(&mut dark_style);
        ctx.set_style_of(egui::Theme::Dark, std::sync::Arc::new(dark_style));

        // Light theme: light colors, same spacing.
        let light_colors = Self::light();
        let mut light_style = egui::Style::default();
        light_colors.apply_visuals(&mut light_style);
        self.apply_spacing(&mut light_style);
        ctx.set_style_of(egui::Theme::Light, std::sync::Arc::new(light_style));
    }

    /// Apply this style's colors to an egui [`Style`].
    fn apply_visuals(&self, style: &mut egui::Style) {
        style.visuals.window_fill = self.surface;
        style.visuals.panel_fill = self.surface;
        style.visuals.faint_bg_color = self.surface;
        style.visuals.extreme_bg_color = self.surface;
        style.visuals.hyperlink_color = self.accent;
        style.visuals.warn_fg_color = self.warning;
        style.visuals.error_fg_color = self.error;
        style.visuals.window_corner_radius = CornerRadius::same(6);

        let text_stroke = egui::Stroke::new(1.0, self.text);
        let muted_stroke = egui::Stroke::new(1.0, self.text_muted);
        let accent_stroke = egui::Stroke::new(1.0, self.accent);
        let border_stroke = egui::Stroke::new(1.0, self.border);

        style.visuals.widgets.noninteractive.bg_fill = self.surface;
        style.visuals.widgets.noninteractive.fg_stroke = muted_stroke;
        style.visuals.widgets.noninteractive.bg_stroke = border_stroke;
        style.visuals.widgets.inactive.bg_fill = self.surface;
        style.visuals.widgets.inactive.fg_stroke = text_stroke;
        style.visuals.widgets.inactive.bg_stroke = border_stroke;
        style.visuals.widgets.active.bg_fill = self.accent;
        style.visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, self.background);
        style.visuals.widgets.active.bg_stroke = accent_stroke;
        style.visuals.widgets.hovered.bg_fill = self.border;
        style.visuals.widgets.hovered.fg_stroke = text_stroke;
        style.visuals.widgets.hovered.bg_stroke = accent_stroke;
        style.visuals.widgets.open.bg_fill = self.surface;
        style.visuals.widgets.open.bg_stroke = border_stroke;

        // Window shadow.
        style.visuals.window_shadow = egui::epaint::Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: egui::Color32::from_black_alpha(120),
        };
    }

    /// Apply spacing to an egui [`Style`].
    fn apply_spacing(&self, style: &mut egui::Style) {
        style.spacing.item_spacing = egui::vec2(12.0, 8.0);
        style.spacing.window_margin = egui::vec2(16.0, 16.0).into();
        style.spacing.menu_margin = egui::vec2(12.0, 8.0).into();
        style.spacing.button_padding = egui::vec2(12.0, 8.0);
        style.spacing.slider_width = 200.0;
        style.spacing.indent = 24.0;
        style.spacing.interact_size = egui::vec2(22.0, 22.0);
        style.spacing.combo_width = 220.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_style_has_sensible_colors() {
        let style = GuiStyle::default();
        // Background should be dark.
        assert!(style.background.r() < 64);
        assert!(style.background.g() < 64);
        assert!(style.background.b() > 32);
        // Accent should be a blue.
        assert!(style.accent.b() > style.accent.r());
        assert!(style.accent.b() > style.accent.g());
    }
}
