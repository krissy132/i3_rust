//! Bidirectional synchronization between TOML and native-syntax config files.
//!
//! When either `config.toml` or `config.gor` changes, the sibling file is
//! rewritten in its own format so both always contain the same configuration.

use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::{fallback::save_atomic, parse};

/// Parse `changed_path` (auto-detects TOML vs native syntax) and write the
/// same configuration to `sibling_path` in the sibling's native format.
///
/// The format is chosen by file extension: `.toml` → TOML, anything else →
/// native i3neu syntax (see [`crate::syntax`]).
pub fn sync_sibling(changed_path: &Path, sibling_path: &Path) -> Result<(), ConfigError> {
    let config = parse::load(changed_path)?;

    let sibling_is_native = sibling_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext != "toml")
        .unwrap_or(false);

    if sibling_is_native {
        save_atomic(&config, sibling_path, None)
    } else {
        let text = toml::to_string_pretty(&config).map_err(|source| ConfigError::Write {
            path: sibling_path.to_path_buf(),
            source: std::io::Error::other(source.to_string()),
        })?;
        write_atomic_text(sibling_path, &text)
    }
}

/// Derive the native-syntax sibling path for a config file.
///
/// A `*.toml` file maps to the same name with a `.gor` extension. Any other
/// name gets `.gor` appended, so config paths whose suffix is not a plain
/// `toml` extension (for example test temp files) still get a unique sibling
/// instead of colliding on an unrelated shared path.
pub fn gor_sibling_path(config_path: &Path) -> PathBuf {
    if config_path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
        config_path.with_extension("gor")
    } else {
        let mut raw = config_path.as_os_str().to_os_string();
        raw.push(".gor");
        PathBuf::from(raw)
    }
}

/// Bring an existing pair of config files back in sync.
///
/// This is used at startup (and before the watcher starts) to reconcile edits
/// that happened while the WM was not running. When both files exist and
/// differ, a valid file wins over an invalid one; if both are valid, the newer
/// file (by modification time) wins. The chosen source is synchronized into
/// its sibling. Returns `Ok(true)` when a file was (re)written.
///
/// Missing files are recreated from their existing sibling when possible.
pub fn reconcile_existing(primary: &Path, sibling: &Path) -> Result<bool, ConfigError> {
    let primary_exists = primary.exists();
    let sibling_exists = sibling.exists();

    match (primary_exists, sibling_exists) {
        (false, false) => Ok(false),
        (true, false) => {
            sync_sibling(primary, sibling)?;
            Ok(true)
        }
        (false, true) => {
            sync_sibling(sibling, primary)?;
            Ok(true)
        }
        (true, true) => {
            let primary_bytes = std::fs::read(primary).map_err(|source| ConfigError::Read {
                path: primary.to_path_buf(),
                source,
            })?;
            let sibling_bytes = std::fs::read(sibling).map_err(|source| ConfigError::Read {
                path: sibling.to_path_buf(),
                source,
            })?;
            if primary_bytes == sibling_bytes {
                return Ok(false);
            }

            let primary_parsed = parse::load(primary);
            let sibling_parsed = parse::load(sibling);
            if let (Ok(primary_config), Ok(sibling_config)) = (&primary_parsed, &sibling_parsed)
                && primary_config == sibling_config
            {
                // Different formats/serializations of the same configuration
                // must not trigger a rewrite on every start.
                return Ok(false);
            }
            let primary_valid = primary_parsed.is_ok();
            let sibling_valid = sibling_parsed.is_ok();
            let source = match (primary_valid, sibling_valid) {
                (false, false) => return Ok(false),
                (true, false) => primary,
                (false, true) => sibling,
                (true, true) => {
                    if modified_at(sibling) > modified_at(primary) {
                        sibling
                    } else {
                        primary
                    }
                }
            };
            let target = if source == primary { sibling } else { primary };
            sync_sibling(source, target)?;
            Ok(true)
        }
    }
}

/// Modification time used as a tie-breaker; a missing timestamp sorts first so
/// the primary file wins ties.
fn modified_at(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Write `text` to `path` atomically (temp file + rename).
fn write_atomic_text(path: &Path, text: &str) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|source| ConfigError::Write {
        path: tmp.clone(),
        source,
    })?;

    #[cfg(unix)]
    let move_result = std::fs::rename(&tmp, path);
    #[cfg(not(unix))]
    let move_result = std::fs::remove_file(path)
        .or_else(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(err)
            }
        })
        .and_then(|_| std::fs::rename(&tmp, path));

    move_result.map_err(|source| {
        let _ = std::fs::remove_file(&tmp);
        ConfigError::Write {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("i3neu-config-watch-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn gor_sibling_path_replaces_a_toml_extension_but_appends_otherwise() {
        assert_eq!(
            gor_sibling_path(Path::new("/tmp/config.toml")),
            PathBuf::from("/tmp/config.gor")
        );
        assert_eq!(
            gor_sibling_path(Path::new("/tmp/config")),
            PathBuf::from("/tmp/config.gor")
        );
        // A description-suffixed temp name like `config.toml-123-0` is not a
        // plain `.toml` extension and must not collide with `config.gor`.
        assert_eq!(
            gor_sibling_path(Path::new("/tmp/config.toml-123-0")),
            PathBuf::from("/tmp/config.toml-123-0.gor")
        );
    }

    #[test]
    fn sync_toml_to_native() {
        let dir = temp_dir("toml-to-native");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        std::fs::write(&toml, "[terminal]\ncommand = \"kitty\"\n").unwrap();

        sync_sibling(&toml, &gor).expect("sync toml → gor");

        let content = std::fs::read_to_string(&gor).expect("read gor");
        assert!(content.contains("command = kitty"));
        assert!(content.contains("## terminal"));
    }

    #[test]
    fn sync_first_run_to_native_keeps_commented_bar_defaults() {
        let dir = temp_dir("first-run-to-native");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        crate::create_first_run_config(&toml).expect("first-run config");

        sync_sibling(&toml, &gor).expect("sync first-run toml → gor");

        let content = std::fs::read_to_string(&gor).expect("read gor");
        let bar_block = content
            .split("## bar\n")
            .nth(1)
            .and_then(|rest| rest.split("-----").next())
            .expect("bar section");
        assert!(!bar_block.trim().is_empty());
        assert!(bar_block.lines().all(|line| line.starts_with('#')));
        assert!(bar_block.contains("# workspaces 0"));
        assert!(bar_block.contains("# clock 0"));
        assert!(bar_block.contains("# padding_bottom = 2"));
    }

    #[test]
    fn sync_native_to_toml() {
        let dir = temp_dir("native-to-toml");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        std::fs::write(&gor, "## terminal\ncommand = alacritty\n-----\n").unwrap();

        sync_sibling(&gor, &toml).expect("sync gor → toml");

        let content = std::fs::read_to_string(&toml).expect("read toml");
        assert!(content.contains("command = \"alacritty\""));
        assert!(content.contains("[terminal]"));
        let reparsed = crate::parse::load(&toml).expect("written TOML must be loadable");
        assert_eq!(reparsed.terminal.command, "alacritty");
    }

    #[test]
    fn reconcile_uses_newer_valid_sibling_after_offline_edit() {
        let dir = temp_dir("reconcile-offline-sibling");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        std::fs::write(&toml, "[terminal]\ncommand = \"old\"\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&gor, "## terminal\ncommand = newer\n-----\n").unwrap();

        assert!(reconcile_existing(&toml, &gor).expect("reconcile"));
        let primary = crate::parse::load(&toml).expect("reload primary");
        assert_eq!(primary.terminal.command, "newer");
        let sibling = crate::parse::load(&gor).expect("reload sibling");
        assert_eq!(sibling.terminal.command, "newer");
    }

    #[test]
    fn reconcile_prefers_a_valid_file_over_a_broken_one() {
        let dir = temp_dir("reconcile-broken-primary");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        std::fs::write(&toml, "[terminal\nbroken").unwrap();
        std::fs::write(&gor, "## terminal\ncommand = good\n-----\n").unwrap();

        assert!(reconcile_existing(&toml, &gor).expect("reconcile"));
        let primary = crate::parse::load(&toml).expect("primary repaired from gor");
        assert_eq!(primary.terminal.command, "good");
    }

    #[test]
    fn reconcile_does_not_rewrite_identical_files() {
        let dir = temp_dir("reconcile-identical");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        let content = "[terminal]\ncommand = \"same\"\n";
        std::fs::write(&toml, content).unwrap();
        std::fs::write(&gor, content).unwrap();
        let before = std::fs::read(&toml).unwrap();

        assert!(!reconcile_existing(&toml, &gor).expect("reconcile"));
        assert_eq!(std::fs::read(&toml).unwrap(), before);
    }

    #[test]
    fn reconcile_does_not_rewrite_equivalent_toml_and_native_files() {
        let dir = temp_dir("reconcile-equivalent");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        std::fs::write(&toml, "[terminal]\ncommand = \"xterm\"\n").unwrap();
        std::fs::write(&gor, "## terminal\ncommand = xterm\n-----\n").unwrap();
        let before_toml = std::fs::read(&toml).unwrap();
        let before_gor = std::fs::read(&gor).unwrap();

        assert!(!reconcile_existing(&toml, &gor).expect("reconcile"));
        assert_eq!(std::fs::read(&toml).unwrap(), before_toml);
        assert_eq!(std::fs::read(&gor).unwrap(), before_gor);
    }

    #[test]
    fn sync_preserves_power_settings_in_both_directions() {
        let dir = temp_dir("power-sync");
        let toml = dir.join("config.toml");
        let gor = dir.join("config.gor");
        std::fs::write(
            &toml,
            "[terminal]\ncommand = \"xterm\"\n\n[power]\ndpms = false\nstandby_after = 0\nsuspend_after = 120\noff_after = 240\n",
        )
        .unwrap();

        sync_sibling(&toml, &gor).expect("sync toml → gor");
        let native = std::fs::read_to_string(&gor).expect("read gor");
        assert!(native.contains("## power"));
        assert!(native.contains("dpms = false"));
        assert!(native.contains("standby_after = 0"));
        assert!(native.contains("suspend_after = 120"));
        assert!(native.contains("off_after = 240"));

        std::fs::write(
            &gor,
            "## terminal\ncommand = xterm\n-----\n\n## power\ndpms = true\nstandby_after = 10\nsuspend_after = 20\noff_after = 30\n-----\n",
        )
        .unwrap();
        sync_sibling(&gor, &toml).expect("sync gor → toml");
        let toml_text = std::fs::read_to_string(&toml).expect("read toml");
        assert!(toml_text.contains("[power]"));
        assert!(toml_text.contains("dpms = true"));
        assert!(toml_text.contains("standby_after = 10"));
        assert!(toml_text.contains("suspend_after = 20"));
        assert!(toml_text.contains("off_after = 30"));
    }
}
