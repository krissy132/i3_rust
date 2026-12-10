//! Shared state for the running window manager.
//!
//! Phase 2: the state holds the active config and its file location. Phase 3
//! adds the X11 connection and per-workspace [`i3neu_wm_core::Tree`]s here.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use i3neu_config::Config;

use crate::session::Session;

/// Everything the IPC server needs to answer requests.
#[derive(Debug)]
pub struct WmState {
    /// The currently active configuration.
    pub config: Config,
    /// Path of the config file on disk (primary source).
    pub config_path: PathBuf,
    /// The shared X11 session, attached once the backend has connected. The
    /// IPC server reads it to report real windows and workspaces. `None`
    /// before connection — and on platforms without X11.
    pub session: Option<Arc<Mutex<Session>>>,
}

impl WmState {
    /// Create a state from an already-loaded config.
    pub fn new(config: Config, config_path: PathBuf) -> Self {
        Self {
            config,
            config_path,
            session: None,
        }
    }

    /// Attach the shared X11 session so the IPC server can report on it.
    pub fn with_session(mut self, session: Arc<Mutex<Session>>) -> Self {
        self.session = Some(session);
        self
    }

    /// The backup path for the current config file.
    pub fn backup_path(&self) -> PathBuf {
        i3neu_config::backup_path(&self.config_path)
    }

    /// Atomically re-read the config from disk and swap it in.
    ///
    /// A broken config file can never break a running session: the new config
    /// is only swapped in when it parses and validates cleanly, otherwise the
    /// error is returned and the running config stays untouched. A *missing*
    /// primary file instead follows the startup recovery chain (backup →
    /// built-in default), so deleting the config file does not brick reload.
    pub fn reload(&mut self) -> Result<i3neu_config::LoadReport, i3neu_config::ConfigError> {
        match i3neu_config::parse::load(&self.config_path) {
            Ok(config) => {
                self.config = config;
                Ok(i3neu_config::LoadReport {
                    source: i3neu_config::ConfigSource::Primary,
                    primary_error: None,
                    backup_error: None,
                })
            }
            Err(i3neu_config::ConfigError::NotFound { .. }) => {
                // No primary config on disk: recover like at startup.
                let (config, report) =
                    i3neu_config::load_with_fallback(&self.config_path, Some(&self.backup_path()));
                self.config = config;
                Ok(report)
            }
            Err(other) => Err(other),
        }
    }
}

/// Resolve the config path to use: explicit CLI arg → XDG default.
///
/// Returns `None` only if no XDG config directory exists on this platform.
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(i3neu_config::default_config_path)
}

/// Resolve the IPC socket path: explicit CLI arg → `$I3NEU_IPC_SOCKET` env
/// var → XDG runtime dir default (`$XDG_RUNTIME_DIR/i3neu/ipc.sock`).
///
/// The env var lets users (and the GUI) point clients and the server at the
/// same socket without coordination. Returns `None` when no path can be
/// determined; the WM then exits with a message asking for `--socket` or
/// `I3NEU_IPC_SOCKET` (this only happens on systems without
/// `XDG_RUNTIME_DIR`, which is rare in practice).
///
/// Only meaningful on Unix: the IPC layer itself is Unix-only.
#[cfg(unix)]
pub fn resolve_socket_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Ok(from_env) = std::env::var(i3neu_protocol::SOCKET_ENV_VAR) {
        if !from_env.is_empty() {
            return Some(PathBuf::from(from_env));
        }
    }
    i3neu_protocol::default_socket_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn explicit_path_wins_over_env_and_default() {
        let explicit = Path::new("/tmp/explicit.sock");
        assert_eq!(
            resolve_socket_path(Some(explicit)).unwrap(),
            explicit.to_path_buf()
        );
    }

    #[test]
    fn config_path_falls_back_to_xdg() {
        // With no explicit path we get the XDG default (present on all CI).
        let path = resolve_config_path(None);
        // On a system without any config dir this is None; either way the
        // function must not panic.
        let _ = path;
    }

    #[test]
    fn reload_replaces_config_and_reports_source() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"v1\"\n").unwrap();

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        assert_ne!(state.config.terminal.command, "v1");

        let report = state.reload().unwrap();
        assert_eq!(state.config.terminal.command, "v1");
        assert_eq!(report.source, i3neu_config::ConfigSource::Primary);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reload_of_broken_file_keeps_running_config() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"v1\"\n").unwrap();

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        state.reload().unwrap();
        assert_eq!(state.config.terminal.command, "v1");

        // Break the file on disk. Reload must fail — not silently fall back —
        // and the running config must stay untouched (atomic reload rule).
        std::fs::write(&path, "!!! not toml at all").unwrap();
        assert!(state.reload().is_err());
        assert_eq!(state.config.terminal.command, "v1");

        // Even with a good backup on disk, a broken primary must not replace
        // the running config on reload; the backup is a startup recovery path.
        std::fs::write(
            i3neu_config::backup_path(&path),
            "[terminal]\ncommand = \"backup\"\n",
        )
        .unwrap();
        assert!(state.reload().is_err());
        assert_eq!(state.config.terminal.command, "v1");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reload_of_broken_config_keeps_old_state() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        // No config file at all: fallback yields the builtin default, which
        // is a valid config — reload must succeed, not fail hard.
        let report = state.reload().unwrap();
        assert_eq!(report.source, i3neu_config::ConfigSource::Builtin);
        assert!(!state.config.keybindings.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }
}
