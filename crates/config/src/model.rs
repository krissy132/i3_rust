//! Config data model.
//!
//! The core idea: **key combination → action**. Everything is machine-readable
//! and validatable, which is the shared foundation for the GUI and the text
//! config file.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Whole config file, deserialized directly from TOML.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Config {
    /// Default terminal emulator settings.
    #[serde(default)]
    pub terminal: Terminal,
    /// Keybindings, applied in file order.
    ///
    /// TOML array-of-tables header is `[[keybinding]]` (singular, as in the
    /// plan's example); the Rust field is plural.
    #[serde(default, rename = "keybinding")]
    pub keybindings: Vec<Keybinding>,
    /// Status bar configuration.
    #[serde(default)]
    pub bar: Option<BarConfig>,
}

/// Settings for the terminal emulator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terminal {
    /// Command that starts the terminal, e.g. `alacritty`.
    pub command: String,
}

impl Default for Terminal {
    fn default() -> Self {
        Self {
            command: "xterm".to_string(),
        }
    }
}

/// A single keybinding: keys string + action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keybinding {
    /// Key combination, e.g. `Mod4+Return` or `Mod4+Shift+q`.
    ///
    /// Parsed lazily via [`crate::keys::KeyCombination::parse`] so that the
    /// raw string is preserved for round-tripping and good error messages.
    pub keys: String,
    /// What happens when the combination is pressed.
    pub action: Action,
}

/// Direction for focus/move/resize actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// X11 modifiers recognized in `keys` strings.
///
/// Aliases are normalized at parse time: `Ctrl`/`Control` → `Control`,
/// `Alt` → `Mod1`, `Super`/`Win` → `Mod4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Modifier {
    Mod1,
    Mod2,
    Mod3,
    Mod4,
    Control,
    Shift,
}

/// What a keybinding does.
///
/// Serialized as an internally tagged table: `{ type = "spawn", command = "…" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Start an application (e.g. a terminal).
    Spawn { command: String },
    /// Run an arbitrary command/script.
    Exec { command: String },
    /// Move focus in the given direction.
    Focus { direction: Direction },
    /// Move the focused window in the given direction.
    Move { direction: Direction },
    /// Resize the focused window in the given direction.
    Resize { direction: Direction },
    /// Switch to the numbered workspace.
    Workspace { number: u32 },
    /// Move the focused window to the numbered workspace.
    MoveToWorkspace { number: u32 },
    /// Toggle whether the focused window floats.
    ToggleFloat,
    /// Toggle fullscreen state of the focused window.
    ToggleFullscreen,
    /// Kill the focused window.
    Kill,
    /// Reload the config file (atomic; broken configs are rejected).
    Reload,
}

/// Status bar configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Font size in points.
    pub font_size: u32,
    /// Font family name.
    pub font_family: String,
    /// Padding around text (left, right, top, bottom).
    pub padding: BarPadding,
    /// Update interval in milliseconds.
    pub update_interval_ms: u64,
    /// List of module configurations in display order.
    pub modules: Vec<BarModuleConfig>,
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
            font_size: 11,
            font_family: "monospace".to_string(),
            padding: BarPadding::default(),
            update_interval_ms: 1000,
            modules: vec![
                BarModuleConfig {
                    name: "workspaces".to_string(),
                    enabled: true,
                    config: {
                        let mut map = std::collections::HashMap::new();
                        map.insert("show_empty".to_string(), toml::Value::Boolean(false));
                        map.insert(
                            "format_active".to_string(),
                            toml::Value::String("[{num}]".to_string()),
                        );
                        map.insert(
                            "format_inactive".to_string(),
                            toml::Value::String(" {num} ".to_string()),
                        );
                        map.insert(
                            "format_urgent".to_string(),
                            toml::Value::String("*{num}*".to_string()),
                        );
                        map.insert(
                            "format_empty".to_string(),
                            toml::Value::String(" {num} ".to_string()),
                        );
                        map
                    },
                },
                BarModuleConfig {
                    name: "clock".to_string(),
                    enabled: true,
                    config: {
                        let mut map = std::collections::HashMap::new();
                        map.insert(
                            "format".to_string(),
                            toml::Value::String("%H:%M | %d.%m.%Y".to_string()),
                        );
                        map.insert("show_seconds".to_string(), toml::Value::Boolean(false));
                        map
                    },
                },
                BarModuleConfig {
                    name: "battery".to_string(),
                    enabled: true,
                    config: {
                        let mut map = std::collections::HashMap::new();
                        map.insert("show_percentage".to_string(), toml::Value::Boolean(true));
                        map.insert("show_icon".to_string(), toml::Value::Boolean(true));
                        map.insert("low_threshold".to_string(), toml::Value::Integer(20));
                        map.insert("critical_threshold".to_string(), toml::Value::Integer(10));
                        map
                    },
                },
            ],
        }
    }
}

/// Padding configuration for the bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// Configuration for a single bar module.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BarModuleConfig {
    /// Module name (e.g., "clock", "workspaces", "battery").
    pub name: String,
    /// Whether this module is enabled.
    pub enabled: bool,
    /// Module-specific configuration options.
    #[serde(default)]
    pub config: HashMap<String, toml::Value>,
}

impl Config {
    /// Parse a config from a TOML string.
    ///
    /// This only *parses*; use [`crate::validate::validate`] afterwards (or
    /// [`crate::parse::load_str`] which does both).
    pub fn from_toml_str(text: &str) -> Result<Self, crate::error::ConfigError> {
        toml::from_str(text).map_err(Into::into)
    }

    /// Serialize to a pretty TOML string.
    pub fn to_toml_string(&self) -> Result<String, crate::error::ConfigError> {
        toml::to_string_pretty(self).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_minimal_config() {
        let config: Config = toml::from_str("").expect("empty config is valid");
        assert_eq!(config.terminal.command, "xterm");
        assert!(config.keybindings.is_empty());
    }

    #[test]
    fn deserializes_full_example() {
        let text = r#"
[terminal]
command = "alacritty"

[[keybinding]]
keys = "Mod4+Return"
action = { type = "spawn", command = "alacritty" }

[[keybinding]]
keys = "Mod4+q"
action = { type = "kill" }
"#;
        let config = Config::from_toml_str(text).expect("valid TOML");
        assert_eq!(config.terminal.command, "alacritty");
        assert_eq!(config.keybindings.len(), 2);
        assert_eq!(
            config.keybindings[0].action,
            Action::Spawn {
                command: "alacritty".to_string()
            }
        );
        assert_eq!(config.keybindings[1].action, Action::Kill);
    }

    #[test]
    fn roundtrip_preserves_config() {
        let config = Config {
            terminal: Terminal {
                command: "kitty".to_string(),
            },
            keybindings: vec![Keybinding {
                keys: "Mod4+Shift+space".to_string(),
                action: Action::ToggleFloat,
            }],
            bar: Some(BarConfig::default()),
        };
        let text = config.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&text).expect("reparse");
        assert_eq!(config, parsed);
    }

    #[test]
    fn unknown_action_type_is_rejected() {
        let text = r#"
[[keybinding]]
keys = "Mod4+x"
action = { type = "explode" }
"#;
        assert!(Config::from_toml_str(text).is_err());
    }

    #[test]
    fn direction_serializes_lowercase() {
        let text = r#"
[[keybinding]]
keys = "Mod4+Left"
action = { type = "focus", direction = "left" }
"#;
        let config = Config::from_toml_str(text).expect("valid");
        assert_eq!(
            config.keybindings[0].action,
            Action::Focus {
                direction: Direction::Left
            }
        );
    }
}
