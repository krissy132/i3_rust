//! `I3neuGuiApp` — the main egui application.
//!
//! The app holds an in-memory `Config`, renders one of several pages
//! (shortcuts, appearance, monitors, power, bar, about), and persists changes
//! to disk with an optional IPC reload to the running WM.
//!
//! Every user action goes through `ConfigBridge`, so errors are shown in the
//! UI instead of panicking.

use std::path::PathBuf;

use eframe::egui;
use i3neu_config::Config;

use crate::config_bridge::{
    backup_path, default_config_path, reload_wm, save_config, ConfigBridgeError,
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
    Monitors,
    Power,
    Bar,
    About,
}

impl Tab {
    fn label(&self) -> &'static str {
        match self {
            Tab::Shortcuts => "⌨ Shortcuts",
            Tab::Appearance => "🎨 Appearance",
            Tab::Monitors => "🖥 Monitors",
            Tab::Power => "🔋 Power",
            Tab::Bar => "📊 Bar",
            Tab::About => "ℹ About",
        }
    }

    fn all() -> Vec<Self> {
        vec![
            Tab::Shortcuts,
            Tab::Appearance,
            Tab::Monitors,
            Tab::Power,
            Tab::Bar,
            Tab::About,
        ]
    }
}

// ---------------------------------------------------------------------------
// Main app
// ---------------------------------------------------------------------------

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
}

impl I3neuGuiApp {
    /// Create a new app, loading the config from disk (or defaults).
    pub fn new() -> Self {
        let style = GuiStyle::default();

        let config_path = default_config_path()
            .unwrap_or_else(|| PathBuf::from("config.toml"));
        let backup_path = backup_path(&config_path);

        // Load with fallback: user config → backup → built-in default.
        let (config, _report) =
            i3neu_config::fallback::load_with_fallback(&config_path, Some(&backup_path));

        Self {
            style,
            tab: Tab::Shortcuts,
            config,
            config_path,
            backup_path,
            status: None,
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
                            self.set_status(
                                StatusKind::Info,
                                "Saved (no WM running to reload)",
                            );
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
            Err(ConfigBridgeError::Read(e)) => {
                self.set_status(StatusKind::Error, format!("Read failed: {e}"));
            }
            Err(ConfigBridgeError::Parse(e)) => {
                self.set_status(StatusKind::Error, format!("Invalid config: {e}"));
            }
            Err(ConfigBridgeError::Write(e)) => {
                self.set_status(StatusKind::Error, format!("Write failed: {e}"));
            }
            Err(ConfigBridgeError::Ipc(e)) => {
                self.set_status(StatusKind::Error, format!("IPC error: {e}"));
            }
            Err(ConfigBridgeError::WmNotRunning) => {
                self.set_status(StatusKind::Info, "Saved (no WM running)");
            }
        }
    }
}

impl eframe::App for I3neuGuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx();

        // Apply our custom style.
        self.style.apply_to_ctx(ctx);

        // Top menu bar.
        ui.horizontal(|ui| {
            if ui.button("💾 Save").clicked() {
                self.save_and_reload(true);
            }
            if ui.button("💾 Save (no reload)").clicked() {
                self.save_and_reload(false);
            }
            ui.separator();
            egui::widgets::global_theme_preference_buttons(ui);
            ui.separator();
            ui.label("Tabs:");
            for tab in Tab::all() {
                if ui.selectable_label(self.tab == tab, tab.label()).clicked() {
                    self.tab = tab;
                }
            }
        });

        ui.separator();

        // Sidebar (left column) + main content (right column).
        ui.columns(2, |columns| {
            let (left, right) = columns.split_at_mut(1);
            let sidebar = &mut left[0];
            let main = &mut right[0];

            // Sidebar tabs.
            sidebar.heading("i3neu");
            sidebar.separator();
            for tab in Tab::all() {
                let selected = self.tab == tab;
                if sidebar.selectable_label(selected, tab.label()).clicked() {
                    self.tab = tab;
                }
            }

            sidebar.separator();
            sidebar.add_space(16.0);

            // Status message at bottom of sidebar.
            if let Some(status) = &self.status {
                let color = match status.kind {
                    StatusKind::Success => self.style.success,
                    StatusKind::Error => self.style.error,
                    StatusKind::Info => self.style.text_muted,
                };
                sidebar.colored_label(color, &status.text);
            }

            // Main content.
            main.heading(match self.tab {
                Tab::Shortcuts => "Keyboard Shortcuts",
                Tab::Appearance => "Appearance",
                Tab::Monitors => "Monitors",
                Tab::Power => "Power / Energy",
                Tab::Bar => "Status Bar",
                Tab::About => "About",
            });
            main.separator();

            match self.tab {
                Tab::Shortcuts => self.render_shortcuts_page(main),
                Tab::Appearance => self.render_appearance_page(main),
                Tab::Monitors => self.render_monitors_page(main),
                Tab::Power => self.render_power_page(main),
                Tab::Bar => self.render_bar_page(main),
                Tab::About => self.render_about_page(main),
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Page: Shortcuts
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_shortcuts_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Each line is a key combination and the action it triggers. \
             Edit the keys string or action, then save.",
        );
        ui.separator();

        let num_bindings = self.config.keybindings.len();
        for i in 0..num_bindings {
            let binding = &self.config.keybindings[i];

            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("{i}:"));
                    ui.monospace(&binding.keys);
                    ui.label("→");
                    ui.label(format!("{}", action_label(&binding.action)));
                });
            });
        }

        ui.separator();
        ui.label("Add a new keybinding:");
        ui.horizontal(|ui| {
            let mut new_keys = String::new();
            ui.text_edit_singleline(&mut new_keys);
            ui.label("→");
            
            let mut new_command = String::new();
            ui.text_edit_singleline(&mut new_command);
            
            if ui.button("➕ Add").clicked() {
                if !new_keys.is_empty() && !new_command.is_empty() {
                    self.config.keybindings.push(i3neu_config::Keybinding {
                        keys: new_keys,
                        action: i3neu_config::Action::Spawn {
                            command: new_command,
                        },
                    });
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Page: Appearance
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_appearance_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Colors for window borders, background, and optional images for \
             the desktop background and mouse cursor.",
        );
        ui.separator();

        let appearance = self.config.appearance.get_or_insert_with(Default::default);

        egui::Grid::new("appearance_grid")
            .num_columns(2)
            .spacing([20.0, 8.0])
            .show(ui, |ui| {
                // Focus border color.
                ui.label("Focused window border (hex):");
                let mut fb = appearance.focus_border_color.clone().unwrap_or_default();
                if ui.text_edit_singleline(&mut fb).changed() {
                    appearance.focus_border_color = if fb.is_empty() {
                        None
                    } else {
                        Some(fb)
                    };
                }
                ui.end_row();

                // Unfocused border color.
                ui.label("Unfocused window border (hex):");
                let mut ub = appearance
                    .unfocused_border_color
                    .clone()
                    .unwrap_or_default();
                if ui.text_edit_singleline(&mut ub).changed() {
                    appearance.unfocused_border_color = if ub.is_empty() {
                        None
                    } else {
                        Some(ub)
                    };
                }
                ui.end_row();

                // Background color.
                ui.label("Root background color (hex):");
                let mut bc = appearance.background_color.clone().unwrap_or_default();
                if ui.text_edit_singleline(&mut bc).changed() {
                    appearance.background_color = if bc.is_empty() {
                        None
                    } else {
                        Some(bc)
                    };
                }
                ui.end_row();

                // Background image.
                ui.label("Background image (PNG path):");
                let mut bg_img = appearance.background_image.clone().unwrap_or_default();
                if ui.text_edit_singleline(&mut bg_img).changed() {
                    appearance.background_image = if bg_img.is_empty() {
                        None
                    } else {
                        Some(bg_img.clone())
                    };
                }
                ui.end_row();

                // Cursor image.
                ui.label("Cursor image (PNG path):");
                let mut cur_img = appearance.cursor_image.clone().unwrap_or_default();
                if ui.text_edit_singleline(&mut cur_img).changed() {
                    appearance.cursor_image = if cur_img.is_empty() {
                        None
                    } else {
                        Some(cur_img.clone())
                    };
                }
                ui.end_row();
            });

        ui.separator();
        ui.label("Layout:");
        egui::ComboBox::new("split_mode", "Split mode")
            .selected_text(match self.config.layout.split {
                i3neu_config::SplitMode::SideBySide => "Side by side (horizontal)",
                i3neu_config::SplitMode::Stacked => "Stacked (vertical)",
            })
            .show_ui(ui, |ui| {
                if ui.selectable_label(
                    matches!(self.config.layout.split, i3neu_config::SplitMode::SideBySide),
                    "Side by side (windows next to each other)",
                )
                .clicked()
                {
                    self.config.layout.split = i3neu_config::SplitMode::SideBySide;
                }
                if ui.selectable_label(
                    matches!(self.config.layout.split, i3neu_config::SplitMode::Stacked),
                    "Stacked (windows above each other)",
                )
                .clicked()
                {
                    self.config.layout.split = i3neu_config::SplitMode::Stacked;
                }
            });
    }
}

// ---------------------------------------------------------------------------
// Page: Monitors
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_monitors_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Configure connected screens. The primary monitor gets workspace 1.",
        );
        ui.separator();

        let monitors = self.config.monitors.get_or_insert_with(Vec::new);
        let mut to_remove: Option<usize> = None;

        for i in 0..monitors.len() {
            let monitor = &mut monitors[i];

            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("Monitor {i}:"));
                    if ui.button("🗑").clicked() {
                        to_remove = Some(i);
                    }
                });

                egui::Grid::new(format!("monitor_grid_{i}"))
                    .num_columns(2)
                    .spacing([20.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Name (e.g. DP-1):");
                        ui.text_edit_singleline(&mut monitor.name);
                        ui.end_row();

                        ui.label("Primary:");
                        ui.checkbox(&mut monitor.primary.unwrap_or(false), "");
                        ui.end_row();

                        ui.label("X position:");
                        ui.add(egui::DragValue::new(monitor.x.get_or_insert(0)));
                        ui.end_row();

                        ui.label("Y position:");
                        ui.add(egui::DragValue::new(monitor.y.get_or_insert(0)));
                        ui.end_row();

                        ui.label("Scale:");
                        ui.add(
                            egui::DragValue::new(monitor.scale.get_or_insert(1.0))
                                .range(0.1..=4.0),
                        );
                        ui.end_row();
                    });
            });
        }

        if let Some(i) = to_remove {
            monitors.remove(i);
        }

        ui.separator();
        if ui.button("➕ Add monitor").clicked() {
            monitors.push(i3neu_config::model::Monitor {
                name: "".to_string(),
                primary: None,
                x: None,
                y: None,
                scale: None,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Page: Power
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_power_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Display power management (DPMS) and idle timeouts.",
        );
        ui.separator();

        let power = self.config.power.get_or_insert_with(Default::default);

        egui::Grid::new("power_grid")
            .num_columns(2)
            .spacing([20.0, 8.0])
            .show(ui, |ui| {
                ui.label("DPMS enabled:");
                ui.checkbox(&mut power.dpms.unwrap_or(true), "");
                ui.end_row();

                ui.label("Standby after (seconds):");
                ui.add(
                    egui::DragValue::new(power.standby_after.get_or_insert(300)).range(0..=86400),
                );
                ui.end_row();

                ui.label("Suspend after (seconds):");
                ui.add(
                    egui::DragValue::new(power.suspend_after.get_or_insert(600)).range(0..=86400),
                );
                ui.end_row();

                ui.label("Off after (seconds):");
                ui.add(
                    egui::DragValue::new(power.off_after.get_or_insert(900)).range(0..=86400),
                );
                ui.end_row();
            });
    }
}

// ---------------------------------------------------------------------------
// Page: Bar
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_bar_page(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Configure the top/bottom bar (position, height, colors, modules).",
        );
        ui.separator();

        let bar = self.config.bar.get_or_insert_with(Default::default);

        egui::Grid::new("bar_grid")
            .num_columns(2)
            .spacing([20.0, 8.0])
            .show(ui, |ui| {
                ui.label("Enabled:");
                ui.checkbox(&mut bar.enabled, "");
                ui.end_row();

                ui.label("Position:");
                egui::ComboBox::new("bar_position", "")
                    .selected_text(&bar.position)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(bar.position == "top", "Top").clicked() {
                            bar.position = "top".to_string();
                        }
                        if ui.selectable_label(bar.position == "bottom", "Bottom").clicked() {
                            bar.position = "bottom".to_string();
                        }
                    });
                ui.end_row();

                ui.label("Height (px):");
                ui.add(egui::DragValue::new(&mut bar.height).range(1..=1024));
                ui.end_row();

                ui.label("Background (hex):");
                let mut bg = bar.background.clone();
                if ui.text_edit_singleline(&mut bg).changed() {
                    bar.background = bg;
                }
                ui.end_row();

                ui.label("Foreground (text) (hex):");
                let mut fg = bar.foreground.clone();
                if ui.text_edit_singleline(&mut fg).changed() {
                    bar.foreground = fg;
                }
                ui.end_row();

                ui.label("Accent (hex):");
                let mut acc = bar.accent.clone();
                if ui.text_edit_singleline(&mut acc).changed() {
                    bar.accent = acc;
                }
                ui.end_row();
            });

        ui.separator();
        ui.label("Modules:");
        for module in &mut bar.modules {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut module.enabled, &module.name);
                    ui.label(format!("({} keys)", module.config.len()));
                });
            });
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
        ui.hyperlink("https://github.com/krissy132/i3_rust");
    }
}

/// Render a short label for an action (used in the shortcuts list).
fn action_label(action: &i3neu_config::Action) -> String {
    match action {
        i3neu_config::Action::Spawn { command } => format!("spawn '{command}'"),
        i3neu_config::Action::Exec { command } => format!("exec '{command}'"),
        i3neu_config::Action::Focus { direction } => format!("focus {direction:?}"),
        i3neu_config::Action::Move { direction } => format!("move {direction:?}"),
        i3neu_config::Action::Resize { direction } => format!("resize {direction:?}"),
        i3neu_config::Action::Workspace { number } => format!("workspace {number}"),
        i3neu_config::Action::MoveToWorkspace { number } => {
            format!("move to workspace {number}")
        }
        i3neu_config::Action::ToggleFloat => "toggle float".to_string(),
        i3neu_config::Action::ToggleFullscreen => "toggle fullscreen".to_string(),
        i3neu_config::Action::Kill => "kill".to_string(),
        i3neu_config::Action::Reload => "reload".to_string(),
    }
}
