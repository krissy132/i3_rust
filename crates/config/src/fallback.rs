//! Fallback chain, atomic saving, and default paths.
//!
//! The WM **always starts**: user config → last-known-good backup → built-in
//! default. Saving is atomic and keeps a backup of the previous good version
//! before overwriting, so a corrupted save never leaves the user without a
//! recoverable config.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{ConfigError, ConfigSource, LoadReport};
use crate::model::{
    Action, AppearanceConfig, BarConfig, Config, Direction, Keybinding, PowerConfig, Terminal,
};
use crate::{parse, validate};

/// Suffix appended to the config file name for the last-known-good backup
/// (`config.toml` → `config.toml.bak`).
pub const BACKUP_SUFFIX: &str = "bak";

/// Default config file path via XDG (`~/.config/i3neu/config.toml` on Linux).
///
/// Returns `None` if no platform-appropriate config directory exists.
pub fn default_config_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "i3neu")
        .map(|dirs| dirs.config_dir().join("config.toml"))
}

/// Detect an available terminal emulator by checking common ones in priority order.
///
/// Returns the first terminal found in PATH, or falls back to "xterm".
fn detect_terminal() -> String {
    const TERMINALS: &[&str] = &[
        "alacritty",
        "kitty",
        "foot",
        "gnome-terminal",
        "konsole",
        "xterm",
    ];
    for term in TERMINALS {
        if Command::new("which")
            .arg(term)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return term.to_string();
        }
    }
    "xterm".to_string()
}

/// The built-in default config: enough to be usable out of the box.
pub fn default_config() -> Config {
    let terminal = Terminal {
        command: detect_terminal(),
    };
    Config {
        terminal: terminal.clone(),
        layout: Default::default(),
        keybindings: {
            let mut bindings = vec![
                Keybinding {
                    keys: "Mod4+Return".to_string(),
                    action: Action::Spawn {
                        command: terminal.command.clone(),
                    },
                },
                Keybinding {
                    keys: "Mod4+d".to_string(),
                    action: Action::Exec {
                        command: "rofi -show drun".to_string(),
                    },
                },
                Keybinding {
                    keys: "Mod4+q".to_string(),
                    action: Action::Kill,
                },
                Keybinding {
                    keys: "Mod4+Left".to_string(),
                    action: Action::Focus {
                        direction: Direction::Left,
                    },
                },
                Keybinding {
                    keys: "Mod4+Right".to_string(),
                    action: Action::Focus {
                        direction: Direction::Right,
                    },
                },
                Keybinding {
                    keys: "Mod4+Up".to_string(),
                    action: Action::Focus {
                        direction: Direction::Up,
                    },
                },
                Keybinding {
                    keys: "Mod4+Down".to_string(),
                    action: Action::Focus {
                        direction: Direction::Down,
                    },
                },
                Keybinding {
                    keys: "Mod4+r".to_string(),
                    action: Action::Reload,
                },
                Keybinding {
                    keys: "Mod4+Shift+Left".to_string(),
                    action: Action::Move {
                        direction: Direction::Left,
                    },
                },
                Keybinding {
                    keys: "Mod4+Shift+Right".to_string(),
                    action: Action::Move {
                        direction: Direction::Right,
                    },
                },
                Keybinding {
                    keys: "Mod4+Shift+Up".to_string(),
                    action: Action::Move {
                        direction: Direction::Up,
                    },
                },
                Keybinding {
                    keys: "Mod4+Shift+Down".to_string(),
                    action: Action::Move {
                        direction: Direction::Down,
                    },
                },
            ];
            // Add workspace switch keybindings (Mod4+1..9)
            for i in 1..=9 {
                bindings.push(Keybinding {
                    keys: format!("Mod4+{i}"),
                    action: Action::Workspace { number: i },
                });
                bindings.push(Keybinding {
                    keys: format!("Mod4+Shift+{i}"),
                    action: Action::MoveToWorkspace { number: i },
                });
            }
            bindings
        },
        bar: Some(BarConfig::default()),
        appearance: Some(AppearanceConfig::default()),
        monitors: None,
        power: Some(PowerConfig::default()),
    }
}

/// Backup path for a config path: `config.toml` → `config.toml.bak` in the
/// same directory.
pub fn backup_path(config_path: &Path) -> PathBuf {
    let mut backup = config_path.as_os_str().to_os_string();
    backup.push(format!(".{BACKUP_SUFFIX}"));
    PathBuf::from(backup)
}

/// Load a config with the full fallback chain.
///
/// Never fails: on total failure the built-in default is returned. The
/// returned [`LoadReport`] records which source was used and any errors, for
/// logging and `config --check`.
pub fn load_with_fallback(primary: &Path, backup: Option<&Path>) -> (Config, LoadReport) {
    let primary_result = parse::load(primary);
    let primary_error = primary_result.as_ref().err().map(|e| e.to_string());

    if let Ok(config) = primary_result {
        return (
            config,
            LoadReport {
                source: ConfigSource::Primary,
                primary_error: None,
                backup_error: None,
            },
        );
    }

    if let Some(backup_path) = backup {
        match parse::load(backup_path) {
            Ok(config) => {
                return (
                    config,
                    LoadReport {
                        source: ConfigSource::Backup,
                        primary_error,
                        backup_error: None,
                    },
                );
            }
            Err(err) => {
                return (
                    default_config(),
                    LoadReport {
                        source: ConfigSource::Builtin,
                        primary_error,
                        backup_error: Some(err.to_string()),
                    },
                );
            }
        }
    }

    (
        default_config(),
        LoadReport {
            source: ConfigSource::Builtin,
            primary_error,
            backup_error: None,
        },
    )
}

/// Save a config atomically, keeping a backup of the previous version.
///
/// Steps:
/// 1. validate the config (never write an invalid config)
/// 2. serialize to TOML
/// 3. copy the existing file to the backup path (if a primary exists)
/// 4. write the new content to a temporary file in the same directory
/// 5. move the temporary file over the target (atomic on Unix)
pub fn save_atomic(config: &Config, path: &Path, backup: Option<&Path>) -> Result<(), ConfigError> {
    validate::validate(config)?;
    let text = config.to_toml_string()?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    // Backup the current good version before overwriting.
    if let (Some(backup_path), true) = (backup, path.exists()) {
        std::fs::copy(path, backup_path).map_err(|source| ConfigError::Backup {
            path: backup_path.to_path_buf(),
            source,
        })?;
    }

    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &text).map_err(|source| ConfigError::Write {
        path: tmp.clone(),
        source,
    })?;

    // Atomic rename where possible; fall back to a plain write (Windows may
    // not allow replacing an existing file via rename).
    #[cfg(unix)]
    let move_result = std::fs::rename(&tmp, path);
    #[cfg(not(unix))]
    let move_result = std::fs::remove_file(path)
        .or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        })
        .and_then(|_| std::fs::rename(&tmp, path));

    match move_result {
        Ok(()) => Ok(()),
        Err(source) => {
            // Clean up the temp file so a failed save leaves no litter.
            let _ = std::fs::remove_file(&tmp);
            Err(ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })
        }
    }
}

/// Create a first-run config file at the given path with commented defaults.
///
/// This is called when no config file exists on startup. The file contains
/// the full default configuration with comments explaining each keybinding.
/// Returns `Ok(())` on success, or an error if the file could not be written.
pub fn create_first_run_config(path: &Path) -> Result<(), ConfigError> {
    let config = default_config();
    let mut text = config.to_toml_string()?;

    // Prepend a header comment explaining the first-run config.
    let header = r#"# i3neu — first-run configuration
# This file was created automatically on first start.
# Edit it to customize your keybindings, terminal, etc.
# Run `i3neu config check` to validate changes.
# See https://github.com/krissy132/i3_rust for documentation.

"#;
    text = header.to_string() + &text;

    // Add inline comments for keybindings (append after each action line).
    // Since we can't easily modify TOML structure, we'll add a footer with a cheatsheet.
    let footer = r#"

# ─── Keybinding Cheatsheet ──────────────────────────────────────
# Mod4 = Super/Windows key
# Mod4+Return          → Open terminal (default: auto-detected)
# Mod4+d               → Open application launcher (rofi -show drun)
# Mod4+q               → Close focused window
# Mod4+←/→/↑/↓         → Move focus left/right/up/down
# Mod4+Shift+←/→/↑/↓   → Move window left/right/up/down
# Mod4+r               → Reload configuration
# ────────────────────────────────────────────────────────────────
"#;
    text.push_str(footer);

    // Write atomically (reuse save_atomic logic but without validation since we just generated it)
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &text).map_err(|source| ConfigError::Write {
        path: tmp.clone(),
        source,
    })?;

    #[cfg(unix)]
    let move_result = std::fs::rename(&tmp, path);
    #[cfg(not(unix))]
    let move_result = std::fs::remove_file(path)
        .or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        })
        .and_then(|_| std::fs::rename(&tmp, path));

    match move_result {
        Ok(()) => Ok(()),
        Err(source) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MovementAxes, SplitMode};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("i3neu-config-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn fallback_uses_primary_when_valid() {
        let dir = temp_dir("fallback-primary");
        let primary = dir.join("config.toml");
        std::fs::write(&primary, "[terminal]\ncommand = \"alacritty\"\n").expect("write primary");

        let (config, report) = load_with_fallback(&primary, None);
        assert_eq!(config.terminal.command, "alacritty");
        assert_eq!(report.source, ConfigSource::Primary);
        assert!(report.primary_error.is_none());
    }

    #[test]
    fn fallback_uses_backup_when_primary_missing() {
        let dir = temp_dir("fallback-backup");
        let primary = dir.join("config.toml");
        let backup = dir.join("config.toml.bak");
        std::fs::write(&backup, "[terminal]\ncommand = \"kitty\"\n").expect("write backup");

        let (config, report) = load_with_fallback(&primary, Some(&backup));
        assert_eq!(config.terminal.command, "kitty");
        assert_eq!(report.source, ConfigSource::Backup);
        assert!(report.primary_error.is_some());
    }

    #[test]
    fn fallback_uses_backup_when_primary_broken() {
        let dir = temp_dir("fallback-broken");
        let primary = dir.join("config.toml");
        std::fs::write(&primary, "!!! not toml").expect("write broken primary");
        let backup = dir.join("config.toml.bak");
        std::fs::write(&backup, "[terminal]\ncommand = \"kitty\"\n").expect("write backup");

        let (config, report) = load_with_fallback(&primary, Some(&backup));
        assert_eq!(config.terminal.command, "kitty");
        assert_eq!(report.source, ConfigSource::Backup);
    }

    #[test]
    fn fallback_uses_builtin_when_everything_fails() {
        let dir = temp_dir("fallback-all-broken");
        let primary = dir.join("config.toml");
        std::fs::write(&primary, "!!! not toml").expect("write broken primary");
        let backup = dir.join("config.toml.bak");
        std::fs::write(&backup, "!!! also broken").expect("write broken backup");

        let (config, report) = load_with_fallback(&primary, Some(&backup));
        assert_eq!(report.source, ConfigSource::Builtin);
        assert!(report.primary_error.is_some());
        assert!(report.backup_error.is_some());
        assert!(!config.keybindings.is_empty(), "builtin default is usable");
    }

    #[test]
    fn default_config_is_valid() {
        let config = default_config();
        assert!(validate::validate(&config).is_ok());
    }

    #[test]
    fn save_atomic_roundtrip_and_backup() {
        let dir = temp_dir("save-atomic");
        let path = dir.join("config.toml");
        let backup = backup_path(&path);

        let v1 = Config {
            terminal: Terminal {
                command: "one".to_string(),
            },
            layout: Default::default(),
            keybindings: vec![],
            bar: Some(BarConfig::default()),
            appearance: None,
            monitors: None,
            power: None,
        };
        save_atomic(&v1, &path, None).expect("save v1");

        let v2 = Config {
            terminal: Terminal {
                command: "two".to_string(),
            },
            layout: Default::default(),
            keybindings: vec![],
            bar: Some(BarConfig::default()),
            appearance: None,
            monitors: None,
            power: None,
        };
        save_atomic(&v2, &path, Some(&backup)).expect("save v2");

        // v2 is on disk, v1 survived as backup
        let on_disk = parse::load(&path).expect("reload");
        assert_eq!(on_disk.terminal.command, "two");
        let backed_up = parse::load(&backup).expect("reload backup");
        assert_eq!(backed_up.terminal.command, "one");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_atomic_rejects_invalid_config() {
        let dir = temp_dir("save-invalid");
        let path = dir.join("config.toml");
        let mut config = default_config();
        config.terminal.command = "".to_string();

        let err = save_atomic(&config, &path, None).unwrap_err();
        assert!(err.to_string().contains("terminal"));
        assert!(!path.exists(), "invalid config must not be written");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_path_uses_suffix() {
        let path = Path::new("/tmp/config.toml");
        assert_eq!(backup_path(path), PathBuf::from("/tmp/config.toml.bak"));
    }

    #[test]
    fn default_config_has_expected_keybindings() {
        let config = default_config();
        // 12 base + 9 workspace switch + 9 move-to-workspace = 30 keybindings
        assert_eq!(config.keybindings.len(), 30);
        let keys: Vec<&str> = config.keybindings.iter().map(|k| k.keys.as_str()).collect();
        // Base bindings
        assert!(keys.contains(&"Mod4+Return"));
        assert!(keys.contains(&"Mod4+d"));
        assert!(keys.contains(&"Mod4+q"));
        assert!(keys.contains(&"Mod4+Left"));
        assert!(keys.contains(&"Mod4+Right"));
        assert!(keys.contains(&"Mod4+Up"));
        assert!(keys.contains(&"Mod4+Down"));
        assert!(keys.contains(&"Mod4+r"));
        assert!(keys.contains(&"Mod4+Shift+Left"));
        assert!(keys.contains(&"Mod4+Shift+Right"));
        assert!(keys.contains(&"Mod4+Shift+Up"));
        assert!(keys.contains(&"Mod4+Shift+Down"));
        // Workspace switch bindings
        for i in 1..=9 {
            assert!(keys.contains(&format!("Mod4+{i}").as_str()));
        }
        // Move to workspace bindings
        for i in 1..=9 {
            assert!(keys.contains(&format!("Mod4+Shift+{i}").as_str()));
        }
    }

    #[test]
    fn default_config_uses_the_deterministic_layout_defaults() {
        let config = default_config();
        assert_eq!(config.layout.split, SplitMode::SideBySide);
        assert_eq!(config.layout.movement_axes, MovementAxes::Normal);
    }

    #[test]
    fn default_config_terminal_is_not_empty() {
        let config = default_config();
        assert!(!config.terminal.command.is_empty());
    }

    #[test]
    fn default_config_has_appearance_defaults() {
        let config = default_config();
        let appearance = config.appearance.expect("appearance should be present");
        assert_eq!(appearance.focus_border_color.as_deref(), Some("#78a9ff"));
        assert_eq!(
            appearance.unfocused_border_color.as_deref(),
            Some("#333333")
        );
        assert_eq!(appearance.background_color.as_deref(), Some("#1e1e2e"));
        assert_eq!(appearance.background_image, None);
        assert_eq!(appearance.cursor_image, None);
    }

    #[test]
    fn default_config_has_power_defaults() {
        let config = default_config();
        let power = config.power.expect("power should be present");
        assert_eq!(power.dpms, Some(true));
        assert_eq!(power.standby_after, Some(300));
        assert_eq!(power.suspend_after, Some(600));
        assert_eq!(power.off_after, Some(900));
    }

    #[test]
    fn default_config_monitors_is_none() {
        let config = default_config();
        assert!(config.monitors.is_none());
    }

    #[test]
    fn default_config_is_valid_with_new_sections() {
        let config = default_config();
        assert!(validate::validate(&config).is_ok());
    }

    #[test]
    fn create_first_run_config_creates_valid_file() {
        let dir = temp_dir("first-run-config");
        let path = dir.join("config.toml");

        create_first_run_config(&path).expect("create first-run config");

        assert!(path.exists());
        let content = std::fs::read_to_string(&path).expect("read config");
        assert!(content.contains("# i3neu — first-run configuration"));
        assert!(content.contains("Mod4+Return"));
        assert!(content.contains("Mod4+d"));
        assert!(content.contains("rofi -show drun"));
        assert!(content.contains("# ─── Keybinding Cheatsheet"));

        // Verify it parses and validates
        let (config, report) = load_with_fallback(&path, None);
        assert_eq!(report.source, ConfigSource::Primary);
        assert!(validate::validate(&config).is_ok());
        assert_eq!(config.keybindings.len(), 30);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn create_first_run_config_creates_parent_dirs() {
        let dir = temp_dir("first-run-nested");
        let path = dir.join("subdir").join("config.toml");

        create_first_run_config(&path).expect("create first-run config in nested dir");

        assert!(path.exists());
        let content = std::fs::read_to_string(&path).expect("read config");
        assert!(content.contains("Mod4+Return"));

        std::fs::remove_dir_all(&dir).ok();
    }
}
