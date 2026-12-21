//! `I3neuGuiApp` — the main egui application.
//!
//! The frontend follows the Plasma System Settings design documented in
//! `GUI_REVERSE_ENGINEERING.md`: a fixed-width Breeze sidebar with search and
//! hamburger menu (§5), a `CustomTitle`-style content header (§6.1), a plain
//! scrollable page area (§6.2) and a bottom button bar with Apply/Reset/Help
//! (§6.3). All design tokens and colors live in [`crate::style`].
//!
//! The app holds an in-memory `Config`, renders one of several pages
//! (shortcuts, appearance, bar, monitors, about), and persists changes to disk
//! with an optional IPC reload to the running WM.
//!
//! Every user action goes through [`ConfigBridge`], so errors are shown in the
//! UI instead of panicking.

use std::collections::HashSet;
use std::path::PathBuf;

use eframe::egui;
use i3neu_config::model::{AppearanceConfig, BarConfig, BarModuleConfig, MirrorMode, Monitor};
use i3neu_config::{Action, Config, Direction, Keybinding, MovementAxes, SplitMode};

use crate::config_bridge::{
    ConfigBridgeError, backup_path, default_config_path, reload_wm, save_config,
};
use crate::style::{
    BADGE_SIZE, BOTTOM_BAR_HEIGHT, CORNER_RADIUS, FADE_SECONDS, GRID_UNIT, GuiStyle, HEADER_HEIGHT,
    ICON_ENORMOUS, ICON_MEDIUM, ICON_SMALL, LARGE_SPACING, MEDIUM_SPACING, ROW_HEIGHT,
    SIDEBAR_WIDTH, SMALL_SPACING, TITLE_LEFT_MARGIN,
};

// ---------------------------------------------------------------------------
// Status message
// ---------------------------------------------------------------------------

/// A transient status message shown in the bottom button bar.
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
// Pages
// ---------------------------------------------------------------------------

/// Which configuration page is currently open. `None` means no page is
/// loaded yet — the content area then shows the intro placeholder (§5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Shortcuts,
    Appearance,
    Bar,
    Monitors,
    About,
}

/// Sidebar section headings, in display order (alphabetical, like the KDE
/// category sections — `Kirigami.ListSectionHeader`).
const SECTIONS: [&str; 4] = ["APPEARANCE", "KEYBOARD", "SYSTEM", "WORKSPACE"];

impl Tab {
    const ALL: [Self; 5] = [
        Self::Shortcuts,
        Self::Appearance,
        Self::Bar,
        Self::Monitors,
        Self::About,
    ];

    /// Title shown in the content header and as the sidebar row label.
    fn label(self) -> &'static str {
        match self {
            Self::Shortcuts => "Keyboard Shortcuts",
            Self::Appearance => "Appearance & Style",
            Self::Bar => "Status Bar",
            Self::Monitors => "Monitors",
            Self::About => "About",
        }
    }

    /// Sidebar row icon (`Kirigami.IconTitleSubtitle` leading icon).
    fn icon(self) -> &'static str {
        match self {
            Self::Shortcuts => "⌨",
            Self::Appearance => "🎨",
            Self::Bar => "📊",
            Self::Monitors => "🖥️",
            Self::About => "ℹ",
        }
    }

    /// Section heading this page is grouped under.
    fn section(self) -> &'static str {
        match self {
            Self::Appearance => "APPEARANCE",
            Self::Shortcuts => "KEYBOARD",
            Self::About => "SYSTEM",
            Self::Bar | Self::Monitors => "WORKSPACE",
        }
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

/// Ephemeral UI state for the Bar page (not persisted to config).
#[derive(Default)]
struct BarUiState {
    /// Whether the standard-color list is open for the bar background color.
    show_background_colors: bool,
    /// Whether the standard-color list is open for the bar foreground color.
    show_foreground_colors: bool,
    /// Whether the standard-color list is open for the bar accent color.
    show_accent_colors: bool,
}

/// Ephemeral UI state for the Monitors page (not persisted to config).
#[derive(Default)]
struct MonitorUiState {
    /// Index of the monitor currently being dragged on the canvas, if any.
    dragging: Option<usize>,
    /// Offset from the monitor's top-left corner where the grab started.
    drag_offset: egui::Vec2,
}

/// The GUI application state.
pub struct I3neuGuiApp {
    /// Palette of the currently active theme (resolved every frame, so the
    /// custom drawing and the egui widgets never disagree).
    style: GuiStyle,
    /// Currently open page (`None` → intro placeholder).
    tab: Option<Tab>,
    /// The page the user requested but did not switch to yet, because the
    /// current page has unsaved changes (§1.3). `None` when the dialog is
    /// closed.
    pending_tab: Option<Tab>,
    /// In-memory config being edited.
    config: Config,
    /// The config as of the last successful load/save — the baseline for
    /// "unsaved changes" (the `needsSave` state of §6.3).
    saved_config: Config,
    /// Pages the user has modified since the last save; drives the warning
    /// badges shown when "Highlight changes" is enabled.
    dirty_pages: HashSet<Tab>,
    /// Path to the config file on disk.
    config_path: PathBuf,
    /// Path to the backup file.
    backup_path: PathBuf,
    /// Last status message shown to the user (error or success).
    status: Option<StatusMessage>,
    /// Sidebar search query (§5.3). Non-empty → search mode.
    search_query: String,
    /// Hamburger toggle "Highlight changes" (§5.6): shows the warning badge
    /// on pages with unsaved changes.
    highlight_changes: bool,
    /// Opacity of the "no search results" placeholder (200 ms fade, §5.3).
    placeholder_alpha: f32,
    /// Ephemeral UI state for the Appearance page.
    appearance_ui: AppearanceUiState,
    /// Ephemeral UI state for the Monitors page.
    monitor_ui: MonitorUiState,
    /// Ephemeral UI state for the Bar page.
    bar_ui: BarUiState,
    /// Index of the bar module currently being dragged for reordering (`None` when idle).
    bar_dragged_module: Option<usize>,
    /// Pixel offset of the dragged module from its original position (for the follow-the-mouse animation).
    bar_drag_offset: egui::Vec2,
    /// Cached system information for the About page.
    system: sysinfo::System,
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

        let saved_config = config.clone();
        let mut system = sysinfo::System::new();
        system.refresh_all();
        Self {
            style,
            tab: None,
            pending_tab: None,
            config,
            saved_config,
            dirty_pages: HashSet::new(),
            config_path,
            backup_path,
            status,
            search_query: String::new(),
            highlight_changes: true,
            placeholder_alpha: 0.0,
            appearance_ui: AppearanceUiState::default(),
            monitor_ui: MonitorUiState::default(),
            bar_ui: BarUiState::default(),
            bar_dragged_module: None,
            bar_drag_offset: egui::Vec2::ZERO,
            system,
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
                // The save succeeded: this config is now the baseline for
                // "unsaved changes", and no page is dirty anymore.
                self.saved_config = self.config.clone();
                self.dirty_pages.clear();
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

    /// Discard all unsaved changes (the `Reset` button of the bottom bar,
    /// §6.3: "reset all current changes to the previous values").
    fn revert_changes(&mut self) {
        self.config = self.saved_config.clone();
        self.dirty_pages.clear();
        self.set_status(StatusKind::Info, "Changes discarded");
    }

    /// Select a page (sidebar row, hamburger entry, Help). If the current
    /// page has unsaved changes, the switch is deferred and the
    /// "Änderungen verwerfen?" dialog (§1.3) is shown instead.
    fn select_tab(&mut self, tab: Tab) {
        // While the dialog is open, ignore further requests.
        if self.pending_tab.is_some() {
            return;
        }
        // Already on that page: nothing to do.
        if self.tab == Some(tab) {
            return;
        }
        if self.tab.is_some() && self.config != self.saved_config {
            // The current page has unsaved changes: ask first.
            self.pending_tab = Some(tab);
            return;
        }
        self.tab = Some(tab);
    }

    /// Answer the dialog with "Anwenden": accept the unsaved changes
    /// (save) and switch to the requested page.
    fn apply_pending_tab(&mut self, tab: Tab) {
        self.pending_tab = None;
        self.save_and_reload(true);
        self.tab = Some(tab);
    }

    /// Answer the dialog with "Verwerfen": discard the unsaved changes and
    /// switch to the requested page.
    fn discard_pending_tab(&mut self, tab: Tab) {
        self.revert_changes();
        self.pending_tab = None;
        self.tab = Some(tab);
    }

    /// Answer the dialog with "Abbrechen": keep the current page.
    fn cancel_pending_tab(&mut self) {
        self.pending_tab = None;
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

    /// Set a bar color field. `None` resets to the built-in default color.
    fn set_bar_color(&mut self, field: BarColorField, value: Option<String>) {
        let bar = self.config.bar.get_or_insert_with(BarConfig::default);
        let target = match field {
            BarColorField::Background => &mut bar.background,
            BarColorField::Foreground => &mut bar.foreground,
            BarColorField::Accent => &mut bar.accent,
        };
        *target = value.unwrap_or_else(|| match field {
            BarColorField::Background => BarConfig::default().background,
            BarColorField::Foreground => BarConfig::default().foreground,
            BarColorField::Accent => BarConfig::default().accent,
        });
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
        self.config
            .keybindings
            .push(Keybinding::new(String::new(), Action::Kill));
    }

    fn remove_keybinding(&mut self, index: usize) {
        if index < self.config.keybindings.len() {
            self.config.keybindings.remove(index);
        }
    }
}

// ---------------------------------------------------------------------------
// Top-level layout
// ---------------------------------------------------------------------------

impl eframe::App for I3neuGuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render(ui);
    }
}

impl I3neuGuiApp {
    /// The full window layout. Split out of [`eframe::App::ui`] so the tests
    /// can run the whole frontend headlessly.
    fn render(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx();

        // Install the Breeze styles for both themes; the palette used for the
        // app's own drawing follows the active theme, so widgets and custom
        // painting never disagree (§4).
        GuiStyle::install(ctx);
        self.style = GuiStyle::for_theme(ctx.theme());
        let palette = self.style.clone();

        // Screen resolution of the monitor the GUI runs on (Monitors page).
        let pp = ctx.pixels_per_point();
        let screen_size_px = ctx
            .input(|i| i.viewport().monitor_size)
            .map(|size| egui::vec2(size.x * pp, size.y * pp))
            .unwrap_or_else(|| egui::vec2(1920.0, 1080.0));

        // Sidebar search (§5.3): a non-empty query switches to the flat hit
        // list; zero hits show the centered placeholder with a 200 ms fade.
        let query = self.search_query.trim().to_lowercase();
        let search_mode = !query.is_empty();
        let visible: Vec<Tab> = if search_mode {
            Tab::ALL
                .iter()
                .copied()
                .filter(|tab| tab.label().to_lowercase().contains(&query))
                .collect()
        } else {
            Tab::ALL.to_vec()
        };
        self.update_placeholder_alpha(ctx, search_mode && visible.is_empty());

        // Sidebar: fixed 270 px width (§5.2), window-color background.
        let sidebar_width = SIDEBAR_WIDTH.min(ui.available_width() * 0.5);
        egui::Panel::left("sidebar")
            .resizable(false)
            .default_size(sidebar_width)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.background)
                    .inner_margin(egui::Margin::ZERO),
            )
            .show(ui, |ui| {
                self.render_sidebar_header(ui, &palette);
                self.render_sidebar_body(ui, &palette, &visible, search_mode);

                // The separator between sidebar and content (`Main.qml`, §5.1):
                // a short segment continuing the line through the header area
                // (topMargin = largeSpacing, height = headerHeight − 2 ×
                // largeSpacing), then the main line starting right below the
                // header and running to the window bottom.
                let right_x = ui.max_rect().right() - 0.5;
                let bottom_y = ui.max_rect().bottom();
                let stroke = egui::Stroke::new(1.0, palette.separator);
                ui.painter().line_segment(
                    [
                        egui::pos2(right_x, LARGE_SPACING),
                        egui::pos2(right_x, HEADER_HEIGHT - LARGE_SPACING),
                    ],
                    stroke,
                );
                ui.painter().line_segment(
                    [
                        // `topMargin = headerHeight − round(1px × dpr) / dpr`
                        egui::pos2(right_x, HEADER_HEIGHT - 1.0),
                        egui::pos2(right_x, bottom_y),
                    ],
                    stroke,
                );
            });

        match self.tab {
            None => {
                // No page loaded: the intro placeholder replaces the whole
                // content area (§2/§5.7).
                render_intro_page(ui, &palette);
            }
            Some(tab) => {
                // The bottom button bar is shown first so the scrollable
                // content gets the space between header and bar (§6.3).
                egui::Panel::bottom("action_bar")
                    .default_size(BOTTOM_BAR_HEIGHT)
                    .show_separator_line(false)
                    .frame(
                        egui::Frame::new()
                            .fill(palette.background)
                            .inner_margin(egui::Margin::ZERO),
                    )
                    .show(ui, |ui| self.render_action_bar(ui, &palette));

                render_content_header(ui, &palette, tab);
                self.render_content_body(ui, tab, screen_size_px);
            }
        }

        // The "unsaved changes" dialog (§1.3), if a page switch was
        // requested while the current page had unsaved changes.
        if let Some(tab) = self.pending_tab {
            self.render_unsaved_changes_dialog(ui, tab);
        }
    }
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    /// Sidebar header (§5.3): search field with icon plus the hamburger menu
    /// button, exactly `HEADER_HEIGHT` tall so it aligns with the content
    /// header.
    fn render_sidebar_header(&mut self, ui: &mut egui::Ui, palette: &GuiStyle) {
        let (header_rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), HEADER_HEIGHT),
            egui::Sense::hover(),
        );
        let mut content = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(header_rect.shrink2(egui::vec2(SMALL_SPACING, SMALL_SPACING))),
        );
        content.horizontal(|ui| {
            ui.label(
                egui::RichText::new("🔍")
                    .size(ICON_SMALL)
                    .color(palette.text_muted),
            );
            // Reserve room for the hamburger button and the row spacing.
            let width = (ui.available_width() - 56.0).max(60.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .hint_text("Search")
                    .desired_width(width),
            );
            let menu = ui.menu_button(egui::RichText::new("≡").size(ICON_SMALL), |ui| {
                self.render_hamburger_menu(ui)
            });
            menu.response.on_hover_text("Show menu");
        });
        ui.advance_cursor_after_rect(header_rect);
    }

    /// The hamburger menu (§5.6): the checkable "highlight changes" toggle
    /// plus the about entry. `menu_button` keeps the button pressed while the
    /// menu is open and closes the menu on any click.
    fn render_hamburger_menu(&mut self, ui: &mut egui::Ui) {
        ui.toggle_value(&mut self.highlight_changes, "Highlight changes")
            .on_hover_text("Show a badge on pages that have unsaved changes");
        ui.separator();
        if ui.button("About i3neu").clicked() {
            self.select_tab(Tab::About);
        }
    }

    /// The category list (§5.3/§5.4): section headings with `CategoryItem`
    /// rows in normal mode, a flat hit list in search mode, or the centered
    /// "no results" placeholder.
    fn render_sidebar_body(
        &mut self,
        ui: &mut egui::Ui,
        palette: &GuiStyle,
        visible: &[Tab],
        search_mode: bool,
    ) {
        if search_mode && visible.is_empty() {
            // Centered placeholder, fading in/out over `FADE_SECONDS` (§5.3).
            // Width: `parent.width − 4 × gridUnit` (§5.3).
            let width = (ui.available_width() - 4.0 * GRID_UNIT).max(0.0);
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(width, ui.available_height()),
                egui::Sense::hover(),
            );
            if self.placeholder_alpha > 0.01 {
                let muted = egui::Color32::from_rgba_unmultiplied(
                    palette.text_muted.r(),
                    palette.text_muted.g(),
                    palette.text_muted.b(),
                    (self.placeholder_alpha * 255.0) as u8,
                );
                // `Kirigami.PlaceholderMessage`: icon `edit-none` + text,
                // the group centered in the placeholder rect. The GUI does
                // not load an icon theme, so an edit-style glyph is used.
                let text = "No items matching your search";
                let text_rect = ui
                    .painter()
                    .layout(
                        text.to_owned(),
                        egui::FontId::proportional(13.0),
                        muted,
                        f32::INFINITY,
                    )
                    .rect;
                let icon_size = ICON_SMALL;
                let total_h = icon_size + MEDIUM_SPACING + text_rect.height();
                let center = rect.center();
                ui.painter().text(
                    egui::pos2(center.x, center.y - total_h / 2.0 + icon_size / 2.0),
                    egui::Align2::CENTER_CENTER,
                    "🖊",
                    egui::FontId::proportional(icon_size),
                    muted,
                );
                ui.painter().text(
                    egui::pos2(
                        center.x,
                        center.y + total_h / 2.0 - text_rect.height() / 2.0,
                    ),
                    egui::Align2::CENTER_CENTER,
                    text,
                    egui::FontId::proportional(13.0),
                    muted,
                );
            }
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("sidebar_categories")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if search_mode {
                    // Search mode: flat hit list, no section headings (§5.3).
                    // The rows are dimmed, without hover tint and without a
                    // selection (like the QML `enabled: false` category
                    // rows); the hits themselves stay clickable.
                    for &tab in visible {
                        if self.render_category_row(ui, tab, palette, true) {
                            self.select_tab(tab);
                        }
                    }
                } else {
                    for section in SECTIONS {
                        let rows: Vec<Tab> = visible
                            .iter()
                            .copied()
                            .filter(|tab| tab.section() == section)
                            .collect();
                        if rows.is_empty() {
                            continue;
                        }
                        // Non-clickable section heading
                        // (`Kirigami.ListSectionHeader`).
                        ui.add_space(LARGE_SPACING);
                        ui.horizontal(|ui| {
                            ui.add_space(LARGE_SPACING);
                            ui.label(
                                egui::RichText::new(section)
                                    .size(11.0)
                                    .strong()
                                    .color(palette.text_muted),
                            );
                        });
                        ui.add_space(SMALL_SPACING);
                        for tab in rows {
                            if self.render_category_row(ui, tab, palette, false) {
                                self.select_tab(tab);
                            }
                        }
                    }
                }
                ui.add_space(LARGE_SPACING);
            });
    }

    /// One `CategoryItem` row (§5.5): icon + title, optional warning badge,
    /// selection (Plasma blue) and hover states. Returns `true` when the row
    /// was clicked.
    fn render_category_row(
        &mut self,
        ui: &mut egui::Ui,
        tab: Tab,
        palette: &GuiStyle,
        search_mode: bool,
    ) -> bool {
        let selected = self.tab == Some(tab);
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), ROW_HEIGHT),
            egui::Sense::click(),
        );
        let hovered = response.hovered();
        // In search mode the rows are dimmed (`hoverEnabled: false`,
        // `enabled: false` in the QML) — no hover tint, no selection.
        if !search_mode {
            if selected {
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::ZERO, palette.accent);
            } else if hovered {
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::ZERO, palette.hover);
            }
        }
        let fg = if search_mode {
            palette.text_muted
        } else if selected {
            palette.selection_text
        } else {
            palette.text
        };
        let badge = self.highlight_changes && self.dirty_pages.contains(&tab);
        let mut content = ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(
            rect.min + egui::vec2(LARGE_SPACING, 0.0),
            rect.max - egui::vec2(LARGE_SPACING, 0.0),
        )));
        content.vertical_centered(|ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tab.icon()).size(ICON_SMALL).color(fg));
                ui.label(egui::RichText::new(tab.label()).color(fg));
                if badge {
                    // 8 px warning dot (`Kirigami.Badge`, §5.5).
                    let (badge_rect, _) = ui.allocate_exact_size(
                        egui::vec2(BADGE_SIZE, BADGE_SIZE),
                        egui::Sense::hover(),
                    );
                    ui.painter().circle_filled(
                        badge_rect.center(),
                        BADGE_SIZE / 2.0,
                        palette.warning,
                    );
                }
            });
        });
        response.clicked()
    }

    /// Animates the search placeholder opacity toward its target over
    /// `FADE_SECONDS` (the Kirigami `longDuration` fade, §5.3).
    fn update_placeholder_alpha(&mut self, ctx: &egui::Context, want: bool) {
        let target = if want { 1.0 } else { 0.0 };
        if (self.placeholder_alpha - target).abs() <= f32::EPSILON {
            self.placeholder_alpha = target;
            return;
        }
        let dt = ctx.input(|i| i.raw.predicted_dt);
        let step = dt / FADE_SECONDS;
        self.placeholder_alpha = if target > self.placeholder_alpha {
            (self.placeholder_alpha + step).min(target)
        } else {
            (self.placeholder_alpha - step).max(target)
        };
        ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// Content area
// ---------------------------------------------------------------------------

/// The intro placeholder shown while no page is loaded (§5.7): a 128 px
/// (enormous) icon next to a column with the bold "Plasma" heading and the
/// "System Settings" heading. The group is horizontally centered and its
/// bottom edge is aligned with the vertical center of the available area.
fn render_intro_page(ui: &mut egui::Ui, palette: &GuiStyle) {
    let avail = egui::Rect::from_min_size(ui.cursor().min, ui.available_size());

    // The column (§5.7): [ 32 px (medium) logo icon | bold "Plasma" ],
    // then "System Settings". Its width and height are measured from the
    // real glyphs so the centering stays exact.
    let measure = |text: &str| {
        ui.painter()
            .layout(
                text.to_owned(),
                egui::FontId::proportional(20.0),
                palette.text,
                f32::INFINITY,
            )
            .rect
    };
    let plasma_w = measure("Plasma").width();
    let subtitle_w = measure("System Settings").width();
    let subtitle_h = measure("System Settings").height();
    let column_w = (ICON_MEDIUM + LARGE_SPACING + plasma_w).max(subtitle_w);
    let column_h = ICON_MEDIUM + subtitle_h;
    let group_w = ICON_ENORMOUS + LARGE_SPACING + column_w;
    let group_h = ICON_ENORMOUS.max(column_h);

    // Group rect: bottom edge aligned with the vertical center.
    let group_rect = egui::Rect::from_min_max(
        egui::pos2(avail.center().x - group_w / 2.0, avail.center().y - group_h),
        egui::pos2(avail.center().x + group_w / 2.0, avail.center().y),
    );
    let mut content = ui.new_child(egui::UiBuilder::new().max_rect(group_rect));
    content.vertical_centered(|ui| {
        ui.horizontal(|ui| {
            // Big icon: a 128 px (enormous) box with the glyph centered.
            let (icon_rect, _) = ui.allocate_exact_size(
                egui::vec2(ICON_ENORMOUS, ICON_ENORMOUS),
                egui::Sense::hover(),
            );
            ui.painter().text(
                icon_rect.center(),
                egui::Align2::CENTER_CENTER,
                "⚙",
                egui::FontId::proportional(ICON_ENORMOUS),
                palette.text,
            );
            ui.add_space(LARGE_SPACING);
            // Column, bottom-aligned with the group bottom.
            let column_rect = egui::Rect::from_min_max(
                egui::pos2(
                    icon_rect.right() + LARGE_SPACING,
                    group_rect.bottom() - column_h,
                ),
                egui::pos2(
                    icon_rect.right() + LARGE_SPACING + column_w,
                    group_rect.bottom(),
                ),
            );
            let mut col = ui.new_child(egui::UiBuilder::new().max_rect(column_rect));
            col.with_layout(egui::Layout::top_down(egui::Align::Min), |col| {
                col.horizontal(|col| {
                    // Logo icon: a 32 px (medium) box with the glyph centered.
                    let (logo_rect, _) = col.allocate_exact_size(
                        egui::vec2(ICON_MEDIUM, ICON_MEDIUM),
                        egui::Sense::hover(),
                    );
                    col.painter().text(
                        logo_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "⚙",
                        egui::FontId::proportional(ICON_MEDIUM),
                        palette.text,
                    );
                    col.add_space(LARGE_SPACING);
                    col.label(
                        egui::RichText::new("Plasma")
                            .size(20.0)
                            .strong()
                            .color(palette.text),
                    );
                });
                col.label(
                    egui::RichText::new("System Settings")
                        .size(20.0)
                        .color(palette.text),
                );
            });
            ui.advance_cursor_after_rect(icon_rect);
        });
    });
}

/// The `CustomTitle` header bar of the content area (§6.1): window-color
/// background, title with an 18 px left margin, and a 1 px bottom line in
/// `lerp_hsv(windowColor, textColor, 0.2)`.
fn render_content_header(ui: &mut egui::Ui, palette: &GuiStyle, tab: Tab) {
    let (header_rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), HEADER_HEIGHT),
        egui::Sense::hover(),
    );
    ui.painter()
        .rect_filled(header_rect, egui::CornerRadius::ZERO, palette.background);
    ui.painter().text(
        header_rect.left_center() + egui::vec2(TITLE_LEFT_MARGIN, 0.0),
        egui::Align2::LEFT_CENTER,
        tab.label(),
        egui::FontId::proportional(16.0),
        palette.text,
    );
    let y = header_rect.bottom() - 0.5;
    ui.painter().line_segment(
        [
            egui::pos2(header_rect.left(), y),
            egui::pos2(header_rect.right(), y),
        ],
        egui::Stroke::new(1.0, palette.separator),
    );
    ui.advance_cursor_after_rect(header_rect);
}

impl I3neuGuiApp {
    /// The plain scrollable page area (§6.2) plus the dirty-page tracking:
    /// if rendering the page changed the config, the page gets the warning
    /// badge (when "Highlight changes" is on).
    fn render_content_body(&mut self, ui: &mut egui::Ui, tab: Tab, screen_size_px: egui::Vec2) {
        let before = self.config.clone();
        egui::ScrollArea::vertical()
            .id_salt("content")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(20, 12))
                    .show(ui, |ui| match tab {
                        Tab::Shortcuts => self.render_shortcuts_page(ui),
                        Tab::Appearance => self.render_appearance_page(ui),
                        Tab::Bar => self.render_bar_page(ui),
                        Tab::Monitors => self.render_monitors_page(ui, screen_size_px),
                        Tab::About => self.render_about_page(ui),
                    });
            });
        if self.config != before {
            self.dirty_pages.insert(tab);
        }
    }

    /// The bottom button bar (§6.3): the status message on the left,
    /// `Help`/`Reset`/`Apply` on the right. `Reset` and `Apply` are only
    /// enabled while the config has unsaved changes.
    fn render_action_bar(&mut self, ui: &mut egui::Ui, palette: &GuiStyle) {
        let rect = ui.max_rect();
        let y = rect.top() + 0.5;
        ui.painter().line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            egui::Stroke::new(1.0, palette.separator),
        );

        let needs_save = self.config != self.saved_config;
        let mut clicked_apply = false;
        let mut clicked_reset = false;
        let mut clicked_help = false;

        ui.vertical_centered(|ui| {
            ui.horizontal(|ui| {
                ui.add_space(LARGE_SPACING);
                if let Some(status) = &self.status {
                    let color = match status.kind {
                        StatusKind::Success => palette.success,
                        StatusKind::Error => palette.error,
                        StatusKind::Info => palette.text_muted,
                    };
                    ui.colored_label(color, &status.text);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(LARGE_SPACING);
                    clicked_apply = ui
                        .add_enabled(needs_save, egui::Button::new("Apply"))
                        .on_hover_text("Save the configuration and reload the window manager")
                        .clicked();
                    clicked_reset = ui
                        .add_enabled(needs_save, egui::Button::new("Reset"))
                        .on_hover_text("Reset all current changes to the previous values")
                        .clicked();
                    clicked_help = ui
                        .button("Help")
                        .on_hover_text("Show information about this configuration")
                        .clicked();
                    ui.add_space(LARGE_SPACING);
                });
            });
        });

        if clicked_help {
            self.select_tab(Tab::About);
        }
        if clicked_reset {
            self.revert_changes();
        }
        if clicked_apply {
            self.save_and_reload(true);
        }
    }

    /// The "Änderungen verwerfen?" dialog (§1.3): shown when a page switch
    /// was requested while the current page has unsaved changes. The
    /// dialog is anchored to the center of the screen area.
    fn render_unsaved_changes_dialog(&mut self, ui: &mut egui::Ui, tab: Tab) {
        egui::Window::new("Apply Settings")
            .id(egui::Id::unique("unsaved_changes_dialog"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ui, |ui| {
                ui.set_min_size(egui::vec2(340.0, 110.0));
                ui.label("The current page has unsaved changes.");
                ui.label("Apply the changes or discard them?");
                ui.horizontal(|ui| {
                    if ui.button("Anwenden").clicked() {
                        self.apply_pending_tab(tab);
                    }
                    if ui.button("Verwerfen").clicked() {
                        self.discard_pending_tab(tab);
                    }
                    if ui.button("Abbrechen").clicked() {
                        self.cancel_pending_tab();
                    }
                });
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
            "User keybindings are editable; built-in keybindings (marked with a lock) \
             are fixed and cannot be edited or removed. Invalid combinations are reported \
             when you save.",
        );
        ui.add_space(6.0);

        let mut remove_index = None;

        for (index, binding) in self.config.keybindings.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.label("Keys:");
                if binding.protected {
                    ui.label(&binding.keys);
                } else {
                    ui.text_edit_singleline(&mut binding.keys);
                }
            });
            if binding.protected {
                // Fixed keybindings show their action as a label; it cannot be
                // changed or removed in the GUI.
                let action_label = match &binding.action {
                    Action::Spawn { command } => format!("spawn: {command}"),
                    Action::Exec { command } => format!("exec: {command}"),
                    Action::Focus { direction } => format!("focus: {direction:?}"),
                    Action::Move { direction } => format!("move: {direction:?}"),
                    Action::Resize { direction } => format!("resize: {direction:?}"),
                    Action::Workspace { number } => format!("workspace: {number}"),
                    Action::MoveToWorkspace { number } => format!("move_to_workspace: {number}"),
                    Action::ToggleFloat => "toggle_float".to_string(),
                    Action::ToggleFullscreen => "toggle_fullscreen".to_string(),
                    Action::Kill => "kill".to_string(),
                    Action::Reload => "reload".to_string(),
                };
                ui.label(action_label);
            } else {
                render_action_editor(ui, index, binding);
                let mut remove = false;
                ui.horizontal(|ui| {
                    if ui.button("🗑 Remove").clicked() {
                        remove = true;
                    }
                });
                if remove {
                    remove_index = Some(index);
                }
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
        // Section: Colors (oben)
        ui.label("Colors");
        ui.separator();

        let mut bg = self.config.bar.as_ref().map(|b| b.background.clone());
        let mut fg = self.config.bar.as_ref().map(|b| b.foreground.clone());
        let mut accent = self.config.bar.as_ref().map(|b| b.accent.clone());

        ui.label("Background color:");
        let bg_changed =
            render_color_picker(ui, &mut bg, true, &mut self.bar_ui.show_background_colors);
        ui.add_space(6.0);
        ui.label("Foreground (text) color:");
        let fg_changed =
            render_color_picker(ui, &mut fg, true, &mut self.bar_ui.show_foreground_colors);
        ui.add_space(6.0);
        ui.label("Accent color:");
        let accent_changed =
            render_color_picker(ui, &mut accent, true, &mut self.bar_ui.show_accent_colors);

        if bg_changed {
            self.set_bar_color(BarColorField::Background, bg);
        }
        if fg_changed {
            self.set_bar_color(BarColorField::Foreground, fg);
        }
        if accent_changed {
            self.set_bar_color(BarColorField::Accent, accent);
        }
        ui.add_space(10.0);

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
            ui.label("Draggable (mouse move):");
            changed |= ui.checkbox(&mut bar.draggable, "").changed();
            ui.label(egui::RichText::new("drag the bar window to any screen edge").small());
        });
        ui.horizontal(|ui| {
            ui.label("Position:");
            egui::ComboBox::new("bar_position", "")
                .selected_text(&bar.position)
                .show_ui(ui, |ui| {
                    for (label, value) in [
                        ("Top", "top"),
                        ("Bottom", "bottom"),
                        ("Left", "left"),
                        ("Right", "right"),
                    ] {
                        if ui.selectable_label(bar.position == value, label).clicked() {
                            bar.position = value.to_string();
                            changed = true;
                        }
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

        // Section: Visual preview — drag modules to reorder them on the bar.
        ui.label("Visual preview (drag modules to reorder):");
        ui.separator();

        let mut bar = self.config.bar.clone().unwrap_or_default();
        let mut preview_changed = false;

        self.render_bar_preview(ui, &mut bar.modules, &mut preview_changed);

        if preview_changed {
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

    /// Render a visual preview of the bar with draggable module blocks.
    /// Dragging a block over another reorders the modules in `modules`.
    /// Returns `true` via `changed` when the order was modified.
    fn render_bar_preview(
        &mut self,
        ui: &mut egui::Ui,
        modules: &mut [BarModuleConfig],
        changed: &mut bool,
    ) {
        let bar_config = self.config.bar.clone().unwrap_or_default();
        let bg_rgb = hex_to_rgb(&bar_config.background).unwrap_or([30, 30, 46]);
        let fg_rgb = hex_to_rgb(&bar_config.foreground).unwrap_or([205, 214, 244]);
        let accent_rgb = hex_to_rgb(&bar_config.accent).unwrap_or([120, 169, 255]);

        // Draw the bar background as a visual frame.
        let preview_height = 64.0;
        let available = ui.available_size_before_wrap();
        let frame_width = available.x.min(700.0);
        let frame_rect =
            egui::Rect::from_min_size(ui.cursor().min, egui::vec2(frame_width, preview_height));

        ui.painter().rect_filled(
            frame_rect,
            6.0,
            egui::Color32::from_rgb(bg_rgb[0], bg_rgb[1], bg_rgb[2]),
        );
        ui.painter().rect_stroke(
            frame_rect,
            6.0,
            egui::Stroke::new(1.5, egui::Color32::from_rgb(90, 90, 90)),
            egui::StrokeKind::Middle,
        );

        // Position label inside the bar.
        ui.painter().text(
            frame_rect.left_top() + egui::vec2(10.0, 10.0),
            egui::Align2::LEFT_TOP,
            format!("Bar: {}", bar_config.position),
            egui::FontId::new(12.0, egui::FontFamily::Proportional),
            egui::Color32::from_rgb(fg_rgb[0], fg_rgb[1], fg_rgb[2]),
        );

        // Compute per-module layout rects first (immutable borrow of `modules`).
        let module_width: f32 = 100.0;
        let module_height: f32 = 34.0;
        let module_y = frame_rect.center().y - module_height / 2.0;

        let mut rects: Vec<egui::Rect> = Vec::with_capacity(modules.len());
        let mut x = frame_rect.left() + 10.0;
        for _module in modules.iter() {
            let rect = egui::Rect::from_min_size(
                egui::pos2(x, module_y),
                egui::vec2(
                    module_width.min(frame_width - 20.0 - x + frame_rect.left()),
                    module_height,
                ),
            );
            rects.push(rect);
            x += rect.width() + 8.0;
        }

        // Allocate interaction rectangles (invisible hit areas at the layout positions).
        let mut responses: Vec<egui::Response> = Vec::with_capacity(modules.len());
        for rect in &rects {
            responses.push(ui.allocate_rect(*rect, egui::Sense::click_and_drag()));
        }

        // Detect the start of a drag on any module, so we can follow the mouse.
        if self.bar_dragged_module.is_none() {
            for (i, response) in responses.iter().enumerate() {
                if response.drag_started() {
                    self.bar_dragged_module = Some(i);
                    self.bar_drag_offset = egui::Vec2::ZERO;
                    break;
                }
            }
        }

        // Determine the drag offset for the module being dragged (follow-the-mouse animation).
        if let Some(dragged_idx) = self.bar_dragged_module
            && let Some(hover_pos) = ui.input(|i| i.pointer.hover_pos())
        {
            let start_rect = rects[dragged_idx];
            // The module follows the pointer: its center stays under the cursor.
            self.bar_drag_offset = hover_pos - start_rect.center();
        }

        // Collect a pending swap so we don't borrow `modules` mutably while iterating it.
        let mut pending_swap: Option<(usize, usize)> = None;

        for (i, (module, rect)) in modules.iter().zip(rects.iter()).enumerate() {
            // Apply the drag offset to the rect of the module being dragged.
            let draw_rect = if self.bar_dragged_module == Some(i) {
                rect.translate(self.bar_drag_offset)
            } else {
                *rect
            };

            let response = &responses[i];

            // Draw module block.
            let is_dragging = self.bar_dragged_module == Some(i);
            let block_color = if is_dragging {
                egui::Color32::from_rgb(220, 120, 80) // orange while dragging
            } else if module.enabled {
                egui::Color32::from_rgb(accent_rgb[0], accent_rgb[1], accent_rgb[2])
            } else {
                egui::Color32::from_rgb(90, 90, 90) // gray when disabled
            };
            ui.painter().rect_filled(draw_rect, 4.0, block_color);
            ui.painter().rect_stroke(
                draw_rect,
                4.0,
                egui::Stroke::new(1.0, egui::Color32::BLACK),
                egui::StrokeKind::Middle,
            );
            ui.painter().text(
                draw_rect.center(),
                egui::Align2::CENTER_CENTER,
                &module.name,
                egui::FontId::new(12.0, egui::FontFamily::Proportional),
                egui::Color32::WHITE,
            );

            // Drag & drop reordering logic: swap when the dragged module hovers over another.
            if let Some(dragged_idx) = self.bar_dragged_module
                && dragged_idx != i
                && response.hovered()
            {
                pending_swap = Some((dragged_idx, i));
            }
        }

        // Apply the pending swap after the borrow ends.
        if let Some((from, to)) = pending_swap {
            modules.swap(from, to);
            self.bar_dragged_module = Some(to);
            *changed = true;
        }

        // Clear drag state when the mouse is released anywhere.
        if ui.input(|i| i.pointer.any_released()) {
            self.bar_dragged_module = None;
            self.bar_drag_offset = egui::Vec2::ZERO;
        }

        ui.add_space(preview_height + 12.0);
    }
}

// ---------------------------------------------------------------------------
// Resolution presets for the Monitors page
// ---------------------------------------------------------------------------

/// A resolution preset offered in the Monitors page. `Custom` means the user
/// enters width and height manually.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolutionPreset {
    _720p,
    _1920x1200,
    _4k,
    Custom,
}

impl ResolutionPreset {
    const ALL: [Self; 4] = [Self::_720p, Self::_1920x1200, Self::_4k, Self::Custom];

    fn label(self) -> &'static str {
        match self {
            Self::_720p => "720p (1280×720)",
            Self::_1920x1200 => "1920×1200",
            Self::_4k => "4K (3840×2160)",
            Self::Custom => "Custom",
        }
    }

    fn dimensions(self) -> (u32, u32) {
        match self {
            Self::_720p => (1280, 720),
            Self::_1920x1200 => (1920, 1200),
            Self::_4k => (3840, 2160),
            Self::Custom => (0, 0),
        }
    }
}

/// Derive the active preset from a monitor's current width/height, falling
/// back to `Custom` when they don't match a known preset.
fn resolution_preset(width: Option<u32>, height: Option<u32>) -> ResolutionPreset {
    match (width, height) {
        (Some(1280), Some(720)) => ResolutionPreset::_720p,
        (Some(1920), Some(1200)) => ResolutionPreset::_1920x1200,
        (Some(3840), Some(2160)) => ResolutionPreset::_4k,
        _ => ResolutionPreset::Custom,
    }
}

// ---------------------------------------------------------------------------
// Page: Monitors
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_monitors_page(&mut self, ui: &mut egui::Ui, screen_size_px: egui::Vec2) {
        ui.label("Monitors");
        ui.separator();
        ui.label(
            "Arrange your monitors by dragging the screens on the canvas, just like in \
             Windows 11 display settings. The primary monitor (marked) is where workspace 1 \
             opens. Additional monitors appear automatically when they are connected — there \
             is no need to add them manually. The window manager does not apply these values \
             yet — they are stored in the config.",
        );
        ui.add_space(6.0);

        // Ensure there is always at least one (primary) monitor.
        let mut monitors = self.config.monitors.clone().unwrap_or_default();
        let mut changed = false;
        if monitors.is_empty() {
            monitors.push(Monitor {
                name: "Primary".to_string(),
                primary: Some(true),
                x: Some(0),
                y: Some(0),
                width: Some(screen_size_px.x as u32),
                height: Some(screen_size_px.y as u32),
                scale: Some(1.0),
                mirror_mode: None,
            });
        }

        // Erkannte Auflösung des Bildschirms, auf dem die GUI läuft — als
        // Orientierung und Vorschlag für die Konfiguration.
        ui.group(|ui| {
            ui.label("Detected screen resolution:");
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{}×{}",
                    screen_size_px.x as u32, screen_size_px.y as u32,
                ));
                ui.label("pixels");
            });
            let detected_w = screen_size_px.x as u32;
            let detected_h = screen_size_px.y as u32;
            if ui.button("Apply detected resolution").clicked()
                && let Some(m) = monitors.iter_mut().find(|m| m.primary.unwrap_or(false))
            {
                m.width = Some(detected_w);
                m.height = Some(detected_h);
                changed = true;
            }
            ui.label(
                "This is the resolution of the screen the GUI window is currently on. \
                 Click “Apply detected resolution” to set it as the resolution of the \
                 primary monitor, or adjust the monitor settings below manually.",
            );
        });
        ui.add_space(8.0);

        // -------------------------------------------------------------------
        // Visual canvas: drag monitors around like in Windows 11 display settings.
        // -------------------------------------------------------------------
        const CANVAS_SCALE: f32 = 0.04; // 1 virtual pixel = 0.04 screen pixels

        egui::Frame::new()
            .fill(self.style.background)
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                let canvas_h = 260.0;
                let canvas_w = ui.available_width();
                let (canvas_rect, canvas_response) =
                    ui.allocate_exact_size(egui::vec2(canvas_w, canvas_h), egui::Sense::drag());

                // Start dragging a monitor under the cursor.
                if canvas_response.drag_started()
                    && let Some(pointer_pos) = canvas_response.interact_pointer_pos()
                {
                    for (i, m) in monitors.iter().enumerate() {
                        let mrect = monitor_screen_rect(m, canvas_rect.min, CANVAS_SCALE);
                        if mrect.contains(pointer_pos) {
                            self.monitor_ui.dragging = Some(i);
                            self.monitor_ui.drag_offset = pointer_pos - mrect.min;
                            break;
                        }
                    }
                }

                // Stop dragging when mouse button is released.
                if self.monitor_ui.dragging.is_some()
                    && !ui.input(|i| i.pointer.button_down(egui::PointerButton::Primary))
                {
                    self.monitor_ui.dragging = None;
                }

                // Apply drag delta to the dragged monitor's position.
                if let Some(dragged) = self.monitor_ui.dragging {
                    let delta = canvas_response.drag_delta();
                    if delta != egui::Vec2::ZERO {
                        let m = &mut monitors[dragged];
                        let mut nx = m.x.unwrap_or(0) as f32 + delta.x / CANVAS_SCALE;
                        let mut ny = m.y.unwrap_or(0) as f32 + delta.y / CANVAS_SCALE;
                        nx = nx.round().clamp(-8192.0, 8192.0);
                        ny = ny.round().clamp(-8192.0, 8192.0);
                        m.x = Some(nx as i32);
                        m.y = Some(ny as i32);
                        changed = true;
                    }
                }

                // Draw each monitor as a rectangle.
                for (i, m) in monitors.iter().enumerate() {
                    let mrect = monitor_screen_rect(m, canvas_rect.min, CANVAS_SCALE);
                    let is_primary = m.primary.unwrap_or(false);
                    let is_dragging = self.monitor_ui.dragging == Some(i);

                    let fill = if is_primary || is_dragging {
                        self.style.accent
                    } else {
                        self.style.surface
                    };
                    let label_color = if is_primary || is_dragging {
                        self.style.selection_text
                    } else {
                        self.style.text
                    };

                    ui.painter().rect_filled(mrect, CORNER_RADIUS, fill);
                    ui.painter().rect_stroke(
                        mrect,
                        CORNER_RADIUS,
                        egui::Stroke::new(2.0, self.style.separator),
                        egui::StrokeKind::Middle,
                    );

                    // Monitor name centered in the rectangle.
                    ui.painter().text(
                        mrect.center(),
                        egui::Align2::CENTER_CENTER,
                        &m.name,
                        egui::FontId::default(),
                        label_color,
                    );

                    // Resolution and position below the rectangle.
                    let info = format!(
                        "{}×{}  @  {}{},{}{}",
                        m.width.unwrap_or(0),
                        m.height.unwrap_or(0),
                        if m.x.unwrap_or(0) >= 0 { "" } else { "−" },
                        m.x.unwrap_or(0).abs(),
                        if m.y.unwrap_or(0) >= 0 { "" } else { "−" },
                        m.y.unwrap_or(0).abs(),
                    );
                    ui.painter().text(
                        mrect.center() + egui::vec2(0.0, mrect.height() / 2.0 + 14.0),
                        egui::Align2::CENTER_CENTER,
                        &info,
                        egui::FontId::new(12.0, egui::FontFamily::Proportional),
                        self.style.text_muted,
                    );

                    // Primary badge.
                    if is_primary {
                        let badge_rect = egui::Rect::from_min_max(
                            mrect.min + egui::vec2(6.0, 6.0),
                            mrect.min + egui::vec2(6.0 + 40.0, 20.0),
                        );
                        ui.painter()
                            .rect_filled(badge_rect, 3.0, self.style.surface);
                        ui.painter().text(
                            badge_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "primary",
                            egui::FontId::new(12.0, egui::FontFamily::Proportional),
                            self.style.text,
                        );
                    }
                }
            });

        ui.add_space(12.0);

        // -------------------------------------------------------------------
        // Per-monitor details (below the canvas).
        // -------------------------------------------------------------------
        for (index, monitor) in monitors.iter_mut().enumerate() {
            let is_primary = monitor.primary.unwrap_or(false);
            egui::CollapsingHeader::new(format!(
                "{} {}",
                monitor.name,
                if is_primary { "(primary)" } else { "" }
            ))
            .default_open(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Position X:");
                    let mut x = monitor.x.unwrap_or(0);
                    changed |= ui.add(egui::DragValue::new(&mut x)).changed();
                    monitor.x = Some(x);
                });
                ui.horizontal(|ui| {
                    ui.label("Position Y:");
                    let mut y = monitor.y.unwrap_or(0);
                    changed |= ui.add(egui::DragValue::new(&mut y)).changed();
                    monitor.y = Some(y);
                });
                ui.add_space(6.0);

                ui.label("Resolution:");
                let current_preset = resolution_preset(monitor.width, monitor.height);
                let mut next_preset = current_preset;
                egui::ComboBox::new(("monitor_resolution", index), "")
                    .selected_text(current_preset.label())
                    .show_ui(ui, |ui| {
                        for preset in ResolutionPreset::ALL {
                            if ui
                                .selectable_label(next_preset == preset, preset.label())
                                .clicked()
                            {
                                next_preset = preset;
                            }
                        }
                    });
                if next_preset != current_preset {
                    let (w, h) = next_preset.dimensions();
                    monitor.width = Some(w);
                    monitor.height = Some(h);
                    changed = true;
                }
                if next_preset == ResolutionPreset::Custom {
                    ui.horizontal(|ui| {
                        ui.label("Width (px):");
                        let mut w = monitor.width.unwrap_or(1920);
                        changed |= ui
                            .add(egui::DragValue::new(&mut w).range(1..=7680))
                            .changed();
                        monitor.width = Some(w);
                    });
                    ui.horizontal(|ui| {
                        ui.label("Height (px):");
                        let mut h = monitor.height.unwrap_or(1080);
                        changed |= ui
                            .add(egui::DragValue::new(&mut h).range(1..=4320))
                            .changed();
                        monitor.height = Some(h);
                    });
                }
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("Scale:");
                    let mut scale = monitor.scale.unwrap_or(1.0);
                    changed |= ui
                        .add(egui::DragValue::new(&mut scale).range(0.1..=4.0))
                        .changed();
                    monitor.scale = Some(scale);
                });

                ui.horizontal(|ui| {
                    ui.label("Mirror mode:");
                    let mode = monitor.mirror_mode.unwrap_or(MirrorMode::Auto);
                    let mut next_mode = mode;
                    egui::ComboBox::new(("monitor_mirror_mode", index), "")
                        .selected_text(mode.label())
                        .show_ui(ui, |ui| {
                            for m in MirrorMode::ALL {
                                if ui.selectable_label(next_mode == m, m.label()).clicked() {
                                    next_mode = m;
                                }
                            }
                        });
                    if next_mode != mode {
                        monitor.mirror_mode = Some(next_mode);
                        changed = true;
                    }
                });
            });
            ui.add_space(8.0);
        }

        if changed {
            self.config.monitors = Some(monitors);
        }
    }
}

/// Compute the on-canvas screen rectangle for a monitor.
fn monitor_screen_rect(m: &Monitor, canvas_origin: egui::Pos2, scale: f32) -> egui::Rect {
    let mx = m.x.unwrap_or(0) as f32 * scale;
    let my = m.y.unwrap_or(0) as f32 * scale;
    let mw = (m.width.unwrap_or(1920) as f32 * scale).max(80.0);
    let mh = (m.height.unwrap_or(1080) as f32 * scale).max(80.0);
    egui::Rect::from_min_max(
        canvas_origin + egui::vec2(mx, my),
        canvas_origin + egui::vec2(mx + mw, my + mh),
    )
}

// ---------------------------------------------------------------------------
// Page: About
// ---------------------------------------------------------------------------

impl I3neuGuiApp {
    fn render_about_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("About i3neu GUI");
        ui.label("A graphical configuration editor for the i3-rust window manager.");
        ui.separator();

        // ---- System information ----
        self.system.refresh_all();
        ui.label("System:");
        ui.separator();

        let hostname = sysinfo::System::host_name().unwrap_or_else(|| "unknown".to_string());
        ui.horizontal(|ui| {
            ui.label("Hostname:");
            ui.monospace(hostname);
        });

        let os = format!(
            "{} {} ({})",
            sysinfo::System::name().unwrap_or_default(),
            sysinfo::System::os_version().unwrap_or_default(),
            sysinfo::System::kernel_version().unwrap_or_default()
        )
        .trim()
        .to_string();
        if !os.is_empty() {
            ui.horizontal(|ui| {
                ui.label("OS:");
                ui.monospace(os);
            });
        }

        let cpu_name = self
            .system
            .cpus()
            .first()
            .map(|cpu| cpu.brand().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let cpu_count = self.system.cpus().len();
        ui.horizontal(|ui| {
            ui.label("CPU:");
            ui.monospace(format!("{cpu_name} ({cpu_count} core(s))"));
        });

        let total_ram = self.system.total_memory() / 1024 / 1024;
        let used_ram = self.system.used_memory() / 1024 / 1024;
        ui.horizontal(|ui| {
            ui.label("Memory:");
            ui.monospace(format!("{used_ram} MiB / {total_ram} MiB used"));
        });

        let uptime = sysinfo::System::uptime();
        let days = uptime / 86400;
        let hours = (uptime % 86400) / 3600;
        let minutes = (uptime % 3600) / 60;
        ui.horizontal(|ui| {
            ui.label("Uptime:");
            ui.monospace(format!("{days}d {hours}h {minutes}m"));
        });

        ui.separator();

        // ---- Config info ----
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarColorField {
    Background,
    Foreground,
    Accent,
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
            tab: Some(Tab::Shortcuts),
            pending_tab: None,
            config: config.clone(),
            saved_config: config,
            dirty_pages: HashSet::new(),
            config_path: PathBuf::from("config.toml"),
            backup_path: PathBuf::from("config.toml.bak"),
            status: None,
            search_query: String::new(),
            highlight_changes: true,
            placeholder_alpha: 0.0,
            appearance_ui: AppearanceUiState::default(),
            monitor_ui: MonitorUiState::default(),
            bar_ui: BarUiState::default(),
            bar_dragged_module: None,
            bar_drag_offset: egui::Vec2::ZERO,
            system: sysinfo::System::new(),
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
            keybindings: vec![Keybinding::new("Mod4+1", Action::Workspace { number: 0 })],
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
        let labels = Tab::ALL
            .iter()
            .map(|tab| tab.label().to_string())
            .collect::<Vec<_>>();
        assert!(labels.iter().any(|label| label.contains("Monitor")));
        assert!(!labels.iter().any(|label| label.contains("Power")));
    }

    #[test]
    fn every_tab_belongs_to_a_known_section() {
        for tab in Tab::ALL {
            assert!(
                SECTIONS.contains(&tab.section()),
                "{tab:?} has no known section"
            );
        }
    }

    #[test]
    fn full_window_renders_intro_and_all_pages_without_panicking() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        let context = egui::Context::default();

        let render = |app: &mut I3neuGuiApp, context: &egui::Context| {
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                app.render(ui);
            });
            output.textures_delta.clear();
        };

        // Intro placeholder (no page loaded).
        app.tab = None;
        render(&mut app, &context);

        // Every page, with the sidebar, header and bottom bar around it.
        for tab in Tab::ALL {
            app.tab = Some(tab);
            render(&mut app, &context);
        }

        // Search mode: with hits and without (the faded placeholder path).
        app.tab = Some(Tab::About);
        app.search_query = "monitor".to_string();
        render(&mut app, &context);
        app.search_query = "there is no such page".to_string();
        render(&mut app, &context);

        // No rendering may have dirtied the config.
        assert!(app.dirty_pages.is_empty());
        assert_eq!(app.config, app.saved_config);
    }

    #[test]
    fn revert_restores_the_last_saved_config() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        let saved = app.saved_config.clone();

        app.set_terminal_command("kitty".to_string());
        app.dirty_pages.insert(Tab::Shortcuts);

        app.revert_changes();

        assert_eq!(app.config, saved);
        assert!(app.dirty_pages.is_empty());
    }

    #[test]
    fn select_tab_switches_immediately_without_unsaved_changes() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.select_tab(Tab::About);
        assert_eq!(app.tab, Some(Tab::About));
        assert_eq!(app.pending_tab, None);
    }

    #[test]
    fn select_tab_defers_switch_when_unsaved_changes_exist() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        // Create unsaved changes in the current page.
        app.set_terminal_command("foot".to_string());
        assert_ne!(app.config, app.saved_config);

        app.select_tab(Tab::About);

        // The switch is deferred; the dialog is pending.
        assert_eq!(app.tab, Some(Tab::Shortcuts));
        assert_eq!(app.pending_tab, Some(Tab::About));
    }

    #[test]
    fn discard_pending_tab_reverts_and_switches() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.set_terminal_command("foot".to_string());
        app.select_tab(Tab::About);
        assert_eq!(app.pending_tab, Some(Tab::About));

        let tab = app.pending_tab.expect("pending tab");
        app.discard_pending_tab(tab);

        assert_eq!(app.tab, Some(Tab::About));
        assert_eq!(app.pending_tab, None);
        assert_eq!(app.config, app.saved_config);
    }

    #[test]
    fn cancel_pending_tab_keeps_the_current_page() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.set_terminal_command("foot".to_string());
        app.select_tab(Tab::About);
        assert_eq!(app.pending_tab, Some(Tab::About));

        app.cancel_pending_tab();

        assert_eq!(app.tab, Some(Tab::Shortcuts));
        assert_eq!(app.pending_tab, None);
    }

    #[test]
    fn unsaved_changes_dialog_renders_without_panicking() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.tab = Some(Tab::Shortcuts);
        // Unsaved changes in the current page.
        app.set_terminal_command("foot".to_string());
        assert_ne!(app.config, app.saved_config);

        // Requesting another page defers the switch to the dialog.
        app.select_tab(Tab::Bar);
        assert_eq!(app.pending_tab, Some(Tab::Bar));

        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            app.render(ui);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn select_tab_is_ignored_while_the_dialog_is_open() {
        let mut app = test_app(i3neu_config::fallback::default_config());
        app.set_terminal_command("foot".to_string());
        app.select_tab(Tab::About);
        assert_eq!(app.pending_tab, Some(Tab::About));

        app.select_tab(Tab::Bar);

        // The dialog stays open; no second request is recorded.
        assert_eq!(app.pending_tab, Some(Tab::About));
        assert_eq!(app.tab, Some(Tab::Shortcuts));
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
    fn color_picker_rendering_does_not_mutate_the_value() {
        let mut value = Some("#78a9ff".to_string());
        let mut show_list = false;
        let context = egui::Context::default();

        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            let changed = render_color_picker(ui, &mut value, true, &mut show_list);
            assert!(!changed, "rendering must not report a change");
        });
        output.textures_delta.clear();

        assert_eq!(value, Some("#78a9ff".to_string()));
    }
}
