//! IPC server: accepts client connections and answers requests.
//!
//! The request-handling logic lives in [`handle_request`], a pure function
//! over [`crate::state::WmState`] — fully testable on any platform. The
//! accept loop in [`serve`] is the thin, unix-only part.
//!
//! Robustness rules (see `AGENTS.md`): a malformed line is logged and
//! answered with an error reply, a disconnected client just ends its thread,
//! and a poisoned state mutex is recovered from instead of panicking — the
//! server never dies because of one bad client.

use i3neu_protocol::{Reply, Request};

#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use i3neu_protocol::encode_line;

use crate::state::WmState;

/// Handle one request against the current state.
///
/// Pure: no I/O beyond the config re-read performed by [`WmState::reload`].
pub fn handle_request(state: &mut WmState, request: Request) -> Reply {
    match request {
        Request::Ping => Reply::Pong {
            version: i3neu_protocol::PROTOCOL_VERSION,
        },
        Request::GetVersion => Reply::Version {
            version: i3neu_protocol::PROTOCOL_VERSION,
        },
        Request::GetWorkspaces => Reply::Workspaces {
            // Phase 3 wires real workspaces to the X11 event loop; until
            // then the WM reports an empty workspace list honestly.
            workspaces: Vec::new(),
        },
        Request::GetWindows { .. } => Reply::Windows {
            windows: Vec::new(),
        },
        Request::FocusWindow { .. } => not_yet("focus_window"),
        Request::MoveWindow { .. } => not_yet("move_window"),
        Request::ResizeWindow { .. } => not_yet("resize_window"),
        Request::ReloadConfig => match state.reload() {
            Ok(report) => {
                tracing::info!(?report.source, "config reloaded");
                Reply::Ok
            }
            Err(err) => Reply::error("reload_failed", err.to_string()),
        },
        Request::GetConfig => match state.config.to_toml_string() {
            Ok(toml) => Reply::Config { toml },
            Err(err) => Reply::error("config_serialize_failed", err.to_string()),
        },
    }
}

fn not_yet(feature: &str) -> Reply {
    Reply::error(
        "not_implemented",
        format!("{feature} requires the X11 backend (Phase 3)"),
    )
}

/// Serve requests from clients on the Unix socket at `path`.
///
/// Each connection is handled on its own detached thread; this function only
/// returns on a fatal accept-loop error (which it logs and retries around —
/// in practice it runs until the process exits).
#[cfg(unix)]
pub fn serve(state: WmState, path: &Path) -> std::io::Result<()> {
    let server = i3neu_protocol::socket::Server::bind(path)?;
    tracing::info!(path = %server.path().display(), "IPC server listening");

    let state = std::sync::Arc::new(std::sync::Mutex::new(state));

    loop {
        match server.accept() {
            Ok(conn) => {
                let state = std::sync::Arc::clone(&state);
                // Detached thread: connection threads must never bring the
                // server down, and there is nothing to join.
                std::thread::spawn(move || handle_connection(conn, state));
            }
            Err(err) => {
                tracing::error!(?err, "IPC accept failed; continuing");
            }
        }
    }
}

#[cfg(unix)]
fn handle_connection(
    mut conn: i3neu_protocol::socket::Conn,
    state: std::sync::Arc<std::sync::Mutex<WmState>>,
) {
    while let Ok(Some(line)) = conn.read_line() {
        let reply = match i3neu_protocol::decode_request(&line) {
            Ok(request) => {
                let mut guard = match state.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        // A panic in another handler poisoned the lock;
                        // recover the state instead of dying.
                        tracing::error!("state mutex poisoned; recovering");
                        poisoned.into_inner()
                    }
                };
                handle_reply(&handle_request(&mut guard, request))
            }
            Err(err) => {
                tracing::warn!(?err, "malformed IPC line; ignoring");
                handle_reply(&Reply::error("bad_request", err.to_string()))
            }
        };
        if conn.write_line(&reply).is_err() {
            break; // Client disconnected.
        }
    }
}

/// Serialize a reply; a `Reply` is always serializable, so a failure here is
/// a programming bug — but we still log instead of panicking (the event loop
/// must never panic, and this runs on a client thread anyway).
#[cfg(unix)]
fn handle_reply(reply: &Reply) -> String {
    match encode_line(reply) {
        Ok(line) => line,
        Err(err) => {
            tracing::error!(?err, "failed to serialize IPC reply");
            String::from(
                "{\"type\":\"error\",\"code\":\"internal\",\"message\":\"serialization failed\"}\n",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use i3neu_protocol::Direction;

    fn state() -> WmState {
        WmState::new(
            i3neu_config::default_config(),
            std::env::temp_dir().join("i3neu-wm-test-config.toml"),
        )
    }

    #[test]
    fn ping_and_version_answer() {
        let mut state = state();
        assert!(matches!(
            handle_request(&mut state, Request::Ping),
            Reply::Pong { version: 1 }
        ));
        assert!(matches!(
            handle_request(&mut state, Request::GetVersion),
            Reply::Version { version: 1 }
        ));
    }

    #[test]
    fn workspaces_and_windows_are_empty_but_valid() {
        let mut state = state();
        assert!(matches!(
            handle_request(&mut state, Request::GetWorkspaces),
            Reply::Workspaces { workspaces } if workspaces.is_empty()
        ));
        assert!(matches!(
            handle_request(&mut state, Request::GetWindows { workspace: None }),
            Reply::Windows { windows } if windows.is_empty()
        ));
    }

    #[test]
    fn window_operations_report_not_implemented_yet() {
        let mut state = state();
        let reply = handle_request(&mut state, Request::FocusWindow { window_id: 1 });
        match reply {
            Reply::Error { code, .. } => assert_eq!(code, "not_implemented"),
            other => panic!("expected error, got {other:?}"),
        }
        let reply = handle_request(
            &mut state,
            Request::MoveWindow {
                window_id: 1,
                direction: Direction::Left,
            },
        );
        assert!(matches!(reply, Reply::Error { code, .. } if code == "not_implemented"));
    }

    #[test]
    fn get_config_returns_active_config_as_toml() {
        let mut state = state();
        let reply = handle_request(&mut state, Request::GetConfig);
        match reply {
            Reply::Config { toml } => {
                assert!(toml.contains("[terminal]"), "{toml}");
                // The returned TOML must parse back into the same config.
                let parsed = i3neu_config::parse::load_str(&toml).unwrap();
                assert_eq!(parsed, state.config);
            }
            other => panic!("expected Config reply, got {other:?}"),
        }
    }

    #[test]
    fn reload_picks_up_changed_file() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-srv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"before\"\n").unwrap();

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        let reply = handle_request(&mut state, Request::ReloadConfig);
        assert!(matches!(reply, Reply::Ok));
        assert_eq!(state.config.terminal.command, "before");

        std::fs::write(&path, "[terminal]\ncommand = \"after\"\n").unwrap();
        let reply = handle_request(&mut state, Request::ReloadConfig);
        assert!(matches!(reply, Reply::Ok));
        assert_eq!(state.config.terminal.command, "after");

        std::fs::remove_dir_all(&dir).ok();
    }
}
