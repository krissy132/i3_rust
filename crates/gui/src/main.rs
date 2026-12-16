//! `i3neu-gui` — graphical configuration editor for the i3-rust window manager.
//!
//! The GUI reads and writes the same TOML config file as the WM
//! (`~/.config/i3neu/config.toml`). After saving, it asks the running WM
//! via IPC to reload, so changes take effect immediately.
//!
//! The UI is built with egui/eframe. All styling lives in [`style`] so the
//! look can be changed in one place without touching the page code.

mod app;
mod config_bridge;
mod style;

fn main() -> eframe::Result {
    eframe::run_native(
        "i3neu — Configuration",
        eframe::NativeOptions::default(),
        Box::new(|_cc| Ok(Box::new(app::I3neuGuiApp::new()))),
    )
}
