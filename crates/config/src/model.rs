//! Config data model.
//!
//! The core idea: **key combination → action**. Everything is machine-readable
//! and validatable, which is the shared foundation for the GUI and the text
//! config file.

use serde::{Deserialize, Serialize};

/// Whole config file, deserialized directly from TOML.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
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
