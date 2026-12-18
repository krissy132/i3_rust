//! `I3neuGuiApp` — the main egui application.
//!
//! The app holds an in-memory `Config`, renders one of several pages
//! (shortcuts, appearance, bar, about), and persists changes to disk with an
//! optional IPC reload to the running WM.
//!
//! Every user action goes through [`ConfigBridge`], so errors are shown in the
//! UI instead of panicking.

use std::path::PathBuf;

use eframe::egui;
use i3neu_config::model::{AppearanceConfig, BarConfig};
use i3neu_config::{Action, Config, Direction, Keybinding, MovementAxes, SplitMode};

use crate::config_bridge::{
    ConfigBridgeError, backup_path, default_config_path, reload_wm, save_config,
};
use crate::style::GuiStyle;

// ---------------------------------------------------------------------------
// Status message
// ---------------------------------------------------------------------------

/// A transient status message shown at the bottom of the window.
struct StatusMessage {
    kind: StatusKind,
    text: String,
}

enum StatusKind {
    Info,
    Success,
    Error,
}

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

/// Which configuration page is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Shortcuts,
    Appearance,
    Bar,
    About,
}

impl Tab {}

/// Ein Sidebar-Eintrag im KDE-Stil: Kategorie mit Icon und Label,
/// die auf ein `Tab` verweist.
struct SidebarCategory {
    icon: &'static str,
    label: &'static str,
    tab: Tab,
}

impl SidebarCategory {
    fn all() -> Vec<Self> {
        vec![
            // Appearance-Gruppe
            SidebarCategory {
                icon: "🎨",
                label: "Appearance",
                tab: Tab::Appearance,
            },
            // Workspace-Gruppe
            SidebarCategory {
                icon: "⌨",
                label: "Keyboard Shortcuts",
                tab: Tab::Shortcuts,
            },
            SidebarCategory {
                icon: "📊",
                label: "Status Bar",
                tab: Tab::Bar,
            },
            // System-Gruppe
            SidebarCategory {
                icon: "ℹ",
                label: "About",
                tab: Tab::About,
            },
        ]
    }

    fn tab(&self) -> Tab {
        self.tab
    }

    /// Rendert den Eintrag als "Icon + Label" in der Sidebar.
    fn render(&self, ui: &mut egui::Ui, selected: bool) -> bool {
        let label_text = format!("{}  {}", self.icon, self.label);
        ui.selectable_label(selected, label_text).clicked()
    }
}

// ---------------------------------------------------------------------------
// Main app
// ---------------------------------------------------------------------------

/// Ephemeral UI state for the Appearance page (not persisted to config).
#[derive(Default)]
struct AppearanceUiState {
    /// Whether the standard-color list is open for the focused-border color.
    show_focus_colors: bool,
    /// Whether the standard-color list is open for the unfocused-border color.
    show_unfocused_colors: bool,
    /// Whether the standard-color list is open for the background color.
    show_background_colors: bool,
    /// Whether the user chose a custom cursor image (vs. the WM default).
    cursor_custom: bool,
}

/// The GUI application state.
pub struct I3neuGuiApp {
    /// Current style (colors, spacing).
    style: GuiStyle,
    /// Currently open tab.
    tab: Tab,
    /// In-memory config being edited.
    config: Config,
    /// Path to the config file on disk.
    config_path: PathBuf,
    /// Path to the backup file.
    backup_path: PathBuf,
    /// Last status message shown to the user (error or success).
    status: Option<StatusMessage>,
    /// Ephemeral UI state for the Appearance page.
    appearance_ui: AppearanceUiState,
}

impl I3neuGuiApp {
    /// Create a new app, loading the config from disk (or defaults).
    pub fn new() -> Self {
        let style = GuiStyle::default();

        let config_path = default_config_path().unwrap_or_else(|| PathBuf::from("config.toml"));
        let backup_path = backup_path(&config_path);

        // Load with fallback: user config → backup → built-in default.
        let (config, report) =
            i3neu_config::fallback::load_with_fallback(&config_path, Some(&backup_path));

        let status = match report.source {
            i3neu_config::error::ConfigSource::Primary => None,
            i3neu_config::error::ConfigSource::Backup => Some(StatusMessage {
                kind: StatusKind::Info,
                text: format!(
                    "Primary config could not be loaded; using the backup. {}",
                    report.primary_error.as_deref().unwrap_or("Unknown error")
                ),
            }),
            i3neu_config::error::ConfigSource::Builtin => Some(StatusMessage {
                kind: StatusKind::Error,
                text: format!(
                    "Primary config and backup could not be loaded; using defaults. {}",
                    report.primary_error.as_deref().unwrap_or("Unknown error")
                ),
            }),
        };

        Self {
            style,
            tab: Tab::Shortcuts,
            config,
            config_path,
            backup_path,
            status,
            appearance_ui: AppearanceUiState::default(),
        }
    }

    /// Show a status message to the user.
    fn set_status(&mut self, kind: StatusKind, text: impl Into<String>) {
        self.status = Some(StatusMessage {
            kind,
            text: text.into(),
        });
    }

    /// Clear any pending status message.
    fn clear_status(&mut self) {
        self.status = None;
    }

    /// Save the current config to disk and optionally reload the WM.
    fn save_and_reload(&mut self, reload: bool) {
        self.clear_status();

        match save_config(&self.config, &self.config_path, Some(&self.backup_path)) {
            Ok(()) => {
                if reload {
                    match reload_wm() {
                        Ok(()) => {
                            self.set_status(StatusKind::Success, "Saved and WM reloaded");
                        }
                        Err(ConfigBridgeError::WmNotRunning) => {
                            self.set_status(StatusKind::Info, "Saved (no WM running to reload)");
                        }
                        Err(e) => {
                            self.set_status(
                                StatusKind::Error,
                                format!("Saved, but WM reload failed: {e}"),
                            );
                        }
                    }
                } else {
                    self.set_status(StatusKind::Success, "Config saved");
                }
            }
            Err(ConfigBridgeError::Parse(e)) => {
                self.set_status(
                    StatusKind::Error,
                    format!("Cannot save: generated TOML is invalid: {e}"),
                );
            }
            Err(ConfigBridgeError::Validation(e)) => {
                self.set_status(
                    StatusKind::Error,
                    format!("Cannot save: invalid configuration: {e}"),
                );
            }
            Err(ConfigBridgeError::RoundTrip(e)) => {
                self.set_status(
                    StatusKind::Error,
                    format!("Cannot save: TOML round-trip check failed: {e}"),
                );
            }
            Err(ConfigBridgeError::Write(e)) => {
                self.set_status(StatusKind::Error, format!("Save failed: {e}"));
            }
            Err(ConfigBridgeError::Ipc(e)) => {
                self.set_status(StatusKind::Error, format!("IPC error: {e}"));
            }
            Err(ConfigBridgeError::WmNotRunning) => {
                self.set_status(StatusKind::Info, "Saved (no WM running)");
            }
        }
    }

    fn set_terminal_command(&mut self, command: String) {
        self.config.terminal.command = command;
    }

    fn set_layout_split(&mut self, split: SplitMode) {
        self.config.layout.split = split;
    }

    fn set_movement_axes(&mut self, movement_axes: MovementAxes) {
        self.config.layout.movement_axes = movement_axes;
    }

    fn set_appearance_color(&mut self, field: AppearanceColorField, value: Option<String>) {
        let appearance = self
            .config
            .appearance
            .get_or_insert_with(empty_appearance_config);
        let target = match field {
            AppearanceColorField::FocusBorder => &mut appearance.focus_border_color,
            AppearanceColorField::UnfocusedBorder => &mut appearance.unfocused_border_color,
            AppearanceColorField::Background => &mut appearance.background_color,
        };
        *target = value;
    }

    fn set_cursor_image(&mut self, value: String) {
        let appearance = self
            .config
            .appearance
            .get_or_insert_with(empty_appearance_config);
        appearance.cursor_image = if value.is_empty() { None } else { Some(value) };
    }

    fn set_cursor_size(&mut self, value: Option<u32>) {
        let appearance = self
            .config
            .appearance
            .get_or_insert_with(empty_appearance_config);
        appearance.cursor_size = value;
    }

    fn set_background_image(&mut self, value: String) {
        let appearance = self
            .config
            .appearance
            .get_or_insert_with(empty_appearance_config);
        appearance.background_image = if value.is_empty() { None } else { Some(value) };
    }

    fn set_bar_config(&mut self, bar: BarConfig) {
        self.config.bar = Some(bar);
    }

    fn add_keybinding(&mut self) {
        self.config.keybindings.push(Keybinding {
            keys: String::new(),
            action: Action::Kill,
        });
    }

    fn remove_keybinding(&mut self, index: usize) {
        if index < self.config.keybindings.len() {
            self.config.keybindings.remove(index);
        }
    }
}

impl eframe::App for I3neuGuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx();

        // Apply our custom style (same layout for dark and light, colors differ).
        self.style.apply_to_ctx(ctx);

        // Sidebar:Hauptinhalt = ca. 1:4 (25% / 75%), wie bei KDE Systemeinstellungen.
        let sidebar_width = ui.available_width() * 0.25;
        egui::Panel::left("navigation")
            .resizable(false)
            .default_size(sidebar_width)
            .show(ui, |ui| {
                // Oben: Anwendungstitel und Suche (wie KDE).
                ui.add_space(4.0);
                ui.heading("i3neu");
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);

                // Suchleiste oben.
                let mut search = String::new();
                ui.text_edit_singleline(&mut search);
                ui.add_space(8.0);

                // Kategorie-Liste, gruppiert wie in KDE Systemeinstellungen.
                let categories = SidebarCategory::all();
                for (i, category) in categories.iter().enumerate() {
                    let selected = self.tab == category.tab();
                    if category.render(ui, selected) {
                        self.tab = category.tab();
                    }
                    // Leerzeichen zwischen Kategorien (außer nach der letzten).
                    if i < categories.len() - 1 {
                        ui.add_space(2.0);
                    }
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                // Global actions am unteren Rand der Sidebar.
                ui.horizontal(|ui| {
                    if ui.button("💾 Save").clicked() {
                        self.save_and_reload(true);
                    }
                    if ui
                        .button("💾")
                        .on_hover_text("Save without reloading the WM")
                        .clicked()
                    {
                        self.save_and_reload(false);
                    }
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                if let Some(status) = &self.status {
                    let color = match status.kind {
                        StatusKind::Success => self.style.success,
                        StatusKind::Error => self.style.error,
                        StatusKind::Info => self.style.text_muted,
                    };
                    ui.colored_label(color, &status.text);
                }
            });

        // Hauptinhalt: scrollbar, keine Rahmen um Sektionen — nur
        // Labels, Separatoren und Abstände auf hellem Hintergrund.
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(8.0);
            ui.heading(match self.tab {
                Tab::Shortcuts => "Keyboard Shortcuts",
                Tab::Appearance => "Appearance",
                Tab::Bar => "Status Bar",
                Tab::About => "About",
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(16.0);

            match self.tab {
                Tab::Shortcuts => self.render_shortcuts_page(ui),
                Tab::Appearance => self.render_appearance_page(ui),
                Tab::Bar => self.render_bar_page(ui),
                Tab::About => self.render_about_page(ui),
            };

            ui.add_space(24.0);
        });
    }
}

// ---------------------------------------------------------------------------
// Page: Shortcuts
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_shortcuts_page(&mut self, ui: &mut egui::Ui) {
        // Section: Terminal
        ui.label("Terminal");
        ui.separator();
        let mut terminal_command = self.config.terminal.command.clone();
        ui.horizontal(|ui| {
            ui.label("Command:");
            ui.text_edit_singleline(&mut terminal_command);
        });
        if terminal_command != self.config.terminal.command {
            self.set_terminal_command(terminal_command);
        }
        ui.add_space(10.0);

        // Section: Keybindings
        ui.label("Keybindings");
        ui.separator();
        ui.label(
            "Each keybinding is editable. The action payload is updated directly in the \
             configuration; invalid combinations are reported when you save.",
        );
        ui.add_space(6.0);

        let mut remove_index = None;

        for (index, binding) in self.config.keybindings.iter_mut().enumerate() {
            let mut remove = false;
            ui.horizontal(|ui| {
                ui.label("Keys:");
                ui.text_edit_singleline(&mut binding.keys);
                if ui.button("🗑 Remove").clicked() {
                    remove = true;
                }
            });
            render_action_editor(ui, index, binding);
            if remove {
                remove_index = Some(index);
            }
            ui.add_space(4.0);
        }

        if let Some(index) = remove_index {
            self.remove_keybinding(index);
        }

        ui.add_space(10.0);
        if ui.button("➕ Add keybinding").clicked() {
            self.add_keybinding();
        }
    }
}

// ---------------------------------------------------------------------------
// Page: Appearance
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_appearance_page(&mut self, ui: &mut egui::Ui) {
        // Section: Colors
        ui.label("Colors");
        ui.separator();

        let mut focus_border = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.focus_border_color.clone());
        let mut unfocused_border = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.unfocused_border_color.clone());
        let mut background_color = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.background_color.clone());

        ui.label("Focused window border:");
        let focus_changed = render_color_picker(
            ui,
            &mut focus_border,
            true,
            &mut self.appearance_ui.show_focus_colors,
        );
        ui.add_space(6.0);

        ui.label("Unfocused window border:");
        let unfocused_changed = render_color_picker(
            ui,
            &mut unfocused_border,
            true,
            &mut self.appearance_ui.show_unfocused_colors,
        );
        ui.add_space(6.0);

        ui.label("Root background color:");
        let background_changed = render_color_picker(
            ui,
            &mut background_color,
            true,
            &mut self.appearance_ui.show_background_colors,
        );

        if focus_changed {
            self.set_appearance_color(AppearanceColorField::FocusBorder, focus_border);
        }
        if unfocused_changed {
            self.set_appearance_color(AppearanceColorField::UnfocusedBorder, unfocused_border);
        }
        if background_changed {
            self.set_appearance_color(AppearanceColorField::Background, background_color);
        }
        ui.add_space(10.0);

        // Section: Images
        ui.label("Images");
        ui.separator();

        // Cursor mode: standard (WM default) vs custom (PNG).
        ui.label("Cursor:");
        egui::ComboBox::new("cursor_mode", "")
            .selected_text(if self.appearance_ui.cursor_custom {
                "Custom (PNG)"
            } else {
                "Standard"
            })
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(!self.appearance_ui.cursor_custom, "Standard (WM default)")
                    .clicked()
                {
                    self.appearance_ui.cursor_custom = false;
                }
                if ui
                    .selectable_label(self.appearance_ui.cursor_custom, "Custom (PNG)")
                    .clicked()
                {
                    self.appearance_ui.cursor_custom = true;
                }
            });

        let mut cursor_image = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.cursor_image.clone())
            .unwrap_or_default();
        if self.appearance_ui.cursor_custom {
            ui.horizontal(|ui| {
                ui.label("Cursor image (PNG):");
                let cursor_changed = ui.text_edit_singleline(&mut cursor_image).changed();
                if cursor_changed {
                    self.set_cursor_image(cursor_image.clone());
                }
                if ui.button("Browse…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("PNG image", &["png"])
                        .pick_file()
                {
                    self.set_cursor_image(path.to_string_lossy().to_string());
                }
            });
        }

        // Cursor size in pixels.
        let mut cursor_size = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.cursor_size)
            .unwrap_or(24);
        ui.horizontal(|ui| {
            ui.label("Cursor size (px):");
            let size_changed = ui
                .add(egui::DragValue::new(&mut cursor_size).range(1..=1024))
                .changed();
            if size_changed {
                self.set_cursor_size(Some(cursor_size));
            }
        });

        // Background image.
        let mut background_image = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.background_image.clone())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Background image:");
            let bg_changed = ui.text_edit_singleline(&mut background_image).changed();
            if bg_changed {
                self.set_background_image(background_image.clone());
            }
            if ui.button("Browse…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("PNG image", &["png"])
                    .pick_file()
            {
                self.set_background_image(path.to_string_lossy().to_string());
            }
        });
        ui.colored_label(
            self.style.warning,
            "Background images are parsed and preserved but not applied by the window manager yet.",
        );
        ui.add_space(10.0);

        // Section: Layout policy
        ui.label("Layout policy");
        ui.separator();

        ui.label("Split mode:");
        egui::ComboBox::new("split_mode", "Split mode")
            .selected_text(match self.config.layout.split {
                SplitMode::SideBySide => "Side by side (horizontal)",
                SplitMode::Stacked => "Stacked (vertical)",
            })
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        self.config.layout.split == SplitMode::SideBySide,
                        "Side by side (windows next to each other)",
                    )
                    .clicked()
                {
                    self.set_layout_split(SplitMode::SideBySide);
                }
                if ui
                    .selectable_label(
                        self.config.layout.split == SplitMode::Stacked,
                        "Stacked (windows above each other)",
                    )
                    .clicked()
                {
                    self.set_layout_split(SplitMode::Stacked);
                }
            });

        ui.add_space(6.0);

        ui.label("Movement axes:");
        egui::ComboBox::new("movement_axes", "Movement axes")
            .selected_text(match self.config.layout.movement_axes {
                MovementAxes::Normal => "Normal",
                MovementAxes::Swapped => "Swapped",
            })
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        self.config.layout.movement_axes == MovementAxes::Normal,
                        "Normal (keep configured directions)",
                    )
                    .clicked()
                {
                    self.set_movement_axes(MovementAxes::Normal);
                }
                if ui
                    .selectable_label(
                        self.config.layout.movement_axes == MovementAxes::Swapped,
                        "Swapped (map Up/Left and Down/Right)",
                    )
                    .clicked()
                {
                    self.set_movement_axes(MovementAxes::Swapped);
                }
            });
    }
}

/// A color picker: a swatch showing the current color, a button to open a
/// list of the 16 standard colors, and an "RGB code" row with three input
/// fields (R, G, B). Returns `true` when the value changed.
fn render_color_picker(
    ui: &mut egui::Ui,
    value: &mut Option<String>,
    allow_unset: bool,
    show_list: &mut bool,
) -> bool {
    let mut changed = false;
    let current_rgb = value.as_deref().and_then(hex_to_rgb).unwrap_or([0, 0, 0]);

    ui.horizontal(|ui| {
        // Preview: current color swatch + hex or "(WM default)".
        if let Some(hex) = value.as_deref() {
            let rgb = hex_to_rgb(hex).unwrap_or([0, 0, 0]);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 16.0), egui::Sense::hover());
            ui.painter_at(rect).rect_filled(
                rect,
                egui::CornerRadius::same(2),
                egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
            );
            ui.monospace(hex);
        } else if allow_unset {
            ui.label(egui::RichText::new("(WM default)").italics());
        }
        if allow_unset && value.is_some() && ui.button("unset").clicked() {
            *value = None;
            changed = true;
        }
        // Toggle button for the standard-color list.
        if ui
            .button(if *show_list { "▲" } else { "▼" })
            .on_hover_text("Choose from standard colors")
            .clicked()
        {
            *show_list = !*show_list;
        }
    });

    if *show_list {
        ui.group(|ui| {
            ui.label("Standard colors:");
            egui::Grid::new("standard_colors").show(ui, |ui| {
                for (i, (name, hex)) in STANDARD_COLORS.iter().enumerate() {
                    let rgb = hex_to_rgb(hex).unwrap_or([0, 0, 0]);
                    let selected = value.as_deref() == Some(hex);
                    let response = ui.add_sized(
                        egui::vec2(20.0, 16.0),
                        egui::Button::new("")
                            .fill(egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]))
                            .frame(selected),
                    );
                    if response.clicked() && value.as_deref() != Some(hex) {
                        *value = Some(hex.to_string());
                        changed = true;
                    }
                    response.on_hover_text(format!("{name} ({hex})"));
                    if (i + 1) % 4 == 0 {
                        ui.end_row();
                    }
                }
            });
        });
    }

    // RGB code input row.
    let mut rgb = current_rgb;
    let mut rgb_changed = false;
    ui.horizontal(|ui| {
        ui.label("RGB code:");
        rgb_changed |= ui
            .add(egui::DragValue::new(&mut rgb[0]).range(0..=255))
            .changed();
        rgb_changed |= ui
            .add(egui::DragValue::new(&mut rgb[1]).range(0..=255))
            .changed();
        rgb_changed |= ui
            .add(egui::DragValue::new(&mut rgb[2]).range(0..=255))
            .changed();
    });
    if rgb_changed {
        let hex = rgb_to_hex(rgb);
        if value.as_deref() != Some(hex.as_str()) {
            *value = Some(hex);
            changed = true;
        }
    }

    changed
}

// ---------------------------------------------------------------------------
// Page: Bar
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_bar_page(&mut self, ui: &mut egui::Ui) {
        // Section: General
        ui.label("General");
        ui.separator();

        let mut bar = self.config.bar.clone().unwrap_or_default();
        let mut changed = false;

        ui.horizontal(|ui| {
            ui.label("Enabled:");
            changed |= ui.checkbox(&mut bar.enabled, "").changed();
        });
        ui.horizontal(|ui| {
            ui.label("Position:");
            egui::ComboBox::new("bar_position", "")
                .selected_text(&bar.position)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(bar.position == "top", "Top").clicked() {
                        bar.position = "top".to_string();
                        changed = true;
                    }
                    if ui
                        .selectable_label(bar.position == "bottom", "Bottom")
                        .clicked()
                    {
                        bar.position = "bottom".to_string();
                        changed = true;
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.label("Height (px):");
            changed |= ui
                .add(
                    egui::DragValue::new(&mut bar.height)
                        .range(1..=1024)
                        .clamp_existing_to_range(false),
                )
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("Font size:");
            changed |= ui.add(egui::DragValue::new(&mut bar.font_size)).changed();
        });
        ui.horizontal(|ui| {
            ui.label("Font family:");
            changed |= ui.text_edit_singleline(&mut bar.font_family).changed();
        });
        ui.horizontal(|ui| {
            ui.label("Update interval (ms):");
            changed |= ui
                .add(egui::DragValue::new(&mut bar.update_interval_ms))
                .changed();
        });

        if changed {
            self.set_bar_config(bar);
        }
        ui.add_space(10.0);

        // Section: Colors
        ui.label("Colors");
        ui.separator();

        let mut bar = self.config.bar.clone().unwrap_or_default();
        let mut changed = false;

        ui.label("Background color:");
        if edit_string_color(ui, &mut bar.background) {
            changed = true;
        }
        ui.add_space(8.0);
        ui.label("Foreground (text) color:");
        if edit_string_color(ui, &mut bar.foreground) {
            changed = true;
        }
        ui.add_space(8.0);
        ui.label("Accent color:");
        if edit_string_color(ui, &mut bar.accent) {
            changed = true;
        }

        if changed {
            self.set_bar_config(bar);
        }
        ui.add_space(10.0);

        // Section: Padding
        ui.label("Padding (px)");
        ui.separator();

        let mut bar = self.config.bar.clone().unwrap_or_default();
        let mut changed = false;

        ui.horizontal(|ui| {
            ui.label("Left:");
            changed |= ui
                .add(egui::DragValue::new(&mut bar.padding.left))
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("Right:");
            changed |= ui
                .add(egui::DragValue::new(&mut bar.padding.right))
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("Top:");
            changed |= ui.add(egui::DragValue::new(&mut bar.padding.top)).changed();
        });
        ui.horizontal(|ui| {
            ui.label("Bottom:");
            changed |= ui
                .add(egui::DragValue::new(&mut bar.padding.bottom))
                .changed();
        });

        if changed {
            self.set_bar_config(bar);
        }
        ui.add_space(10.0);

        // Section: Modules
        ui.label("Modules");
        ui.separator();

        let mut bar = self.config.bar.clone().unwrap_or_default();
        let mut changed = false;

        if self.config.bar.is_none() {
            ui.label(
                "No [bar] section is configured. Editing a field below creates one with the \
                 current defaults.",
            );
        }

        for module in &mut bar.modules {
            ui.horizontal(|ui| {
                changed |= ui.checkbox(&mut module.enabled, &module.name).changed();
                ui.label(format!("({} keys)", module.config.len()));
            });
            ui.add_space(4.0);
        }

        ui.add_space(8.0);
        let mut remove_section = false;
        if self.config.bar.is_some() && ui.button("Remove [bar] section").clicked() {
            remove_section = true;
        }

        if remove_section {
            self.config.bar = None;
        } else if changed {
            self.set_bar_config(bar);
        }
    }
}

// ---------------------------------------------------------------------------
// Page: About
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_about_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("About i3neu GUI");
        ui.label("A graphical configuration editor for the i3-rust window manager.");
        ui.separator();
        ui.label("Config file:");
        ui.monospace(self.config_path.display().to_string());
        ui.label("Backup file:");
        ui.monospace(self.backup_path.display().to_string());
        ui.separator();
        ui.label(
            "Monitor placement/scaling and DPMS are not applied by the window manager yet, \
             so those options are intentionally not editable here.",
        );
        ui.label(
            "Background images are also not applied yet; the appearance page shows that \
             field as read-only.",
        );
        ui.separator();
        ui.hyperlink("https://github.com/krissy132/i3_rust");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppearanceColorField {
    FocusBorder,
    UnfocusedBorder,
    Background,
}

fn empty_appearance_config() -> AppearanceConfig {
    AppearanceConfig {
        focus_border_color: None,
        unfocused_border_color: None,
        background_color: None,
        background_image: None,
        cursor_image: None,
        cursor_size: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionType {
    Spawn,
    Exec,
    Focus,
    Move,
    Resize,
    Workspace,
    MoveToWorkspace,
    ToggleFloat,
    ToggleFullscreen,
    Kill,
    Reload,
}

impl ActionType {
    const ALL: [Self; 11] = [
        Self::Spawn,
        Self::Exec,
        Self::Focus,
        Self::Move,
        Self::Resize,
        Self::Workspace,
        Self::MoveToWorkspace,
        Self::ToggleFloat,
        Self::ToggleFullscreen,
        Self::Kill,
        Self::Reload,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Exec => "exec",
            Self::Focus => "focus",
            Self::Move => "move",
            Self::Resize => "resize",
            Self::Workspace => "workspace",
            Self::MoveToWorkspace => "move_to_workspace",
            Self::ToggleFloat => "toggle_float",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::Kill => "kill",
            Self::Reload => "reload",
        }
    }

    fn from_action(action: &Action) -> Self {
        match action {
            Action::Spawn { .. } => Self::Spawn,
            Action::Exec { .. } => Self::Exec,
            Action::Focus { .. } => Self::Focus,
            Action::Move { .. } => Self::Move,
            Action::Resize { .. } => Self::Resize,
            Action::Workspace { .. } => Self::Workspace,
            Action::MoveToWorkspace { .. } => Self::MoveToWorkspace,
            Action::ToggleFloat => Self::ToggleFloat,
            Action::ToggleFullscreen => Self::ToggleFullscreen,
            Action::Kill => Self::Kill,
            Action::Reload => Self::Reload,
        }
    }
}

fn action_for_type(action_type: ActionType, previous: &Action) -> Action {
    let command = match previous {
        Action::Spawn { command } | Action::Exec { command } => Some(command.clone()),
        _ => None,
    };
    let direction = match previous {
        Action::Focus { direction } | Action::Move { direction } | Action::Resize { direction } => {
            Some(*direction)
        }
        _ => None,
    };
    let workspace = match previous {
        Action::Workspace { number } | Action::MoveToWorkspace { number } => Some(*number),
        _ => None,
    };

    match action_type {
        ActionType::Spawn => Action::Spawn {
            command: command.unwrap_or_default(),
        },
        ActionType::Exec => Action::Exec {
            command: command.unwrap_or_default(),
        },
        ActionType::Focus => Action::Focus {
            direction: direction.unwrap_or(Direction::Left),
        },
        ActionType::Move => Action::Move {
            direction: direction.unwrap_or(Direction::Left),
        },
        ActionType::Resize => Action::Resize {
            direction: direction.unwrap_or(Direction::Left),
        },
        ActionType::Workspace => Action::Workspace {
            number: workspace.unwrap_or(1),
        },
        ActionType::MoveToWorkspace => Action::MoveToWorkspace {
            number: workspace.unwrap_or(1),
        },
        ActionType::ToggleFloat => Action::ToggleFloat,
        ActionType::ToggleFullscreen => Action::ToggleFullscreen,
        ActionType::Kill => Action::Kill,
        ActionType::Reload => Action::Reload,
    }
}

fn render_action_editor(ui: &mut egui::Ui, index: usize, binding: &mut Keybinding) {
    let current_type = ActionType::from_action(&binding.action);
    let mut next_type = None;

    egui::ComboBox::new(("keybinding-action-type", index), "Action")
        .selected_text(current_type.label())
        .show_ui(ui, |ui| {
            for action_type in ActionType::ALL {
                if ui
                    .selectable_label(action_type == current_type, action_type.label())
                    .clicked()
                {
                    next_type = Some(action_type);
                }
            }
        });

    if let Some(action_type) = next_type {
        binding.action = action_for_type(action_type, &binding.action);
    }

    match &mut binding.action {
        Action::Spawn { command } | Action::Exec { command } => {
            ui.horizontal(|ui| {
                ui.label("Command:");
                ui.text_edit_singleline(command);
            });
        }
        Action::Focus { .. } | Action::Move { .. } | Action::Resize { .. } => {
            let current_direction = match &binding.action {
                Action::Focus { direction }
                | Action::Move { direction }
                | Action::Resize { direction } => *direction,
                _ => Direction::Left,
            };
            let mut next_direction = None;
            egui::ComboBox::new(("keybinding-direction", index), "Direction")
                .selected_text(format!("{current_direction:?}"))
                .show_ui(ui, |ui| {
                    for direction in [
                        Direction::Left,
                        Direction::Right,
                        Direction::Up,
                        Direction::Down,
                    ] {
                        if ui
                            .selectable_label(
                                direction == current_direction,
                                format!("{direction:?}"),
                            )
                            .clicked()
                        {
                            next_direction = Some(direction);
                        }
                    }
                });
            if let Some(direction) = next_direction {
                if let Action::Focus { .. } = binding.action {
                    binding.action = Action::Focus { direction };
                } else if let Action::Move { .. } = binding.action {
                    binding.action = Action::Move { direction };
                } else if let Action::Resize { .. } = binding.action {
                    binding.action = Action::Resize { direction };
                }
            }
        }
        Action::Workspace { number } | Action::MoveToWorkspace { number } => {
            ui.horizontal(|ui| {
                ui.label("Workspace:");
                ui.add(
                    egui::DragValue::new(number)
                        .range(1..=99)
                        .clamp_existing_to_range(false),
                );
            });
        }
        Action::ToggleFloat | Action::ToggleFullscreen | Action::Kill | Action::Reload => {}
    }
}

// ---------------------------------------------------------------------------
// Color picking
// ---------------------------------------------------------------------------

/// The 16 standard colors offered as quick picks (classic 16-color palette).
const STANDARD_COLORS: [(&str, &str); 16] = [
    ("Black", "#000000"),
    ("Navy", "#000080"),
    ("Green", "#008000"),
    ("Teal", "#008080"),
    ("Maroon", "#800000"),
    ("Purple", "#800080"),
    ("Olive", "#808000"),
    ("Silver", "#c0c0c0"),
    ("Gray", "#808080"),
    ("Blue", "#0000ff"),
    ("Lime", "#00ff00"),
    ("Aqua", "#00ffff"),
    ("Red", "#ff0000"),
    ("Fuchsia", "#ff00ff"),
    ("Yellow", "#ffff00"),
    ("White", "#ffffff"),
];

fn hex_to_rgb(hex: &str) -> Option<[u8; 3]> {
    let hex = hex.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn rgb_to_hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

/// A color picker: the 16 standard swatches plus an RGB row. `value` is
/// `None` for "not configured"; with `allow_unset` the user can clear it
/// again. Returns `true` when the value changed.
fn color_editor(ui: &mut egui::Ui, value: &mut Option<String>, allow_unset: bool) -> bool {
    let mut changed = false;
    let current = value.as_deref().and_then(hex_to_rgb).unwrap_or([0, 0, 0]);

    ui.horizontal(|ui| {
        // Preview of the stored value.
        if let Some(hex) = value.as_deref() {
            let rgb = hex_to_rgb(hex).unwrap_or([0, 0, 0]);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 16.0), egui::Sense::hover());
            ui.painter_at(rect).rect_filled(
                rect,
                egui::CornerRadius::same(2),
                egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
            );
            ui.monospace(hex);
        } else if allow_unset {
            ui.label(egui::RichText::new("(WM default)").italics());
        }
        if allow_unset
            && value.is_some()
            && ui
                .button("unset")
                .on_hover_text("Remove the configured color and fall back to the WM default")
                .clicked()
        {
            *value = None;
            changed = true;
        }
    });

    ui.horizontal_wrapped(|ui| {
        for (name, hex) in STANDARD_COLORS {
            let rgb = hex_to_rgb(hex).unwrap_or([0, 0, 0]);
            let response = ui.add_sized(
                egui::vec2(20.0, 16.0),
                egui::Button::new("")
                    .fill(egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]))
                    .frame(false),
            );
            if response.on_hover_text(format!("{name} ({hex})")).clicked()
                && value.as_deref() != Some(hex)
            {
                *value = Some(hex.to_string());
                changed = true;
            }
        }
    });

    let mut rgb = current;
    let mut rgb_changed = false;
    ui.horizontal(|ui| {
        ui.label("R");
        rgb_changed |= ui
            .add(egui::DragValue::new(&mut rgb[0]).range(0..=255))
            .changed();
        ui.label("G");
        rgb_changed |= ui
            .add(egui::DragValue::new(&mut rgb[1]).range(0..=255))
            .changed();
        ui.label("B");
        rgb_changed |= ui
            .add(egui::DragValue::new(&mut rgb[2]).range(0..=255))
            .changed();
    });
    if rgb_changed {
        let hex = rgb_to_hex(rgb);
        if value.as_deref() != Some(hex.as_str()) {
            *value = Some(hex);
            changed = true;
        }
    }

    changed
}

/// [`color_editor`] for a required string field (no unset option).
fn edit_string_color(ui: &mut egui::Ui, value: &mut String) -> bool {
    let mut option = Some(value.clone());
    let changed = color_editor(ui, &mut option, false);
    if changed && let Some(hex) = option {
        *value = hex;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("i3neu-gui-app-{name}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        path
    }

    fn test_app(config: Config) -> I3neuGuiApp {
        I3neuGuiApp {
            style: GuiStyle::default(),
            tab: Tab::Shortcuts,
            config,
            config_path: PathBuf::from("config.toml"),
            backup_path: PathBuf::from("config.toml.bak"),
            status: None,
            appearance_ui: AppearanceUiState::default(),
        }
    }

    #[test]
    fn rendering_does_not_create_optional_sections_or_defaults() {
        let mut app = test_app(Config::default());
        let context = egui::Context::default();

        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            app.render_shortcuts_page(ui);
            app.render_appearance_page(ui);
            app.render_bar_page(ui);
        });
        output.textures_delta.clear();

        assert!(app.config.appearance.is_none());
        assert!(app.config.bar.is_none());
        assert!(app.config.monitors.is_none());
        assert!(app.config.power.is_none());
    }

    #[test]
    fn rendering_does_not_clamp_existing_invalid_values() {
        let config = Config {
            bar: Some(BarConfig {
                height: 0,
                ..BarConfig::default()
            }),
            keybindings: vec![Keybinding {
                keys: "Mod4+1".to_string(),
                action: Action::Workspace { number: 0 },
            }],
            ..Config::default()
        };
        let original = config.clone();
        let mut app = test_app(config);
        let context = egui::Context::default();

        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            app.render_shortcuts_page(ui);
            app.render_bar_page(ui);
        });
        output.textures_delta.clear();

        assert_eq!(app.config, original);
    }

    #[test]
    fn editable_values_mutate_the_actual_config() {
        let mut app = test_app(i3neu_config::fallback::default_config());

        app.set_terminal_command("kitty".to_string());
        app.set_layout_split(SplitMode::Stacked);
        app.set_movement_axes(MovementAxes::Swapped);
        app.set_appearance_color(
            AppearanceColorField::FocusBorder,
            Some("#010203".to_string()),
        );
        app.set_cursor_image("/tmp/cursor.png".to_string());
        app.set_bar_config(BarConfig {
            enabled: false,
            height: 37,
            ..BarConfig::default()
        });
        app.config.keybindings[0].keys = "Mod4+Shift+F12".to_string();
        app.config.keybindings[0].action = Action::Workspace { number: 4 };

        assert_eq!(app.config.terminal.command, "kitty");
        assert_eq!(app.config.layout.split, SplitMode::Stacked);
        assert_eq!(app.config.layout.movement_axes, MovementAxes::Swapped);
        let appearance = app.config.appearance.as_ref().expect("appearance edited");
        assert_eq!(appearance.focus_border_color.as_deref(), Some("#010203"));
        assert_eq!(appearance.cursor_image.as_deref(), Some("/tmp/cursor.png"));
        let bar = app.config.bar.as_ref().expect("bar edited");
        assert!(!bar.enabled);
        assert_eq!(bar.height, 37);
        assert_eq!(app.config.keybindings[0].keys, "Mod4+Shift+F12");
        assert_eq!(
            app.config.keybindings[0].action,
            Action::Workspace { number: 4 }
        );
    }

    #[test]
    fn edited_values_survive_save_and_toml_parse() {
        let dir = temp_dir("mutation-save");
        let path = dir.join("config.toml");
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.config_path = path.clone();
        app.backup_path = backup_path(&path);

        app.set_terminal_command("foot".to_string());
        app.set_layout_split(SplitMode::Stacked);
        app.set_appearance_color(
            AppearanceColorField::Background,
            Some("#abcdef".to_string()),
        );
        app.set_cursor_image("/tmp/cursor.png".to_string());
        app.config.keybindings[0].action = Action::Spawn {
            command: "foot".to_string(),
        };

        save_config(&app.config, &path, Some(&app.backup_path)).expect("save edited config");
        let text = std::fs::read_to_string(&path).expect("read saved config");
        let parsed = Config::from_toml_str(&text).expect("parse saved config");

        assert_eq!(parsed, app.config);
        assert_eq!(parsed.terminal.command, "foot");
        assert_eq!(parsed.layout.split, SplitMode::Stacked);
        assert_eq!(
            parsed
                .appearance
                .as_ref()
                .and_then(|appearance| appearance.background_color.clone()),
            Some("#abcdef".to_string())
        );

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn invalid_edit_shows_a_clear_save_error() {
        let dir = temp_dir("invalid-status");
        let path = dir.join("config.toml");
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.config_path = path.clone();
        app.backup_path = backup_path(&path);
        app.set_terminal_command("   ".to_string());

        app.save_and_reload(false);

        let status = app.status.as_ref().expect("a status message");
        assert!(matches!(status.kind, StatusKind::Error));
        assert!(status.text.contains("Cannot save"));
        assert!(status.text.contains("invalid configuration"));
        assert!(status.text.contains("terminal"));
        assert!(!path.exists(), "invalid config must not be written");

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn changing_action_type_preserves_compatible_payloads() {
        let previous = Action::Spawn {
            command: "alacritty".to_string(),
        };
        assert_eq!(
            action_for_type(ActionType::Exec, &previous),
            Action::Exec {
                command: "alacritty".to_string()
            }
        );
        assert_eq!(
            action_for_type(ActionType::Focus, &previous),
            Action::Focus {
                direction: Direction::Left
            }
        );
        assert_eq!(
            action_for_type(ActionType::Workspace, &previous),
            Action::Workspace { number: 1 }
        );
    }

    #[test]
    fn unsupported_monitor_and_power_controls_are_not_exposed() {
        let labels = SidebarCategory::all()
            .into_iter()
            .map(|c| c.label.to_string())
            .collect::<Vec<_>>();
        assert!(!labels.iter().any(|label| label.contains("Monitor")));
        assert!(!labels.iter().any(|label| label.contains("Power")));
    }

    #[test]
    fn hex_rgb_helpers_roundtrip() {
        assert_eq!(hex_to_rgb("#78a9ff"), Some([0x78, 0xa9, 0xff]));
        assert_eq!(hex_to_rgb("#000000"), Some([0, 0, 0]));
        assert_eq!(hex_to_rgb("ffffff"), None);
        assert_eq!(hex_to_rgb("#12345"), None);
        assert_eq!(hex_to_rgb("#gggggg"), None);
        assert_eq!(rgb_to_hex([0x78, 0xa9, 0xff]), "#78a9ff".to_string());
        assert_eq!(rgb_to_hex([0, 0, 0]), "#000000".to_string());
        for (name, hex) in STANDARD_COLORS {
            let rgb = hex_to_rgb(hex).unwrap_or_else(|| panic!("{name} must be valid hex"));
            assert_eq!(rgb_to_hex(rgb), hex);
        }
    }

    #[test]
    fn color_editor_rendering_does_not_mutate_the_value() {
        let mut value = Some("#78a9ff".to_string());
        let context = egui::Context::default();

        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            let changed = color_editor(ui, &mut value, true);
            assert!(!changed, "rendering must not report a change");
        });
        output.textures_delta.clear();

        assert_eq!(value, Some("#78a9ff".to_string()));
    }
}
