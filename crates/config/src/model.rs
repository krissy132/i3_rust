//! Config data model.
//!
//! The core idea: **key combination → action**. Everything is machine-readable
//! and validatable, which is the shared foundation for the config file.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Whole config file, deserialized directly from TOML.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Default terminal emulator settings.
    #[serde(default)]
    pub terminal: Terminal,
    /// Layout and movement policy.
    #[serde(default)]
    pub layout: LayoutConfig,
    /// Keybindings, applied in file order.
    ///
    /// TOML array-of-tables header is `[[keybinding]]` (singular, as in the
    /// plan's example); the Rust field is plural.
    #[serde(default, rename = "keybinding")]
    pub keybindings: Vec<Keybinding>,
    /// Status bar configuration.
    #[serde(default)]
    pub bar: Option<BarConfig>,
    /// Appearance: focus/unfocused border colors, background, cursor.
    #[serde(default)]
    pub appearance: Option<AppearanceConfig>,
    /// Monitor / display configuration. TOML uses `[[monitor]]` (array of
    /// tables) at the top level, hence the `rename = "monitor"`.
    #[serde(default, rename = "monitor")]
    pub monitors: Option<Vec<Monitor>>,
    /// Power / energy management settings.
    #[serde(default)]
    pub power: Option<PowerConfig>,
}

/// Settings for the terminal emulator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// Layout and movement policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutConfig {
    /// How newly tiled windows are split.
    pub split: SplitMode,
    /// How directional focus, move and resize actions are interpreted.
    pub movement_axes: MovementAxes,
}

/// Policy for the orientation of newly tiled windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitMode {
    /// Split horizontally, placing windows next to each other.
    #[default]
    SideBySide,
    /// Split vertically, placing windows above each other.
    Stacked,
}

/// Policy for mapping directional actions onto layout directions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovementAxes {
    /// Keep the configured direction unchanged.
    #[default]
    Normal,
    /// Mirror the horizontal and vertical axes.
    Swapped,
}

impl MovementAxes {
    /// Map a configured direction through this movement policy.
    pub fn map_direction(self, direction: Direction) -> Direction {
        match (self, direction) {
            (Self::Normal, direction) => direction,
            (Self::Swapped, Direction::Up) => Direction::Left,
            (Self::Swapped, Direction::Down) => Direction::Right,
            (Self::Swapped, Direction::Left) => Direction::Up,
            (Self::Swapped, Direction::Right) => Direction::Down,
        }
    }
}

/// A single keybinding: keys string + action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keybinding {
    /// Key combination, e.g. `Mod4+Return` or `Mod4+Shift+q`.
    ///
    /// Parsed lazily via [`crate::keys::KeyCombination::parse`] so that the
    /// raw string is preserved for round-tripping and good error messages.
    pub keys: String,
    /// What happens when the combination is pressed.
    pub action: Action,
    /// Whether this keybinding is fixed/protected: it cannot be edited or
    /// removed by the user. Built-in default keybindings are protected;
    /// user-added bindings are not.
    #[serde(default)]
    pub protected: bool,
}

impl Keybinding {
    /// Create a new, user-editable keybinding (`protected: false`).
    pub fn new(keys: impl Into<String>, action: Action) -> Self {
        Self {
            keys: keys.into(),
            action,
            protected: false,
        }
    }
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

impl fmt::Display for Modifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Modifier::Mod1 => write!(f, "Mod1"),
            Modifier::Mod2 => write!(f, "Mod2"),
            Modifier::Mod3 => write!(f, "Mod3"),
            Modifier::Mod4 => write!(f, "Mod4"),
            Modifier::Control => write!(f, "Control"),
            Modifier::Shift => write!(f, "Shift"),
        }
    }
}

/// What a keybinding does.
///
/// Serialized as an internally tagged table: `{ type = "spawn", command = "…" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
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
    /// Request a controlled shutdown of the window manager.
    ///
    /// The WM does not exit immediately: a confirmation dialog is shown first,
    /// and only an explicit confirmation shuts the WM down. Client windows and
    /// the X server are never touched by this action.
    Exit,
}

/// Status bar configuration.
///
/// Colors follow the same conventions as `[appearance]`: hex strings such as
/// `"#1e1e2e"`. The default palette matches the appearance defaults so the bar
/// blends into the desktop without a separate theme.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
            draggable: true,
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
                BarModuleConfig {
                    name: "cpu".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                BarModuleConfig {
                    name: "ram".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
                BarModuleConfig {
                    name: "network".to_string(),
                    enabled: true,
                    config: HashMap::new(),
                },
            ],
        }
    }
}

/// Padding configuration for the bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct BarModuleConfig {
    /// Module name (e.g., "clock", "workspaces", "battery").
    pub name: String,
    /// Whether this module is enabled.
    pub enabled: bool,
    /// Module-specific configuration options.
    #[serde(default)]
    pub config: HashMap<String, toml::Value>,
}

/// Appearance settings: border colors, background, cursor.
///
/// All fields are optional so an existing config without an `[appearance]`
/// section keeps working unchanged. All fields are `Option<T>`, so missing
/// keys in TOML deserialize to `None` — no `#[serde(default)]` on the struct
/// itself, because that would start from `Default` (with `Some(...)` colors)
/// and merge, leaving no way to express "not configured".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppearanceConfig {
    /// Border color of the focused window (hex, e.g. `"#78a9ff"`).
    pub focus_border_color: Option<String>,
    /// Border color of unfocused windows (hex, e.g. `"#333333"`).
    pub unfocused_border_color: Option<String>,
    /// Background color of the root window (hex, e.g. `"#1e1e2e"`).
    pub background_color: Option<String>,
    /// Optional path to a PNG image used as the root-window background.
    pub background_image: Option<String>,
    /// Optional path to a PNG image used as the mouse cursor.
    pub cursor_image: Option<String>,
    /// Cursor size in pixels. `None` means the WM default size.
    pub cursor_size: Option<u32>,
}

/// Default appearance values, matching the WM's current hard-coded fallbacks.
impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            focus_border_color: Some("#78a9ff".to_string()),
            unfocused_border_color: Some("#333333".to_string()),
            background_color: Some("#1e1e2e".to_string()),
            background_image: None,
            cursor_image: None,
            cursor_size: None,
        }
    }
}

/// How a newly connected monitor is combined with the existing setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorMode {
    /// Extend the desktop onto the new monitor.
    Extend,
    /// Mirror the primary monitor onto the new monitor.
    Mirror,
    /// Automatically decide (extend for a second screen, mirror for e.g. a projector).
    #[default]
    Auto,
}

impl MirrorMode {
    pub const ALL: [Self; 3] = [Self::Extend, Self::Mirror, Self::Auto];

    pub fn label(self) -> &'static str {
        match self {
            Self::Extend => "Extend",
            Self::Mirror => "Mirror",
            Self::Auto => "Automatic",
        }
    }
}

/// A single monitor.
///
/// Deserialized from `[[monitor]]` array-of-tables in TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Monitor {
    /// Output name as reported by RandR, e.g. `"DP-1"` or `"eDP-1"`.
    pub name: String,
    /// Whether this is the primary monitor (workspace 1 is bound to it).
    pub primary: Option<bool>,
    /// Horizontal position in pixels (left edge).
    pub x: Option<i32>,
    /// Vertical position in pixels (top edge).
    pub y: Option<i32>,
    /// Horizontal resolution in pixels.
    pub width: Option<u32>,
    /// Vertical resolution in pixels.
    pub height: Option<u32>,
    /// Scaling factor (1.0 = native resolution).
    pub scale: Option<f64>,
    /// How a newly connected monitor is combined with the existing setup.
    pub mirror_mode: Option<MirrorMode>,
}

/// Power / energy management settings.
///
/// All fields are `Option<T>`, so missing keys in TOML deserialize to `None`.
/// No `#[serde(default)]` on the struct itself, to avoid starting from
/// `Default` (with `Some(...)` values) and merging.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerConfig {
    /// Whether DPMS (display power management signaling) is enabled.
    pub dpms: Option<bool>,
    /// Seconds of inactivity before the display goes to standby.
    pub standby_after: Option<u32>,
    /// Seconds of inactivity before the display is suspended.
    pub suspend_after: Option<u32>,
    /// Seconds of inactivity before the display is turned off.
    pub off_after: Option<u32>,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            dpms: Some(true),
            standby_after: Some(300),
            suspend_after: Some(600),
            off_after: Some(900),
        }
    }
}

/// Effective, fully populated power policy for the display server.
///
/// Missing keys in a `[power]` section fall back to [`PowerConfig::default`].
/// Timeouts are clamped to the DPMS wire range (`u16` seconds); validation
/// rejects out-of-range values before they reach a running session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectivePower {
    /// Whether DPMS is enabled.
    pub dpms: bool,
    /// Seconds of inactivity before standby; `0` disables this stage.
    pub standby_after: u16,
    /// Seconds of inactivity before suspend; `0` disables this stage.
    pub suspend_after: u16,
    /// Seconds of inactivity before power-off; `0` disables this stage.
    pub off_after: u16,
}

impl PowerConfig {
    /// Resolve the configured values against the model defaults.
    pub fn resolved(&self) -> EffectivePower {
        let defaults = Self::default();
        let dpms = self
            .dpms
            .or(defaults.dpms)
            .unwrap_or(EffectivePower::default().dpms);
        let timeout = |value: Option<u32>, fallback: Option<u32>| {
            u16::try_from(value.or(fallback).unwrap_or(0)).unwrap_or(u16::MAX)
        };
        EffectivePower {
            dpms,
            standby_after: timeout(self.standby_after, defaults.standby_after),
            suspend_after: timeout(self.suspend_after, defaults.suspend_after),
            off_after: timeout(self.off_after, defaults.off_after),
        }
    }
}

impl Default for EffectivePower {
    fn default() -> Self {
        Self {
            dpms: true,
            standby_after: 300,
            suspend_after: 600,
            off_after: 900,
        }
    }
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
    fn unknown_top_level_fields_are_rejected_instead_of_silently_dropped() {
        let error = Config::from_toml_str("future_setting = true\n")
            .expect_err("an unknown top-level field must be rejected");
        assert!(error.to_string().contains("future_setting"), "{error}");
    }

    #[test]
    fn appearance_rejects_unknown_fields_after_deserializing_known_fields() {
        let valid = r##"
[appearance]
focus_border_color = "#ff0000"
unfocused_border_color = "#00ff00"
background_color = "#0000ff"
background_image = "/tmp/background.png"
cursor_image = "/tmp/cursor.png"
"##;
        let config = Config::from_toml_str(valid).expect("valid appearance section");
        let appearance = config.appearance.expect("appearance section present");
        assert_eq!(appearance.focus_border_color.as_deref(), Some("#ff0000"));
        assert_eq!(
            appearance.unfocused_border_color.as_deref(),
            Some("#00ff00")
        );
        assert_eq!(appearance.background_color.as_deref(), Some("#0000ff"));
        assert_eq!(
            appearance.background_image.as_deref(),
            Some("/tmp/background.png")
        );
        assert_eq!(appearance.cursor_image.as_deref(), Some("/tmp/cursor.png"));

        let invalid = r##"
[appearance]
focus_border_color = "#ff0000"
future_setting = true
"##;
        let error = Config::from_toml_str(invalid)
            .expect_err("an unknown appearance field must be rejected");
        assert!(error.to_string().contains("future_setting"), "{error}");
    }

    #[test]
    fn monitor_rejects_unknown_fields_after_deserializing_known_fields() {
        let valid = r#"
[[monitor]]
name = "DP-1"
primary = true
x = 1920
y = -100
scale = 1.5
"#;
        let config = Config::from_toml_str(valid).expect("valid monitor section");
        let monitors = config.monitors.expect("monitor section present");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "DP-1");
        assert_eq!(monitors[0].primary, Some(true));
        assert_eq!(monitors[0].x, Some(1920));
        assert_eq!(monitors[0].y, Some(-100));
        assert_eq!(monitors[0].scale, Some(1.5));

        let invalid = r#"
[[monitor]]
name = "DP-1"
future_setting = true
"#;
        let error =
            Config::from_toml_str(invalid).expect_err("an unknown monitor field must be rejected");
        assert!(error.to_string().contains("future_setting"), "{error}");
    }

    #[test]
    fn power_rejects_unknown_fields_after_deserializing_known_fields() {
        let valid = r#"
[power]
dpms = true
standby_after = 300
suspend_after = 600
off_after = 900
"#;
        let config = Config::from_toml_str(valid).expect("valid power section");
        let power = config.power.expect("power section present");
        assert_eq!(power.dpms, Some(true));
        assert_eq!(power.standby_after, Some(300));
        assert_eq!(power.suspend_after, Some(600));
        assert_eq!(power.off_after, Some(900));

        let invalid = r#"
[power]
dpms = true
future_setting = true
"#;
        let error =
            Config::from_toml_str(invalid).expect_err("an unknown power field must be rejected");
        assert!(error.to_string().contains("future_setting"), "{error}");
    }

    #[test]
    fn bar_module_rejects_unknown_fields_after_deserializing_known_fields() {
        let valid = r#"
[bar]
enabled = false

[[bar.modules]]
name = "clock"
enabled = true

[bar.modules.config]
format = "%H:%M"
"#;
        let config = Config::from_toml_str(valid).expect("valid bar module section");
        let bar = config.bar.expect("bar section present");
        assert!(!bar.enabled);
        assert_eq!(bar.modules.len(), 1);
        assert_eq!(bar.modules[0].name, "clock");
        assert!(bar.modules[0].enabled);
        assert_eq!(
            bar.modules[0].config.get("format"),
            Some(&toml::Value::String("%H:%M".to_string()))
        );

        let invalid = r#"
[[bar.modules]]
name = "clock"
enabled = true
future_setting = true
"#;
        let error = Config::from_toml_str(invalid)
            .expect_err("an unknown bar-module field must be rejected");
        assert!(error.to_string().contains("future_setting"), "{error}");
    }

    #[test]
    fn roundtrip_preserves_config() {
        let config = Config {
            terminal: Terminal {
                command: "kitty".to_string(),
            },
            layout: LayoutConfig::default(),
            keybindings: vec![Keybinding::new("Mod4+Shift+space", Action::ToggleFloat)],
            bar: Some(BarConfig::default()),
            appearance: None,
            monitors: None,
            power: None,
        };
        let text = config.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&text).expect("reparse");
        assert_eq!(config, parsed);
    }

    #[test]
    fn layout_defaults_to_side_by_side_and_normal_movement() {
        let config = Config::from_toml_str("").expect("empty config is valid");
        assert_eq!(config.layout.split, SplitMode::SideBySide);
        assert_eq!(config.layout.movement_axes, MovementAxes::Normal);
    }

    #[test]
    fn layout_options_are_deserialized() {
        let config = Config::from_toml_str(
            r#"
[layout]
split = "stacked"
movement_axes = "swapped"
"#,
        )
        .expect("valid layout config");
        assert_eq!(config.layout.split, SplitMode::Stacked);
        assert_eq!(config.layout.movement_axes, MovementAxes::Swapped);
    }

    #[test]
    fn a_partial_layout_section_keeps_the_other_default() {
        let config = Config::from_toml_str(
            r#"
[layout]
split = "stacked"
"#,
        )
        .expect("valid partial layout config");
        assert_eq!(config.layout.split, SplitMode::Stacked);
        assert_eq!(config.layout.movement_axes, MovementAxes::Normal);
    }

    #[test]
    fn an_unknown_layout_field_is_rejected() {
        let error = Config::from_toml_str(
            r#"
[layout]
splitt = "stacked"
"#,
        )
        .expect_err("an unknown layout field must be rejected");
        assert!(error.to_string().contains("splitt"), "{error}");
    }

    #[test]
    fn unknown_layout_option_is_rejected() {
        let error = Config::from_toml_str(
            r#"
[layout]
split = "diagonal"
"#,
        )
        .expect_err("unknown split mode must be rejected");
        assert!(error.to_string().contains("diagonal"), "{error}");
    }

    #[test]
    fn swapped_movement_mirrors_the_two_axes() {
        let swapped = MovementAxes::Swapped;
        assert_eq!(swapped.map_direction(Direction::Up), Direction::Left);
        assert_eq!(swapped.map_direction(Direction::Down), Direction::Right);
        assert_eq!(swapped.map_direction(Direction::Left), Direction::Up);
        assert_eq!(swapped.map_direction(Direction::Right), Direction::Down);

        let normal = MovementAxes::Normal;
        assert_eq!(normal.map_direction(Direction::Up), Direction::Up);
        assert_eq!(normal.map_direction(Direction::Left), Direction::Left);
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

    #[test]
    fn empty_config_has_no_appearance_monitors_power() {
        let config = Config::from_toml_str("").expect("empty config is valid");
        assert!(config.appearance.is_none());
        assert!(config.monitors.is_none());
        assert!(config.power.is_none());
    }

    #[test]
    fn appearance_section_is_deserialized() {
        let text = r##"
[appearance]
focus_border_color = "#ff0000"
unfocused_border_color = "#00ff00"
background_color = "#0000ff"
background_image = "/usr/share/backgrounds/wallpaper.png"
cursor_image = "/usr/share/icons/cursor.png"
"##;
        let config = Config::from_toml_str(text).expect("valid appearance config");
        let app = config.appearance.expect("appearance section present");
        assert_eq!(app.focus_border_color.as_deref(), Some("#ff0000"));
        assert_eq!(app.unfocused_border_color.as_deref(), Some("#00ff00"));
        assert_eq!(app.background_color.as_deref(), Some("#0000ff"));
        assert_eq!(
            app.background_image.as_deref(),
            Some("/usr/share/backgrounds/wallpaper.png")
        );
        assert_eq!(
            app.cursor_image.as_deref(),
            Some("/usr/share/icons/cursor.png")
        );
    }

    #[test]
    fn appearance_partial_section_keeps_none_for_missing_fields() {
        let text = r##"
[appearance]
focus_border_color = "#ff0000"
"##;
        let config = Config::from_toml_str(text).expect("valid partial appearance");
        let app = config.appearance.expect("appearance section present");
        assert_eq!(app.focus_border_color.as_deref(), Some("#ff0000"));
        assert_eq!(app.unfocused_border_color, None);
        assert_eq!(app.background_color, None);
        assert_eq!(app.background_image, None);
        assert_eq!(app.cursor_image, None);
    }

    #[test]
    fn monitors_section_is_deserialized() {
        let text = r#"
[[monitor]]
name = "DP-1"
primary = true
x = 0
y = 0
scale = 1.0

[[monitor]]
name = "HDMI-1"
primary = false
x = 1920
y = 0
scale = 1.5
"#;
        let config = Config::from_toml_str(text).expect("valid monitors config");
        let monitors = config.monitors.expect("monitors section present");
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].name, "DP-1");
        assert_eq!(monitors[0].primary, Some(true));
        assert_eq!(monitors[0].x, Some(0));
        assert_eq!(monitors[0].y, Some(0));
        assert_eq!(monitors[0].scale, Some(1.0));
        assert_eq!(monitors[1].name, "HDMI-1");
        assert_eq!(monitors[1].primary, Some(false));
        assert_eq!(monitors[1].x, Some(1920));
        assert_eq!(monitors[1].y, Some(0));
        assert_eq!(monitors[1].scale, Some(1.5));
    }

    #[test]
    fn power_section_is_deserialized() {
        let text = r#"
[power]
dpms = true
standby_after = 300
suspend_after = 600
off_after = 900
"#;
        let config = Config::from_toml_str(text).expect("valid power config");
        let power = config.power.expect("power section present");
        assert_eq!(power.dpms, Some(true));
        assert_eq!(power.standby_after, Some(300));
        assert_eq!(power.suspend_after, Some(600));
        assert_eq!(power.off_after, Some(900));
    }

    #[test]
    fn full_config_roundtrip_preserves_new_sections() {
        let config = Config {
            terminal: Terminal::default(),
            layout: LayoutConfig::default(),
            keybindings: vec![],
            bar: None,
            appearance: Some(AppearanceConfig {
                focus_border_color: Some("#ff0000".to_string()),
                unfocused_border_color: Some("#00ff00".to_string()),
                background_color: Some("#0000ff".to_string()),
                background_image: Some("/bg.png".to_string()),
                cursor_image: Some("/cursor.png".to_string()),
                cursor_size: Some(24),
            }),
            monitors: Some(vec![Monitor {
                name: "DP-1".to_string(),
                primary: Some(true),
                x: Some(0),
                y: Some(0),
                width: None,
                height: None,
                scale: Some(1.0),
                mirror_mode: None,
            }]),
            power: Some(PowerConfig {
                dpms: Some(true),
                standby_after: Some(300),
                suspend_after: Some(600),
                off_after: Some(900),
            }),
        };
        let text = config.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&text).expect("reparse");
        assert_eq!(config, parsed);
    }

    #[test]
    fn default_appearance_has_sensible_colors() {
        let default = AppearanceConfig::default();
        assert_eq!(default.focus_border_color.as_deref(), Some("#78a9ff"));
        assert_eq!(default.unfocused_border_color.as_deref(), Some("#333333"));
        assert_eq!(default.background_color.as_deref(), Some("#1e1e2e"));
        assert_eq!(default.background_image, None);
        assert_eq!(default.cursor_image, None);
    }

    #[test]
    fn default_power_has_sensible_timeouts() {
        let default = PowerConfig::default();
        assert_eq!(default.dpms, Some(true));
        assert_eq!(default.standby_after, Some(300));
        assert_eq!(default.suspend_after, Some(600));
        assert_eq!(default.off_after, Some(900));
    }

    #[test]
    fn partial_power_section_uses_defaults_for_missing_keys() {
        let power = PowerConfig {
            dpms: None,
            standby_after: Some(0),
            suspend_after: None,
            off_after: Some(120),
        };
        let effective = power.resolved();
        assert!(effective.dpms);
        assert_eq!(effective.standby_after, 0);
        assert_eq!(effective.suspend_after, 600);
        assert_eq!(effective.off_after, 120);
    }

    #[test]
    fn resolved_power_clamps_values_beyond_the_wire_range() {
        let power = PowerConfig {
            dpms: Some(false),
            standby_after: Some(1_000_000),
            suspend_after: Some(1_000_000),
            off_after: Some(1_000_000),
        };
        let effective = power.resolved();
        assert!(!effective.dpms);
        assert_eq!(effective.standby_after, u16::MAX);
    }
}
