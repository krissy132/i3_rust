//! Bridge between the GUI and the config file / running WM.
//!
//! Responsibilities:
//! - Load the current config from disk (via [`i3neu_config`]).
//! - Save the config atomically (backup + validate-first).
//! - Send an IPC `ReloadConfig` request to a running WM so changes apply
//!   immediately.
//!
//! All errors are surfaced as [`ConfigBridgeError`] so the GUI can show them
//! to the user instead of panicking.

use std::path::PathBuf;

use i3neu_config::Config;
use i3neu_protocol::{Reply, Request, socket::connect};
use thiserror::Error;

/// Errors that can occur while bridging config and WM.
#[derive(Debug, Error)]
#[allow(dead_code)] // Variants will be used once IPC reload is wired up.
pub enum ConfigBridgeError {
    #[error("failed to read config file: {0}")]
    Read(std::io::Error),
    #[error("failed to parse config: {0}")]
    Parse(String),
    #[error("failed to write config file: {0}")]
    Write(String),
    #[error("IPC error: {0}")]
    Ipc(String),
    #[error("no running WM found (IPC socket not reachable)")]
    WmNotRunning,
}

/// Result type for config bridge operations.
pub type ConfigBridgeResult<T> = Result<T, ConfigBridgeError>;

/// Path to the default config file, resolved via XDG.
pub fn default_config_path() -> Option<PathBuf> {
    i3neu_config::fallback::default_config_path()
}

/// Path to the backup file for a given config path.
pub fn backup_path(config_path: &std::path::Path) -> PathBuf {
    i3neu_config::fallback::backup_path(config_path)
}

/// Load and validate a config from `path`.
#[allow(dead_code)] // Will be used when the GUI loads an existing config on startup.
pub fn load_config(path: &std::path::Path) -> ConfigBridgeResult<Config> {
    let config = i3neu_config::parse::load(path)
        .map_err(|e| ConfigBridgeError::Parse(format!("failed to parse config: {e}")))?;
    i3neu_config::validate::validate(&config)
        .map_err(|e| ConfigBridgeError::Parse(format!("validation failed: {e}")))?;
    Ok(config)
}

/// Save `config` atomically to `path`, keeping a backup at `backup_path`.
pub fn save_config(
    config: &Config,
    path: &std::path::Path,
    backup_path: Option<&std::path::Path>,
) -> ConfigBridgeResult<()> {
    i3neu_config::fallback::save_atomic(config, path, backup_path)
        .map_err(|e| ConfigBridgeError::Write(format!("failed to write config: {e}")))
}

/// Send an IPC `ReloadConfig` request to the running WM.
///
/// Returns `Ok` when the WM replies `Ok`. Returns [`ConfigBridgeError::WmNotRunning`]
/// if the socket cannot be reached.
pub fn reload_wm() -> ConfigBridgeResult<()> {
    let Some(socket_path) = i3neu_protocol::socket::default_socket_path() else {
        return Err(ConfigBridgeError::WmNotRunning);
    };

    let mut conn = connect(&socket_path)
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot connect to WM socket: {e}")))?;

    let json = serde_json::to_string(&Request::ReloadConfig)
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot encode request: {e}")))?;
    let line = json + "\n";

    conn.write_line(&line)
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot send request: {e}")))?;

    // Read one reply line.
    let reply_line = conn
        .read_line()
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot read reply: {e}")))?
        .ok_or(ConfigBridgeError::Ipc(
            "WM closed connection without reply".to_string(),
        ))?;

    let reply: Reply = serde_json::from_str(reply_line.trim())
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot parse reply: {e}")))?;

    match reply {
        Reply::Ok => Ok(()),
        Reply::Error { code, message } => Err(ConfigBridgeError::Ipc(format!(
            "WM error ({code}): {message}"
        ))),
        other => Err(ConfigBridgeError::Ipc(format!(
            "unexpected reply from WM: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_path_is_some_on_linux() {
        // On Linux with XDG, this should always return Some.
        let path = default_config_path();
        assert!(path.is_some(), "XDG config dir should exist");
        let p = path.unwrap();
        assert_eq!(p.file_name().unwrap(), "config.toml");
    }

    #[test]
    fn backup_path_uses_suffix() {
        let path = std::path::Path::new("/tmp/config.toml");
        let bak = backup_path(path);
        assert_eq!(bak, std::path::PathBuf::from("/tmp/config.toml.bak"));
    }
}
