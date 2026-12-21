//! Fallback chain, atomic saving, and default paths.
//!
//! The WM **always starts**: user config → last-known-good backup → built-in
//! default. Saving is atomic and keeps a backup of the previous good version
//! before overwriting, so a corrupted save never leaves the user without a
//! recoverable config.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{ConfigError, ConfigSource, LoadReport};
use crate::keys::KeyCombination;
use crate::model::{
    Action, AppearanceConfig, BarConfig, Config, Direction, Keybinding, PowerConfig, Terminal,
};
use crate::{parse, validate};

/// Suffix appended to the config file name for the last-known-good backup
/// (`config.toml` → `config.toml.bak`).
pub const BACKUP_SUFFIX: &str = "bak";

/// Environment variable that selects the config file for both the WM and GUI.
pub const CONFIG_PATH_ENV_VAR: &str = "I3NEU_CONFIG_PATH";

/// Default config file path via XDG (`~/.config/i3neu/config.toml` on Linux).
///
/// Returns `None` if no platform-appropriate config directory exists.
pub fn default_config_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "i3neu")
        .map(|dirs| dirs.config_dir().join("config.toml"))
}

/// Resolve the config path: explicit argument → environment → XDG default.
///
/// The WM and the GUI call this same resolver, so setting
/// `I3NEU_CONFIG_PATH` makes both processes edit and reload the same file.
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    resolve_config_path_from(
        explicit,
        std::env::var_os(CONFIG_PATH_ENV_VAR).map(PathBuf::from),
        default_config_path(),
    )
}

fn resolve_config_path_from(
    explicit: Option<&Path>,
    environment: Option<PathBuf>,
    default: Option<PathBuf>,
) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| environment.filter(|path| !path.as_os_str().is_empty()))
        .or(default)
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
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+d".to_string(),
                    action: Action::Exec {
                        command: "rofi -show drun".to_string(),
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+q".to_string(),
                    action: Action::Kill,
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Left".to_string(),
                    action: Action::Focus {
                        direction: Direction::Left,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Right".to_string(),
                    action: Action::Focus {
                        direction: Direction::Right,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Up".to_string(),
                    action: Action::Focus {
                        direction: Direction::Up,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Down".to_string(),
                    action: Action::Focus {
                        direction: Direction::Down,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+r".to_string(),
                    action: Action::Reload,
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Shift+Left".to_string(),
                    action: Action::Move {
                        direction: Direction::Left,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Shift+Right".to_string(),
                    action: Action::Move {
                        direction: Direction::Right,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Shift+Up".to_string(),
                    action: Action::Move {
                        direction: Direction::Up,
                    },
                    protected: true,
                },
                Keybinding {
                    keys: "Mod4+Shift+Down".to_string(),
                    action: Action::Move {
                        direction: Direction::Down,
                    },
                    protected: true,
                },
                // The configuration editor. The command is the installed
                // `config` binary (see crates/gui), which starts the same
                // `i3neu-gui` application the user gets from a terminal, so
                // both entry points are one program and one config file.
                Keybinding {
                    keys: "Mod4+Shift+c".to_string(),
                    action: Action::Spawn {
                        command: "config".to_string(),
                    },
                    protected: true,
                },
            ];
            // Add workspace switch keybindings (Mod4+1..9)
            for i in 1..=9 {
                bindings.push(Keybinding {
                    keys: format!("Mod4+{i}"),
                    action: Action::Workspace { number: i },
                    protected: true,
                });
                bindings.push(Keybinding {
                    keys: format!("Mod4+Shift+{i}"),
                    action: Action::MoveToWorkspace { number: i },
                    protected: true,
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

/// The key string of the built-in configuration-editor shortcut.
///
/// `Mod4+Shift+c` is `Super+Shift+C`. The default config binds it to the
/// `config` command, so the shortcut and the terminal command open the same
/// editor.
pub const GUI_SHORTCUT_KEYS: &str = "Mod4+Shift+c";

/// The built-in binding for the configuration-editor shortcut.
fn gui_shortcut_binding() -> Keybinding {
    Keybinding {
        keys: GUI_SHORTCUT_KEYS.to_string(),
        action: Action::Spawn {
            command: "config".to_string(),
        },
        protected: true,
    }
}

/// The built-in keybindings that an existing config may still be missing.
///
/// The first-run config contains the full default set; this list holds the
/// bindings that were added to the defaults after older config files were
/// written.
fn default_keybindings_to_merge() -> Vec<Keybinding> {
    vec![gui_shortcut_binding()]
}

/// Compare the effective key combination of two bindings.
///
/// Bindings are duplicates when their parsed combinations are equal (the
/// same rule config validation uses). If a `keys` string does not parse,
/// fall back to the raw string comparison.
fn same_combination(a: &Keybinding, b: &Keybinding) -> bool {
    match (
        KeyCombination::parse(&a.keys),
        KeyCombination::parse(&b.keys),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.keys == b.keys,
    }
}

/// Add the built-in default keybindings that an existing config may lack.
///
/// This is an in-memory migration: the config file is never rewritten, so a
/// broken config on disk is never overwritten by a partial write.
///
/// Conflict policy (documented in the README):
/// - If a binding for the same effective combination already exists, nothing
///   is added and nothing is changed. The user's binding wins, even when it
///   uses the combination for a different action.
/// - Otherwise the built-in binding is appended, after the user's bindings.
/// - The function is idempotent: loading the same config again does not add
///   another copy.
pub fn ensure_default_keybindings(config: &mut Config) {
    for binding in default_keybindings_to_merge() {
        if !config
            .keybindings
            .iter()
            .any(|existing| same_combination(existing, &binding))
        {
            config.keybindings.push(binding);
        }
    }
}

/// Load a config with the full fallback chain.
///
/// Never fails: on total failure the built-in default is returned. The
/// returned [`LoadReport`] records which source was used and any errors, for
/// logging and `config --check`.
pub fn load_with_fallback(primary: &Path, backup: Option<&Path>) -> (Config, LoadReport) {
    let primary_result = parse::load(primary);
    let primary_error = primary_result.as_ref().err().map(|e| e.to_string());

    if let Ok(mut config) = primary_result {
        // In-memory migration: an existing config may predate the built-in
        // default keybindings. The file is not rewritten.
        ensure_default_keybindings(&mut config);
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
            Ok(mut config) => {
                // In-memory migration, same as for the primary config.
                ensure_default_keybindings(&mut config);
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
/// The config is serialized to the native i3neu syntax (see [`crate::syntax`])
/// so that changes take effect immediately without a restart.
///
/// Steps:
/// 1. validate the config (never write an invalid config)
/// 2. serialize to native syntax
/// 3. copy the existing file to the backup path (if a primary exists)
/// 4. write the new content to a temporary file in the same directory
/// 5. move the temporary file over the target (atomic on Unix)
pub fn save_atomic(config: &Config, path: &Path, backup: Option<&Path>) -> Result<(), ConfigError> {
    validate::validate(config)?;
    let text = crate::syntax::to_native_string(config)?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    // Backup the current good version before overwriting. A malformed or
    // otherwise invalid primary must never replace a known-good backup with
    // unusable data.
    if let (Some(backup_path), true) = (backup, path.exists())
        && crate::parse::load(path).is_ok()
    {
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
/// the full default configuration in the native i3neu syntax, with comments
/// explaining each section.
/// Returns `Ok(())` on success, or an error if the file could not be written.
pub fn create_first_run_config(path: &Path) -> Result<(), ConfigError> {
    let config = default_config();
    let text = crate::syntax::to_native_string(&config)?;

    // Prepend a header comment explaining the first-run config.
    let header = r#"# i3neu — first-run configuration
# This file was created automatically on first start.
# Edit it to customize your keybindings, terminal, bar, etc.
# Lines starting with '#' are comments.
# `## name` opens a section; `-----` separates sections.
# `key = value` sets a setting; `mod + key => action` binds a key.
# Run `i3neu config check` to validate changes.
# See https://github.com/krissy132/i3_rust for documentation.

"#;
    let text = header.to_string() + &text;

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
    use crate::keys::KeyCombination;
    use crate::model::{MovementAxes, SplitMode};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("i3neu-config-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Write a minimal valid config file and return its path.
    fn write_minimal_config(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("write config file");
        path
    }

    fn count_shortcut_bindings(config: &Config) -> usize {
        config
            .keybindings
            .iter()
            .filter(|b| b.keys == GUI_SHORTCUT_KEYS)
            .count()
    }

    #[test]
    fn an_old_config_without_the_shortcut_gets_it() {
        // A config file from before the GUI shortcut was added.
        let dir = temp_dir("migrate-shortcut-missing");
        let primary =
            write_minimal_config(&dir, "config.toml", "[terminal]\ncommand = \"alacritty\"\n");

        let (config, report) = load_with_fallback(&primary, None);
        assert_eq!(report.source, ConfigSource::Primary);
        assert_eq!(count_shortcut_bindings(&config), 1);
        let binding = config
            .keybindings
            .iter()
            .find(|b| b.keys == GUI_SHORTCUT_KEYS)
            .expect("the shortcut must be added");
        assert_eq!(
            binding.action,
            Action::Spawn {
                command: "config".to_string()
            }
        );
        // The merged config must still be valid.
        assert!(validate::validate(&config).is_ok());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_config_gets_the_shortcut() {
        // A first-run style config that already contains the full default
        // set must not gain a second copy.
        let dir = temp_dir("migrate-shortcut-present");
        let config = default_config();
        let path = dir.join("config.toml");
        save_atomic(&config, &path, None).expect("save default config");

        let (loaded, report) = load_with_fallback(&path, None);
        assert_eq!(report.source, ConfigSource::Primary);
        assert_eq!(count_shortcut_bindings(&loaded), 1);
        assert_eq!(loaded.keybindings.len(), config.keybindings.len());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_existing_shortcut_is_not_duplicated() {
        let dir = temp_dir("migrate-shortcut-existing");
        let primary = write_minimal_config(
            &dir,
            "config.toml",
            "[terminal]\ncommand = \"alacritty\"\n\n[[keybinding]]\nkeys = \"Mod4+Shift+c\"\naction = { type = \"spawn\", command = \"config\" }\n",
        );

        let (config, _) = load_with_fallback(&primary, None);
        assert_eq!(count_shortcut_bindings(&config), 1);
        assert_eq!(config.keybindings.len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_user_binding_for_the_shortcut_is_kept() {
        // The user uses Super+Shift+C for their own action: the built-in
        // binding must not replace it.
        let dir = temp_dir("migrate-shortcut-owned");
        let primary = write_minimal_config(
            &dir,
            "config.toml",
            "[terminal]\ncommand = \"alacritty\"\n\n[[keybinding]]\nkeys = \"Mod4+Shift+c\"\naction = { type = \"kill\" }\n",
        );

        let (config, _) = load_with_fallback(&primary, None);
        let shortcuts: Vec<&Keybinding> = config
            .keybindings
            .iter()
            .filter(|b| b.keys == GUI_SHORTCUT_KEYS)
            .collect();
        assert_eq!(shortcuts.len(), 1, "no duplicate may appear");
        assert_eq!(
            shortcuts[0].action,
            Action::Kill,
            "the user's own action must win"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn repeated_loading_is_idempotent() {
        let dir = temp_dir("migrate-shortcut-idempotent");
        let primary =
            write_minimal_config(&dir, "config.toml", "[terminal]\ncommand = \"alacritty\"\n");

        for _ in 0..3 {
            let (config, _) = load_with_fallback(&primary, None);
            assert_eq!(count_shortcut_bindings(&config), 1);
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn other_user_keybindings_are_unchanged() {
        let dir = temp_dir("migrate-shortcut-other-bindings");
        let primary = write_minimal_config(
            &dir,
            "config.toml",
            "[terminal]\ncommand = \"alacritty\"\n\n[[keybinding]]\nkeys = \"Mod4+q\"\naction = { type = \"kill\" }\n\n[[keybinding]]\nkeys = \"Mod4+Shift+c\"\naction = { type = \"exec\", command = \"my-editor\" }\n",
        );

        let (config, _) = load_with_fallback(&primary, None);
        let keys: Vec<&str> = config.keybindings.iter().map(|b| b.keys.as_str()).collect();
        assert!(keys.contains(&"Mod4+q"));
        assert_eq!(keys.iter().filter(|k| **k == GUI_SHORTCUT_KEYS).count(), 1);
        let shortcut = config
            .keybindings
            .iter()
            .find(|b| b.keys == GUI_SHORTCUT_KEYS)
            .expect("shortcut present");
        assert_eq!(
            shortcut.action,
            Action::Exec {
                command: "my-editor".to_string()
            }
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_broken_config_is_not_overwritten() {
        let dir = temp_dir("migrate-shortcut-broken");
        let primary = dir.join("config.toml");
        std::fs::write(&primary, "!!! not toml").expect("write broken primary");
        let before = std::fs::read_to_string(&primary).expect("read broken");

        let (config, report) = load_with_fallback(&primary, None);
        assert_eq!(report.source, ConfigSource::Builtin);
        assert_eq!(
            std::fs::read_to_string(&primary).expect("still broken"),
            before,
            "the broken config file must not be rewritten"
        );
        // The built-in default (which already contains the shortcut) is used.
        assert!(count_shortcut_bindings(&config) >= 1);

        std::fs::remove_dir_all(&dir).ok();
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
    fn config_path_resolution_prefers_explicit_then_environment_then_default() {
        let explicit = PathBuf::from("/tmp/explicit.toml");
        let environment = PathBuf::from("/tmp/environment.toml");
        let default = PathBuf::from("/tmp/default.toml");

        assert_eq!(
            resolve_config_path_from(
                Some(&explicit),
                Some(environment.clone()),
                Some(default.clone())
            ),
            Some(explicit)
        );
        assert_eq!(
            resolve_config_path_from(None, Some(environment.clone()), Some(default.clone())),
            Some(environment)
        );
        assert_eq!(
            resolve_config_path_from(None, Some(PathBuf::new()), Some(default.clone())),
            Some(default)
        );
        assert_eq!(resolve_config_path_from(None, None, None), None);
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
    fn an_invalid_primary_never_replaces_a_valid_backup() {
        let dir = temp_dir("save-invalid-primary");
        let path = dir.join("config.toml");
        let backup = backup_path(&path);
        std::fs::write(&backup, "[terminal]\ncommand = \"kitty\"\n").expect("write valid backup");
        std::fs::write(&path, "!!! not toml").expect("write invalid primary");

        let mut replacement = default_config();
        replacement.terminal.command = "foot".to_string();
        save_atomic(&replacement, &path, Some(&backup)).expect("save valid replacement");

        let backed_up = parse::load(&backup).expect("the known-good backup must survive");
        assert_eq!(backed_up.terminal.command, "kitty");
        let primary = parse::load(&path).expect("the replacement must be valid");
        assert_eq!(primary.terminal.command, "foot");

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
        // 13 base + 9 workspace switch + 9 move-to-workspace = 31 keybindings
        assert_eq!(config.keybindings.len(), 31);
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
        assert!(keys.contains(&"Mod4+Shift+c"));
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
    fn the_config_gui_shortcut_is_bound_by_default() {
        let config = default_config();
        let binding = config
            .keybindings
            .iter()
            .find(|binding| binding.keys == "Mod4+Shift+c")
            .expect("the default config must bind Mod4+Shift+c");
        assert_eq!(
            binding.action,
            Action::Spawn {
                command: "config".to_string()
            },
            "the shortcut must start the installed `config` terminal command, \
             which launches the same GUI as `i3neu-gui`"
        );
    }

    #[test]
    fn no_default_keybinding_collides_with_the_gui_shortcut() {
        // `Super+Shift+C` must stay free in the built-in defaults: a collision
        // would be resolved by "first binding wins", silently dropping the GUI
        // shortcut for the users who never touched their config.
        let config = default_config();
        let shortcut = KeyCombination::parse("Mod4+Shift+c").expect("valid combination");
        let mut collisions = config
            .keybindings
            .iter()
            .filter(|binding| KeyCombination::parse(&binding.keys).as_ref() == Ok(&shortcut))
            .map(|binding| binding.keys.clone());
        assert_eq!(collisions.next().as_deref(), Some("Mod4+Shift+c"));
        assert_eq!(
            collisions.next(),
            None,
            "another default binding uses the same effective combination"
        );
    }

    #[test]
    fn every_default_keybinding_is_a_distinct_combination() {
        // The whole default set is conflict-free, not just the GUI shortcut.
        let config = default_config();
        let mut seen: Vec<KeyCombination> = Vec::new();
        for binding in &config.keybindings {
            let combination = KeyCombination::parse(&binding.keys)
                .unwrap_or_else(|err| panic!("{} is not bindable: {err}", binding.keys));
            assert!(
                !seen.contains(&combination),
                "{} is bound more than once in the default config",
                binding.keys
            );
            seen.push(combination);
        }
        assert_eq!(seen.len(), config.keybindings.len());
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
        assert!(content.contains("## appearance"));
        assert!(content.contains("## keybinds"));
        assert!(content.contains("Mod4+Return => spawn"));
        assert!(content.contains("Mod4+q => kill"));
        assert!(content.contains("-----"));

        // Verify it parses and validates
        let (config, report) = load_with_fallback(&path, None);
        assert_eq!(report.source, ConfigSource::Primary);
        assert!(validate::validate(&config).is_ok());
        assert_eq!(config.keybindings.len(), 31);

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
