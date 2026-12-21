//! Module system for the status bar.

use anyhow::Result;
use std::collections::HashMap;
use std::time::Duration;
use toml::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

/// Context passed to modules during update.
pub struct ModuleContext<'a> {
    pub conn: &'a RustConnection,
    pub root: Window,
    pub screen_num: usize,
}

/// Output from a module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleOutput {
    /// Text to display.
    pub text: String,
    /// Foreground color override (optional).
    pub fg: Option<String>,
    /// Background color override (optional).
    pub bg: Option<String>,
    /// Click handler name (optional).
    pub click_handler: Option<String>,
    /// Whether this output is urgent (e.g., critical battery).
    pub urgent: bool,
    /// Whether this output is in a warning state (e.g., low battery).
    pub warning: bool,
}

/// Trait for bar modules.
pub trait Module: Send + Sync {
    /// Module name (unique identifier).
    fn name(&self) -> &str;

    /// Update the module and return its output.
    fn update(&mut self, ctx: &ModuleContext) -> Result<ModuleOutput>;

    /// Optional module-specific refresh cadence.
    ///
    /// Modules that return `None` follow the bar's global update interval.
    /// A module-specific interval is useful for state that must be observed
    /// more frequently than a clock or workspace label, without making every
    /// other module poll at the same rate.
    fn refresh_interval(&self) -> Option<Duration> {
        None
    }

    /// Get module-specific configuration.
    fn config(&self) -> &HashMap<String, Value> {
        // Use a simple empty map - this is only used as a fallback default
        // and is never mutated, so we can use a static reference
        static EMPTY: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }
}

pub mod battery;
pub mod clock;
pub mod cpu;
pub mod gpu;
pub mod network;
pub mod ram;
pub mod workspaces;
