//! Bridge between the GUI and the config file / running WM.
//!
//! Responsibilities:
//! - Load the current config from disk (via [`i3neu_config`]).
//! - Validate and round-trip the config before saving it atomically.
//! - Send an IPC `ReloadConfig` request to a running WM so changes apply
//!   immediately.
//!
//! All errors are surfaced as [`ConfigBridgeError`] so the GUI can show them
//! to the user instead of panicking.

use std::path::{Path, PathBuf};
use std::time::Duration;

use i3neu_config::{Config, ConfigError};
use i3neu_protocol::{Reply, Request, socket::connect};
use thiserror::Error;

/// Errors that can occur while bridging config and WM.
#[derive(Debug, Error)]
pub enum ConfigBridgeError {
    #[error("failed to parse config: {0}")]
    Parse(String),
    #[error("invalid configuration: {0}")]
    Validation(String),
    #[error("configuration did not survive the TOML round-trip: {0}")]
    RoundTrip(String),
    #[error("failed to write config file: {0}")]
    Write(String),
    #[error("IPC error: {0}")]
    Ipc(String),
    #[error("no running WM found (IPC socket not reachable)")]
    WmNotRunning,
}

/// Result type for config bridge operations.
pub type ConfigBridgeResult<T> = Result<T, ConfigBridgeError>;

/// Path to the config file, resolved exactly like the window manager resolves
/// it: `$I3NEU_CONFIG_PATH` → XDG default.
///
/// The GUI must edit the file the WM is running with, so it uses the shared
/// resolver instead of the bare XDG default: whichever way the user points the
/// WM at a config file (`--config`, or `I3NEU_CONFIG_PATH` for both processes),
/// the editor opens the same one.
pub fn default_config_path() -> Option<PathBuf> {
    i3neu_config::fallback::resolve_config_path(None)
}

/// Path to the backup file for a given config path.
pub fn backup_path(config_path: &std::path::Path) -> PathBuf {
    i3neu_config::fallback::backup_path(config_path)
}

/// Validate a configuration with the same bindable-key rule as the WM.
///
/// A typo such as `Mod4+Retrun`, or a modifier key used as the key part of a
/// combination, can never produce a grab. Rejecting it in the GUI prevents a
/// successful save message for a binding that would silently never fire.
fn validate_gui_config(config: &Config) -> Result<(), ConfigError> {
    i3neu_config::validate_with_key_names(config, |name| {
        i3neu_config::lookup_bindable(name).is_some()
    })
}

/// Save `config` atomically to `path`, keeping a backup at `backup_path`.
///
/// The config is validated and serialized/reparsed before anything is
/// written. This gives the GUI a precise error for malformed edits and
/// guarantees that the value it saved is the value that can be loaded again.
pub fn save_config(
    config: &Config,
    path: &std::path::Path,
    backup_path: Option<&std::path::Path>,
) -> ConfigBridgeResult<()> {
    validate_gui_config(config)
        .map_err(|error| ConfigBridgeError::Validation(error.to_string()))?;

    let text = config.to_toml_string().map_err(|error| {
        ConfigBridgeError::Write(format!("failed to serialize config: {error}"))
    })?;
    let reparsed = Config::from_toml_str(&text).map_err(|error| {
        ConfigBridgeError::Parse(format!("generated TOML could not be parsed: {error}"))
    })?;
    validate_gui_config(&reparsed)
        .map_err(|error| ConfigBridgeError::Validation(error.to_string()))?;
    if &reparsed != config {
        return Err(ConfigBridgeError::RoundTrip(
            "one or more fields changed while serializing the config".to_string(),
        ));
    }

    i3neu_config::fallback::save_atomic(config, path, backup_path).map_err(|error| match error {
        ConfigError::Write { .. } | ConfigError::Backup { .. } | ConfigError::Serialize(_) => {
            ConfigBridgeError::Write(error.to_string())
        }
        _ => ConfigBridgeError::Validation(error.to_string()),
    })
}

/// Send an IPC `ReloadConfig` request to the running WM.
///
/// The socket path uses the same resolver as the WM and CLI clients: an
/// explicit path, then `$I3NEU_IPC_SOCKET`, then the XDG runtime default.
/// Returns `Ok` when the WM replies `Ok`. Returns
/// [`ConfigBridgeError::WmNotRunning`] if no socket path can be determined or
/// the socket cannot be reached.
pub fn reload_wm() -> ConfigBridgeResult<()> {
    reload_wm_with_resolver(|| i3neu_protocol::socket::resolve_socket_path(None))
}

/// Resolve a socket path and send the reload request through it.
///
/// Keeping resolution separate makes the request path testable without
/// mutating process-global environment variables while other tests run.
fn reload_wm_with_resolver(resolve: impl FnOnce() -> Option<PathBuf>) -> ConfigBridgeResult<()> {
    let Some(socket_path) = resolve() else {
        return Err(ConfigBridgeError::WmNotRunning);
    };
    reload_wm_at(&socket_path)
}

/// Upper bound for each blocking IPC operation. Saving remains synchronous in
/// the GUI, so an unresponsive WM must not be able to freeze the editor.
const RELOAD_IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Send a reload request to the WM listening at `socket_path`.
fn reload_wm_at(socket_path: &Path) -> ConfigBridgeResult<()> {
    reload_wm_at_with_timeout(socket_path, RELOAD_IPC_TIMEOUT)
}

fn reload_wm_at_with_timeout(socket_path: &Path, timeout: Duration) -> ConfigBridgeResult<()> {
    let mut conn = connect(socket_path).map_err(|_| ConfigBridgeError::WmNotRunning)?;
    conn.set_read_timeout(Some(timeout))
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot set read timeout: {e}")))?;
    conn.set_write_timeout(Some(timeout))
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot set write timeout: {e}")))?;

    let json = serde_json::to_string(&Request::ReloadConfig)
        .map_err(|e| ConfigBridgeError::Ipc(format!("cannot encode request: {e}")))?;

    // `write_line` owns framing; passing an unterminated payload avoids an
    // empty second request on the WM's next read.
    conn.write_line(&json)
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
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("i3neu-gui-{name}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        path
    }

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

    #[test]
    fn reload_uses_the_resolved_custom_socket() {
        let dir = temp_dir("reload-custom-socket");
        let path = dir.join("custom.sock");
        let server = i3neu_protocol::socket::Server::bind(&path).expect("bind test socket");
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().expect("accept GUI reload request");
            let line = conn.read_line().expect("read GUI reload request");
            let request: Request =
                serde_json::from_str(line.expect("GUI closed without a request").trim())
                    .expect("decode GUI reload request");
            assert_eq!(request, Request::ReloadConfig);
            let reply = serde_json::to_string(&Reply::Ok).expect("encode WM reply");
            conn.write_line(&reply).expect("write WM reply");
        });

        reload_wm_with_resolver(|| Some(path)).expect("reload through custom socket");
        handle.join().expect("WM test thread panicked");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reload_sends_exactly_one_request_without_a_blank_second_request() {
        let dir = temp_dir("reload-single-request");
        let path = dir.join("single-request.sock");
        let server = i3neu_protocol::socket::Server::bind(&path).expect("bind test socket");
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().expect("accept GUI reload request");
            let line = conn
                .read_line()
                .expect("read GUI reload request")
                .expect("GUI closed without a request");
            let request: Request =
                serde_json::from_str(line.trim()).expect("decode GUI reload request");
            assert_eq!(request, Request::ReloadConfig);

            let reply = serde_json::to_string(&Reply::Ok).expect("encode WM reply");
            conn.write_line(&reply).expect("write WM reply");

            // Once the reply is consumed, the GUI drops its connection. A
            // second line here would be the empty request caused by passing an
            // already-newline-terminated payload to `write_line`.
            assert_eq!(
                conn.read_line().expect("check for an extra request"),
                None,
                "reload must send one JSON request followed by EOF, not a blank line"
            );
        });

        reload_wm_at(&path).expect("reload through test socket");
        handle.join().expect("WM test thread panicked");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reload_times_out_when_the_server_accepts_but_never_replies() {
        let dir = temp_dir("reload-read-timeout");
        let path = dir.join("nonreplying.sock");
        let server = i3neu_protocol::socket::Server::bind(&path).expect("bind test socket");
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().expect("accept GUI reload request");
            let line = conn
                .read_line()
                .expect("read GUI reload request")
                .expect("GUI closed without a request");
            let request: Request =
                serde_json::from_str(line.trim()).expect("decode GUI reload request");
            assert_eq!(request, Request::ReloadConfig);

            // Deliberately send no reply. Keeping the connection open until
            // EOF makes a successful client return impossible without a read
            // timeout, and avoids timing the test with a sleep.
            assert_eq!(conn.read_line().expect("wait for timed-out client"), None);
        });

        let error = reload_wm_at_with_timeout(&path, Duration::from_millis(50))
            .expect_err("a nonreplying server must hit the read timeout");
        assert!(matches!(&error, ConfigBridgeError::Ipc(_)));
        assert!(error.to_string().contains("cannot read reply"));

        handle.join().expect("WM test thread panicked");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reload_reports_a_missing_socket_as_not_running() {
        let dir = temp_dir("reload-missing-socket");
        let path = dir.join("missing.sock");
        let error = reload_wm_with_resolver(|| Some(path))
            .expect_err("a missing socket must not look like a running WM");
        assert!(matches!(error, ConfigBridgeError::WmNotRunning));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reload_reports_an_unreachable_socket_as_not_running() {
        let dir = temp_dir("reload-unreachable-socket");
        let path = dir.join("not-a-socket");
        std::fs::write(&path, b"not a unix socket").expect("write non-socket path");
        let error = reload_wm_with_resolver(|| Some(path))
            .expect_err("an unreachable socket must not look like a running WM");
        assert!(matches!(error, ConfigBridgeError::WmNotRunning));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn reload_reports_an_unavailable_standard_socket_as_not_running() {
        let error = reload_wm_with_resolver(|| None)
            .expect_err("a missing standard socket path must be reported");
        assert!(matches!(error, ConfigBridgeError::WmNotRunning));
    }

    #[test]
    fn valid_config_is_saved_and_survives_toml_roundtrip() {
        let dir = temp_dir("save-roundtrip");
        let path = dir.join("config.toml");
        let backup = backup_path(&path);

        let mut config = i3neu_config::fallback::default_config();
        config.terminal.command = "kitty".to_string();
        config.layout.split = i3neu_config::SplitMode::Stacked;
        config.layout.movement_axes = i3neu_config::MovementAxes::Swapped;
        let appearance = config.appearance.as_mut().expect("default appearance");
        appearance.focus_border_color = Some("#123456".to_string());
        appearance.cursor_image = Some("/tmp/cursor.png".to_string());
        let bar = config.bar.as_mut().expect("default bar");
        bar.height = 42;
        bar.enabled = false;

        save_config(&config, &path, Some(&backup)).expect("save valid config");

        let text = std::fs::read_to_string(&path).expect("read saved config");
        let parsed = Config::from_toml_str(&text).expect("parse saved config");
        assert_eq!(parsed, config);

        // A second save preserves the first version as the backup.
        let mut changed = config.clone();
        changed.terminal.command = "alacritty".to_string();
        save_config(&changed, &path, Some(&backup)).expect("save changed config");
        let backed_up = i3neu_config::parse::load(&backup).expect("load backup");
        assert_eq!(backed_up.terminal.command, "kitty");

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_ungrabbable_key_name_is_rejected_before_anything_is_written() {
        let dir = temp_dir("save-ungrabbable-key");
        let path = dir.join("config.toml");
        let mut config = i3neu_config::fallback::default_config();
        config.keybindings[0].keys = "Mod4+Retrun".to_string();

        let error = save_config(&config, &path, None).expect_err("unknown key must fail");
        assert!(matches!(error, ConfigBridgeError::Validation(_)));
        assert!(error.to_string().contains("Retrun"));
        assert!(!path.exists(), "invalid config must not be written");

        config.keybindings[0].keys = "Mod4+Shift_L".to_string();
        let error = save_config(&config, &path, None).expect_err("modifier key must fail");
        assert!(matches!(error, ConfigBridgeError::Validation(_)));
        assert!(!path.exists(), "invalid config must not be written");

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn invalid_config_is_rejected_before_anything_is_written() {
        let dir = temp_dir("save-invalid");
        let path = dir.join("config.toml");
        let mut config = i3neu_config::fallback::default_config();
        config.terminal.command = "   ".to_string();

        let error = save_config(&config, &path, None).expect_err("invalid config must fail");
        assert!(matches!(error, ConfigBridgeError::Validation(_)));
        assert!(error.to_string().contains("terminal"));
        assert!(!path.exists(), "invalid config must not be written");

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unsupported_config_sections_are_preserved_verbatim() {
        let dir = temp_dir("preserve-unsupported");
        let path = dir.join("config.toml");
        let mut config = i3neu_config::fallback::default_config();
        config.monitors = Some(vec![i3neu_config::model::Monitor {
            name: "DP-1".to_string(),
            primary: Some(true),
            x: Some(1920),
            y: Some(-100),
            width: None,
            height: None,
            scale: Some(1.5),
            mirror_mode: None,
        }]);
        config.power = Some(i3neu_config::model::PowerConfig {
            dpms: Some(false),
            standby_after: Some(10),
            suspend_after: Some(20),
            off_after: Some(30),
        });
        config
            .appearance
            .as_mut()
            .expect("default appearance")
            .background_image = Some("/tmp/background.png".to_string());

        save_config(&config, &path, None).expect("save config");
        let parsed = i3neu_config::parse::load(&path).expect("load saved config");
        assert_eq!(parsed, config);

        std::fs::remove_dir_all(dir).ok();
    }
}
