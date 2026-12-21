//! Configuration for the status bar.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Largest bar height accepted by the X11 backend, in pixels.
///
/// This mirrors the config-layer limit. It is repeated here because the bar
/// crate may also be constructed programmatically, without going through the
/// config validator.
pub const MAX_BAR_HEIGHT: u32 = 1024;

/// Complete bar configuration.
///
/// Colors follow the same conventions as `[appearance]`: hex strings such as
/// `"#1e1e2e"`. The default palette matches the appearance defaults so the bar
/// blends into the desktop without a separate theme.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    /// Whether the bar is enabled.
    pub enabled: bool,
    /// Position: "top" or "bottom".
    pub position: String,
    /// Height in pixels.
    pub height: u32,
    /// Background color (hex string like "#1e1e2e").
    pub background: String,
    /// Foreground/text color (hex string).
    pub foreground: String,
    /// Accent color for highlights (hex string).
    pub accent: String,
    /// Whether the bar window can be dragged with the mouse (button 1).
    pub draggable: bool,
    /// Font size in points.
    pub font_size: u32,
    /// Font family name.
    pub font_family: String,
    /// Padding around text (left, right, top, bottom).
    pub padding: BarPadding,
    /// Update interval in milliseconds.
    pub update_interval_ms: u64,
    /// List of module configurations in display order.
    pub modules: Vec<ModuleConfig>,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            position: "top".to_string(),
            height: 28,
            background: "#1e1e2e".to_string(),
            foreground: "#cdd6f4".to_string(),
            accent: "#78a9ff".to_string(),
            draggable: true,
            font_size: 11,
            font_family: "monospace".to_string(),
            padding: BarPadding::default(),
            update_interval_ms: 1000,
            modules: vec![
                ModuleConfig {
                    name: "workspaces".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                ModuleConfig {
                    name: "clock".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                ModuleConfig {
                    name: "battery".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                ModuleConfig {
                    name: "cpu".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                ModuleConfig {
                    name: "ram".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                ModuleConfig {
                    name: "network".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
            ],
        }
    }
}

/// Padding configuration for the bar.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BarPadding {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

impl Default for BarPadding {
    fn default() -> Self {
        Self {
            left: 8,
            right: 8,
            top: 2,
            bottom: 2,
        }
    }
}

/// Configuration for a single module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleConfig {
    /// Module name (e.g., "clock", "workspaces", "battery").
    pub name: String,
    /// Whether this module is enabled.
    pub enabled: bool,
    /// Module-specific configuration options.
    #[serde(default)]
    pub config: HashMap<String, toml::Value>,
}
