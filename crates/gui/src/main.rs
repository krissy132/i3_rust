//! `i3neu-gui` — graphical configuration editor for the i3-rust window manager.
//!
//! The GUI reads and writes the same TOML config file as the WM
//! (`~/.config/i3neu/config.toml`, or `$I3NEU_CONFIG_PATH`). After saving, it
//! asks the running WM via IPC to reload, so changes take effect immediately.
//!
//! The UI is built with egui/eframe. All styling lives in [`style`] so the
//! look can be changed in one place without touching the page code.
//!
//! This is one of the two entry points into this one application: the `config`
//! terminal command (`src/bin/config.rs` in this crate) starts this very
//! binary, which is what the default `Mod4+Shift+c` keybinding runs. Both
//! therefore share the config path, the IPC socket and this startup logic.

mod app;
mod config_bridge;
mod single_instance;
mod style;

#[cfg(unix)]
use single_instance::{Acquired, acquire};

fn main() {
    // One editor at a time. Two editors over one config file would silently
    // overwrite each other's edits, and the WM would reload whichever save
    // landed last. The guard is a socket bind (a crashed editor leaves only a
    // stale socket, which the next start cleans up), so this is the same
    // behaviour for the shortcut and for `config` in a terminal.
    #[cfg(unix)]
    let guard = match acquire() {
        Acquired::AlreadyRunning { path, reason } => {
            eprintln!(
                "config: the configuration editor is already running (its \
                 single-instance guard at {} is held: {reason}); close the open \
                 editor and try again",
                path.display()
            );
            // The editor the user asked for is open. That is not an error for
            // the request, only for this second attempt to start one.
            std::process::exit(0);
        }
        Acquired::Granted(guard) => guard,
    };

    if let Err(err) = eframe::run_native(
        "i3neu — Configuration",
        eframe::NativeOptions::default(),
        Box::new(|_cc| Ok(Box::new(app::I3neuGuiApp::new()))),
    ) {
        // Report and exit non-zero: the editor could not open (no display,
        // broken graphics backend). Never a panic, never a silent exit.
        eprintln!("config: the configuration editor could not start: {err}");
        std::process::exit(1);
    }

    // Keep the guard alive for as long as the editor runs.
    #[cfg(unix)]
    drop(guard);
}
