//! Validation of a parsed config.
//!
//! Validation is a separate step after parsing (atomic reload relies on it:
//! parse + validate fully *before* applying). It checks:
//!
//! - the terminal command is non-empty
//! - every `keys` string parses into a key combination
//! - action payloads are valid (non-empty commands, workspace range)
//! - no two keybindings use the same effective combination

use std::collections::{HashMap, HashSet};

use chrono::format::{Item, StrftimeItems};

use crate::error::ConfigError;
use crate::keys::KeyCombination;
use crate::model::{Action, Config};

/// Highest supported numbered workspace.
pub const MAX_WORKSPACE: u32 = 99;

/// Largest supported bar height in pixels.
///
/// A bar taller than this is not useful and would allow an accidentally large
/// value to create unreasonably large backing buffers. The bar backend also
/// applies its own runtime limit so programmatically constructed configs are
/// safe as well.
pub const MAX_BAR_HEIGHT: u32 = 1024;

/// Largest supported bar font size in pixels.
///
/// The renderer treats this value as a rasterization size. Bounding it in the
/// pure config layer prevents an accidental multi-gigabyte font size from
/// reaching the glyph allocator in the bar thread.
pub const MAX_BAR_FONT_SIZE: u32 = 256;

/// Validate a config; returns the first error found (with full context).
///
/// Key *names* are only checked for syntax here (see
/// [`validate_with_key_names`] for the reason): whether a name resolves to an
/// actual key is a keyboard question this crate deliberately knows nothing
/// about. The window manager, which owns the name table, calls the `_with_key_names`
/// variant so that `config --check` can report a name no keyboard can produce.
pub fn validate(config: &Config) -> Result<(), ConfigError> {
    validate_with_key_names(config, |_| true)
}

/// Validate a config, additionally checking every key name with `key_name_known`.
///
/// The predicate is supplied by the caller because key names mean keysyms, and
/// keysyms are X11 — this crate stays free of any X11 concept. The window
/// manager passes its own name table, which makes `i3neu config --check` report
/// a typo like `Mod4+Retrun` as an error instead of a binding that silently
/// never fires.
pub fn validate_with_key_names(
    config: &Config,
    key_name_known: impl Fn(&str) -> bool,
) -> Result<(), ConfigError> {
    if config.terminal.command.trim().is_empty() {
        return Err(ConfigError::Action {
            index: usize::MAX, // "config-level" error, not a keybinding
            message: "[terminal] command must not be empty".to_string(),
        });
    }

    let mut seen: HashMap<KeyCombination, usize> = HashMap::new();

    for (index, binding) in config.keybindings.iter().enumerate() {
        let keys = KeyCombination::parse(&binding.keys)
            .map_err(|message| ConfigError::keys(index, &binding.keys, message))?;

        if !key_name_known(&keys.key) {
            return Err(ConfigError::keys(
                index,
                &binding.keys,
                format!(
                    "unknown key name '{}' (for example 'Return', 'q', 'Q', 'space', 'F1')",
                    keys.key
                ),
            ));
        }

        validate_action(index, &binding.action)?;

        if let Some(first) = seen.insert(keys.clone(), index) {
            return Err(ConfigError::Duplicate {
                keys: keys.to_string(),
                first,
                second: index,
            });
        }
    }

    // Validate bar configuration
    validate_bar_config(config)?;

    // Validate appearance configuration
    validate_appearance_config(config)?;

    // Validate monitor configuration
    validate_monitor_config(config)?;

    // Validate power configuration
    validate_power_config(config)?;

    Ok(())
}

fn validate_action(index: usize, action: &Action) -> Result<(), ConfigError> {
    match action {
        Action::Spawn { command } | Action::Exec { command } => {
            if command.trim().is_empty() {
                return Err(ConfigError::action(
                    index,
                    format!("action '{:?}' has an empty command", action_type(action)),
                ));
            }
        }
        Action::Workspace { number } | Action::MoveToWorkspace { number } => {
            if *number == 0 || *number > MAX_WORKSPACE {
                return Err(ConfigError::action(
                    index,
                    format!("workspace number must be between 1 and {MAX_WORKSPACE}"),
                ));
            }
        }
        Action::Focus { .. } | Action::Move { .. } | Action::Resize { .. } => {}
        Action::ToggleFloat
        | Action::ToggleFullscreen
        | Action::Kill
        | Action::Reload
        | Action::Exit => {}
    }
    Ok(())
}

fn validate_bar_config(config: &Config) -> Result<(), ConfigError> {
    let bar = match &config.bar {
        Some(bar) => bar,
        None => return Ok(()), // No bar config, nothing to validate
    };

    // Validate bar position
    if !matches!(bar.position.as_str(), "top" | "bottom" | "left" | "right") {
        return Err(ConfigError::Bar {
            message: format!(
                "bar position must be 'top', 'bottom', 'left' or 'right', got '{}'",
                bar.position
            ),
        });
    }

    // Validate bar height. The upper bound is deliberately enforced in the
    // pure config layer as well as in the X11 backend: a valid config must
    // never be able to request an unreasonably large allocation.
    if bar.height == 0 || bar.height > MAX_BAR_HEIGHT {
        return Err(ConfigError::Bar {
            message: format!(
                "bar height must be between 1 and {MAX_BAR_HEIGHT} pixels, got {}",
                bar.height
            ),
        });
    }

    // Validate colors are valid hex
    fn is_valid_hex(color: &str) -> bool {
        let color = color.trim_start_matches('#');
        color.len() == 6 && color.chars().all(|c| c.is_ascii_hexdigit())
    }

    if !is_valid_hex(&bar.background) {
        return Err(ConfigError::Bar {
            message: format!(
                "bar background must be a valid hex color (e.g. '#1e1e2e'), got '{}'",
                bar.background
            ),
        });
    }
    if !is_valid_hex(&bar.foreground) {
        return Err(ConfigError::Bar {
            message: format!(
                "bar foreground must be a valid hex color (e.g. '#cdd6f4'), got '{}'",
                bar.foreground
            ),
        });
    }
    if !is_valid_hex(&bar.accent) {
        return Err(ConfigError::Bar {
            message: format!(
                "bar accent must be a valid hex color (e.g. '#78a9ff'), got '{}'",
                bar.accent
            ),
        });
    }

    // Validate font size. The upper bound is enforced before the font
    // rasterizer can allocate a glyph bitmap for an unreasonable value.
    if bar.font_size == 0 || bar.font_size > MAX_BAR_FONT_SIZE {
        return Err(ConfigError::Bar {
            message: format!(
                "bar font_size must be between 1 and {MAX_BAR_FONT_SIZE} pixels, got {}",
                bar.font_size
            ),
        });
    }
    if bar.font_family.trim().is_empty() {
        return Err(ConfigError::Bar {
            message: "bar font_family must not be empty".to_string(),
        });
    }

    // Validate update interval
    if bar.update_interval_ms == 0 {
        return Err(ConfigError::Bar {
            message: "bar update_interval_ms must be greater than 0".to_string(),
        });
    }

    // Validate modules
    let known_modules = [
        "clock",
        "workspaces",
        "battery",
        "cpu",
        "ram",
        "gpu",
        "network",
    ];
    if bar.modules.len() > crate::syntax::MAX_BAR_POSITION as usize {
        return Err(ConfigError::Bar {
            message: format!(
                "bar supports at most {} modules, got {}",
                crate::syntax::MAX_BAR_POSITION,
                bar.modules.len()
            ),
        });
    }
    for (idx, module) in bar.modules.iter().enumerate() {
        if !known_modules.contains(&module.name.as_str()) {
            return Err(ConfigError::Bar {
                message: format!("unknown bar module '{}' at index {}", module.name, idx),
            });
        }
        if !module.enabled {
            continue; // Skip validation for disabled modules
        }
        // Validate module-specific config
        match module.name.as_str() {
            "clock" => {
                if let Some(format) = module.config.get("format") {
                    let Some(format) = format.as_str() else {
                        return Err(ConfigError::Bar {
                            message: format!(
                                "clock module 'format' must be a string, got {:?}",
                                format
                            ),
                        });
                    };
                    if StrftimeItems::new(format).any(|item| item == Item::Error) {
                        return Err(ConfigError::Bar {
                            message: format!(
                                "clock module 'format' is not a valid chrono format: {format:?}"
                            ),
                        });
                    }
                }
                if let Some(show_seconds) = module.config.get("show_seconds")
                    && !show_seconds.is_bool()
                {
                    return Err(ConfigError::Bar {
                        message: format!(
                            "clock module 'show_seconds' must be a boolean, got {:?}",
                            show_seconds
                        ),
                    });
                }
            }
            "workspaces" => {
                for key in [
                    "show_empty",
                    "format_active",
                    "format_inactive",
                    "format_urgent",
                    "format_empty",
                ] {
                    if let Some(val) = module.config.get(key)
                        && !val.is_bool()
                        && !val.is_str()
                    {
                        return Err(ConfigError::Bar {
                            message: format!(
                                "workspaces module '{}' must be boolean or string, got {:?}",
                                key, val
                            ),
                        });
                    }
                }
            }
            "battery" => {
                if let Some(low) = module.config.get("low_threshold") {
                    if let Some(v) = low.as_integer() {
                        if !(1..=100).contains(&v) {
                            return Err(ConfigError::Bar {
                                message: format!(
                                    "battery module 'low_threshold' must be 1-100, got {}",
                                    v
                                ),
                            });
                        }
                    } else {
                        return Err(ConfigError::Bar {
                            message: format!(
                                "battery module 'low_threshold' must be an integer, got {:?}",
                                low
                            ),
                        });
                    }
                }
                if let Some(critical) = module.config.get("critical_threshold") {
                    if let Some(v) = critical.as_integer() {
                        if !(1..=100).contains(&v) {
                            return Err(ConfigError::Bar {
                                message: format!(
                                    "battery module 'critical_threshold' must be 1-100, got {}",
                                    v
                                ),
                            });
                        }
                    } else {
                        return Err(ConfigError::Bar {
                            message: format!(
                                "battery module 'critical_threshold' must be an integer, got {:?}",
                                critical
                            ),
                        });
                    }
                }
                if let Some(show_perc) = module.config.get("show_percentage")
                    && !show_perc.is_bool()
                {
                    return Err(ConfigError::Bar {
                        message: format!(
                            "battery module 'show_percentage' must be a boolean, got {:?}",
                            show_perc
                        ),
                    });
                }
                if let Some(show_icon) = module.config.get("show_icon")
                    && !show_icon.is_bool()
                {
                    return Err(ConfigError::Bar {
                        message: format!(
                            "battery module 'show_icon' must be a boolean, got {:?}",
                            show_icon
                        ),
                    });
                }
            }
            "cpu" => {
                if let Some(path) = module.config.get("stat_path")
                    && !path.is_str()
                {
                    return Err(ConfigError::Bar {
                        message: format!("cpu module 'stat_path' must be a string, got {:?}", path),
                    });
                }
            }
            "ram" => {
                if let Some(path) = module.config.get("meminfo_path")
                    && !path.is_str()
                {
                    return Err(ConfigError::Bar {
                        message: format!(
                            "ram module 'meminfo_path' must be a string, got {:?}",
                            path
                        ),
                    });
                }
            }
            "gpu" => {
                if let Some(paths) = module.config.get("sysfs_paths")
                    && !paths.is_array()
                {
                    return Err(ConfigError::Bar {
                        message: format!(
                            "gpu module 'sysfs_paths' must be an array of strings, got {:?}",
                            paths
                        ),
                    });
                }
            }
            "network" => {
                for key in ["net_dir", "wireless_path"] {
                    if let Some(val) = module.config.get(key)
                        && !val.is_str()
                    {
                        return Err(ConfigError::Bar {
                            message: format!(
                                "network module '{key}' must be a string, got {:?}",
                                val
                            ),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn validate_appearance_config(config: &Config) -> Result<(), ConfigError> {
    let appearance = match &config.appearance {
        Some(a) => a,
        None => return Ok(()),
    };

    fn is_valid_hex(color: &str) -> bool {
        let color = color.trim_start_matches('#');
        color.len() == 6 && color.chars().all(|c| c.is_ascii_hexdigit())
    }

    if let Some(color) = &appearance.focus_border_color
        && !is_valid_hex(color)
    {
        return Err(ConfigError::Appearance {
            message: format!(
                "appearance focus_border_color must be a valid hex color (e.g. '#78a9ff'), got '{color}'"
            ),
        });
    }
    if let Some(color) = &appearance.unfocused_border_color
        && !is_valid_hex(color)
    {
        return Err(ConfigError::Appearance {
            message: format!(
                "appearance unfocused_border_color must be a valid hex color (e.g. '#333333'), got '{color}'"
            ),
        });
    }
    if let Some(color) = &appearance.background_color
        && !is_valid_hex(color)
    {
        return Err(ConfigError::Appearance {
            message: format!(
                "appearance background_color must be a valid hex color (e.g. '#1e1e2e'), got '{color}'"
            ),
        });
    }

    Ok(())
}

fn validate_monitor_config(config: &Config) -> Result<(), ConfigError> {
    let monitors = match &config.monitors {
        Some(m) => m,
        None => return Ok(()),
    };

    let mut seen_names: HashSet<&str> = HashSet::new();
    for monitor in monitors {
        if !seen_names.insert(monitor.name.as_str()) {
            return Err(ConfigError::Monitor {
                message: format!("duplicate monitor name '{}'", monitor.name),
            });
        }
        if let Some(scale) = monitor.scale
            && (!scale.is_finite() || scale <= 0.0)
        {
            return Err(ConfigError::Monitor {
                message: format!(
                    "monitor '{}' scale must be a finite value greater than 0, got {scale}",
                    monitor.name
                ),
            });
        }
        if let Some(width) = monitor.width
            && width == 0
        {
            return Err(ConfigError::Monitor {
                message: format!(
                    "monitor '{}' width must be greater than 0, got {width}",
                    monitor.name
                ),
            });
        }
        if let Some(height) = monitor.height
            && height == 0
        {
            return Err(ConfigError::Monitor {
                message: format!(
                    "monitor '{}' height must be greater than 0, got {height}",
                    monitor.name
                ),
            });
        }
    }

    Ok(())
}

fn validate_power_config(config: &Config) -> Result<(), ConfigError> {
    let power = match &config.power {
        Some(p) => p,
        None => return Ok(()),
    };

    // `0` is valid and means "this DPMS stage is disabled". The DPMS
    // extension carries timeouts as 16-bit seconds, so anything larger would
    // be silently truncated on the wire.
    let max = u32::from(u16::MAX);
    for (name, value) in [
        ("standby_after", power.standby_after),
        ("suspend_after", power.suspend_after),
        ("off_after", power.off_after),
    ] {
        if let Some(seconds) = value
            && seconds > max
        {
            return Err(ConfigError::Power {
                message: format!("power {name} must be at most {max} seconds (got {seconds})"),
            });
        }
    }

    Ok(())
}

fn action_type(action: &Action) -> &'static str {
    match action {
        Action::Spawn { .. } => "spawn",
        Action::Exec { .. } => "exec",
        Action::Focus { .. } => "focus",
        Action::Move { .. } => "move",
        Action::Resize { .. } => "resize",
        Action::Workspace { .. } => "workspace",
        Action::MoveToWorkspace { .. } => "move_to_workspace",
        Action::ToggleFloat => "toggle_float",
        Action::ToggleFullscreen => "toggle_fullscreen",
        Action::Kill => "kill",
        Action::Reload => "reload",
        Action::Exit => "exit",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, BarConfig, BarModuleConfig, Direction, Keybinding, Terminal};

    fn config_with(bindings: Vec<Keybinding>) -> Config {
        Config {
            terminal: Terminal::default(),
            layout: Default::default(),
            keybindings: bindings,
            bar: Some(BarConfig::default()),
            appearance: None,
            monitors: None,
            power: None,
        }
    }

    fn binding(keys: &str, action: Action) -> Keybinding {
        Keybinding::new(keys, action)
    }

    #[test]
    fn valid_config_passes() {
        let config = config_with(vec![binding(
            "Mod4+Return",
            Action::Spawn {
                command: "alacritty".to_string(),
            },
        )]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn empty_terminal_command_rejected() {
        let mut config = config_with(vec![]);
        config.terminal.command = "   ".to_string();
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("terminal"));
    }

    #[test]
    fn malformed_keys_rejected_with_context() {
        let config = config_with(vec![binding("Mod4+", Action::Kill)]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Keys { index: 0, .. }));
        assert!(err.to_string().contains("keybinding #0"));
    }

    #[test]
    fn empty_command_rejected() {
        let config = config_with(vec![binding(
            "Mod4+Return",
            Action::Spawn {
                command: " ".into(),
            },
        )]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Action { index: 0, .. }));
        assert!(err.to_string().contains("empty command"));
    }

    #[test]
    fn workspace_out_of_range_rejected() {
        let config = config_with(vec![binding("Mod4+1", Action::Workspace { number: 0 })]);
        assert!(validate(&config).is_err());
        let config = config_with(vec![binding("Mod4+1", Action::Workspace { number: 100 })]);
        assert!(validate(&config).is_err());
        let config = config_with(vec![binding("Mod4+1", Action::Workspace { number: 1 })]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn move_to_workspace_out_of_range_rejected() {
        let config = config_with(vec![binding(
            "Mod4+1",
            Action::MoveToWorkspace { number: 0 },
        )]);
        assert!(validate(&config).is_err());
        let config = config_with(vec![binding(
            "Mod4+1",
            Action::MoveToWorkspace { number: 100 },
        )]);
        assert!(validate(&config).is_err());
        let config = config_with(vec![binding(
            "Mod4+1",
            Action::MoveToWorkspace { number: 1 },
        )]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn duplicates_rejected_with_both_indices() {
        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding(
                "mod4+Q",
                Action::Spawn {
                    command: "x".into(),
                },
            ),
        ]);
        // "Mod4+q" vs "mod4+Q": key case differs → not duplicates
        assert!(validate(&config).is_ok());

        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding("Alt+q", Action::Kill), // Alt == Mod1, different
        ]);
        assert!(validate(&config).is_ok());

        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding("Super+q", Action::Kill), // Super == Mod4 → duplicate
        ]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Duplicate {
                first: 0,
                second: 1,
                ..
            }
        ));
    }

    #[test]
    fn focus_move_resize_actions_validate() {
        let config = config_with(vec![
            binding(
                "Mod4+Left",
                Action::Focus {
                    direction: Direction::Left,
                },
            ),
            binding(
                "Mod4+Right",
                Action::Move {
                    direction: Direction::Right,
                },
            ),
            binding(
                "Mod4+Up",
                Action::Resize {
                    direction: Direction::Up,
                },
            ),
        ]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn error_mentions_first_error_only() {
        let config = config_with(vec![
            binding("BadKeyString", Action::Kill),
            binding("Mod4+", Action::Kill),
        ]);
        let err = validate(&config).unwrap_err();
        // First binding fails; error must reference index 0
        assert!(err.to_string().contains("#0"));
    }

    #[test]
    fn plain_validate_accepts_any_key_name() {
        // `validate` is the X11-agnostic check: a key name it does not know is
        // a keyboard question, not a config syntax error.
        let config = config_with(vec![binding("Mod4+Retrun", Action::Kill)]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn a_caller_can_reject_unknown_key_names() {
        let known = |name: &str| matches!(name, "q" | "Return" | "Left");
        let config = config_with(vec![binding("Mod4+q", Action::Kill)]);
        assert!(validate_with_key_names(&config, known).is_ok());

        // A typo is rejected with the offending binding and name.
        let config = config_with(vec![
            binding("Mod4+q", Action::Kill),
            binding("Mod4+Retrun", Action::Kill),
        ]);
        let err = validate_with_key_names(&config, known).unwrap_err();
        assert!(matches!(err, ConfigError::Keys { index: 1, .. }));
        assert!(err.to_string().contains("unknown key name 'Retrun'"));

        // Case matters: 'Q' is a different key and must be checked as such.
        let config = config_with(vec![binding("Mod4+Q", Action::Kill)]);
        assert!(validate_with_key_names(&config, known).is_err());
    }

    #[test]
    fn key_name_check_runs_after_the_keys_string_parses() {
        let known = |_: &str| true;
        let config = config_with(vec![binding("Mod4+", Action::Kill)]);
        // The malformed string is reported first, not the key name.
        let err = validate_with_key_names(&config, known).unwrap_err();
        assert!(matches!(err, ConfigError::Keys { index: 0, .. }));
    }

    #[test]
    fn clock_format_is_validated() {
        let mut config = config_with(vec![]);
        let mut clock = BarModuleConfig {
            name: "clock".to_string(),
            enabled: true,
            config: HashMap::new(),
        };
        clock.config.insert(
            "format".to_string(),
            toml::Value::String("%H:%M".to_string()),
        );
        config.bar = Some(BarConfig {
            modules: vec![clock.clone()],
            ..BarConfig::default()
        });
        assert!(validate(&config).is_ok());

        clock
            .config
            .insert("format".to_string(), toml::Value::String("%Q".to_string()));
        config.bar = Some(BarConfig {
            modules: vec![clock],
            ..BarConfig::default()
        });
        let error = validate(&config).unwrap_err();
        assert!(error.to_string().contains("not a valid chrono format"));
    }

    #[test]
    fn bar_height_is_bounded() {
        let mut config = config_with(vec![]);

        config.bar = Some(BarConfig {
            height: 0,
            ..BarConfig::default()
        });
        assert!(validate(&config).is_err());

        config.bar = Some(BarConfig {
            height: MAX_BAR_HEIGHT,
            ..BarConfig::default()
        });
        assert!(validate(&config).is_ok());

        config.bar = Some(BarConfig {
            height: MAX_BAR_HEIGHT + 1,
            ..BarConfig::default()
        });
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("bar height"));
    }

    #[test]
    fn bar_font_size_and_family_are_bounded() {
        let mut config = config_with(vec![]);

        config.bar = Some(BarConfig {
            font_size: MAX_BAR_FONT_SIZE + 1,
            ..BarConfig::default()
        });
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("font_size"));

        config.bar = Some(BarConfig {
            font_family: "   ".to_string(),
            ..BarConfig::default()
        });
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("font_family"));

        config.bar = Some(BarConfig {
            font_size: MAX_BAR_FONT_SIZE,
            font_family: "monospace".to_string(),
            ..BarConfig::default()
        });
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn appearance_invalid_hex_color_is_rejected() {
        let mut config = config_with(vec![]);
        config.appearance = Some(crate::model::AppearanceConfig {
            focus_border_color: Some("not-a-color".to_string()),
            ..Default::default()
        });
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Appearance { .. }));
        assert!(err.to_string().contains("focus_border_color"));
    }

    #[test]
    fn appearance_valid_hex_colors_pass() {
        let mut config = config_with(vec![]);
        config.appearance = Some(crate::model::AppearanceConfig {
            focus_border_color: Some("#ff0000".to_string()),
            unfocused_border_color: Some("#00ff00".to_string()),
            background_color: Some("#0000ff".to_string()),
            ..Default::default()
        });
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn appearance_without_section_passes() {
        let config = config_with(vec![]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn monitor_duplicate_name_is_rejected() {
        let mut config = config_with(vec![]);
        config.monitors = Some(vec![
            crate::model::Monitor {
                name: "DP-1".to_string(),
                primary: Some(true),
                x: Some(0),
                y: Some(0),
                width: None,
                height: None,
                scale: Some(1.0),
                mirror_mode: None,
            },
            crate::model::Monitor {
                name: "DP-1".to_string(),
                primary: Some(false),
                x: Some(1920),
                y: Some(0),
                width: None,
                height: None,
                scale: Some(1.0),
                mirror_mode: None,
            },
        ]);
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Monitor { .. }));
        assert!(err.to_string().contains("duplicate monitor name"));
    }

    #[test]
    fn monitor_unique_names_pass() {
        let mut config = config_with(vec![]);
        config.monitors = Some(vec![
            crate::model::Monitor {
                name: "DP-1".to_string(),
                primary: Some(true),
                x: Some(0),
                y: Some(0),
                width: None,
                height: None,
                scale: Some(1.0),
                mirror_mode: None,
            },
            crate::model::Monitor {
                name: "HDMI-1".to_string(),
                primary: Some(false),
                x: Some(1920),
                y: Some(0),
                width: None,
                height: None,
                scale: Some(1.0),
                mirror_mode: None,
            },
        ]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn monitor_scale_must_be_finite_and_positive() {
        let mut config = config_with(vec![]);

        for scale in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            config.monitors = Some(vec![crate::model::Monitor {
                name: "DP-1".to_string(),
                primary: Some(true),
                x: Some(0),
                y: Some(0),
                width: None,
                height: None,
                scale: Some(scale),
                mirror_mode: None,
            }]);
            let err = validate(&config).unwrap_err();
            assert!(matches!(err, ConfigError::Monitor { .. }));
            assert!(err.to_string().contains("scale"));
        }

        config.monitors = Some(vec![crate::model::Monitor {
            name: "DP-1".to_string(),
            primary: Some(true),
            x: Some(0),
            y: Some(0),
            width: None,
            height: None,
            scale: Some(1.5),
            mirror_mode: None,
        }]);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn power_zero_timeout_disables_the_stage() {
        let mut config = config_with(vec![]);
        config.power = Some(crate::model::PowerConfig {
            standby_after: Some(0),
            suspend_after: Some(0),
            off_after: Some(0),
            ..Default::default()
        });
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn power_timeout_above_dpms_range_is_rejected() {
        let mut config = config_with(vec![]);
        config.power = Some(crate::model::PowerConfig {
            off_after: Some(u32::from(u16::MAX) + 1),
            ..Default::default()
        });
        let err = validate(&config).unwrap_err();
        assert!(matches!(err, ConfigError::Power { .. }));
        assert!(err.to_string().contains("off_after"));
    }

    #[test]
    fn power_positive_timeouts_pass() {
        let mut config = config_with(vec![]);
        config.power = Some(crate::model::PowerConfig {
            dpms: Some(true),
            standby_after: Some(300),
            suspend_after: Some(600),
            off_after: Some(900),
        });
        assert!(validate(&config).is_ok());
    }
}
