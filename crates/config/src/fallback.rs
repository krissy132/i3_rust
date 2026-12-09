//! Fallback chain, atomic saving, and default paths.
//!
//! The WM **always starts**: user config → last-known-good backup → built-in
//! default. Saving is atomic and keeps a backup of the previous good version
//! before overwriting, so a corrupted save never leaves the user without a
//! recoverable config.

use std::path::{Path, PathBuf};

use crate::error::{ConfigError, ConfigSource, LoadReport};
use crate::model::{Action, Config, Direction, Keybinding, Terminal};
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

/// The built-in default config: enough to be usable out of the box.
pub fn default_config() -> Config {
    let terminal = Terminal::default();
    Config {
        terminal: terminal.clone(),
        keybindings: vec![
            Keybinding {
                keys: "Mod4+Return".to_string(),
                action: Action::Spawn {
                    command: terminal.command.clone(),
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
                keys: "Mod4+r".to_string(),
                action: Action::Reload,
            },
        ],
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

#[cfg(test)]
mod tests {
    use super::*;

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
            keybindings: vec![],
        };
        save_atomic(&v1, &path, None).expect("save v1");

        let v2 = Config {
            terminal: Terminal {
                command: "two".to_string(),
            },
            keybindings: vec![],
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
}
