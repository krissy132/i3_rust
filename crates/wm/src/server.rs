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

use std::sync::{Arc, Mutex, MutexGuard};

use i3neu_protocol::{RectInfo, Reply, Request, WindowInfo, WorkspaceInfo};
use i3neu_wm_core::Rect;

#[cfg(unix)]
use std::path::Path;

use crate::session::Session;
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
            workspaces: workspaces(state),
        },
        Request::GetWindows { workspace } => Reply::Windows {
            windows: windows(state, workspace.as_deref()),
        },
        Request::FocusWindow { window_id } => focus_window(state, window_id),
        Request::MoveWindow { .. } => not_yet("move_window"),
        Request::ResizeWindow { .. } => not_yet("resize_window"),
        Request::ReloadConfig => match state.reload() {
            Ok(report) => {
                tracing::info!(?report.source, "config reloaded");
                Reply::Ok
            }
            Err(err) => Reply::error("reload_failed", err.to_string()),
        },
        Request::Exit => {
            if let Some(sender) = state.action_sender()
                && sender.send(crate::state::X11Action::Exit).is_ok()
            {
                if let Some(wakeup) = &state.wakeup {
                    wakeup();
                }
                return Reply::Ok;
            }
            Reply::error("action_failed", "X11 event loop not accepting exit request")
        }
        Request::GetConfig => match state.active_config().to_toml_string() {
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

/// The workspace list as seen by clients: all workspaces that have windows
/// or are the current one, sorted numerically.
fn workspaces(state: &WmState) -> Vec<WorkspaceInfo> {
    let Some(session) = state.session.as_ref() else {
        return Vec::new();
    };
    let session = lock_session(session);
    let current = session.current_workspace();
    let numbers = session.workspace_numbers();
    numbers
        .into_iter()
        .filter_map(|num| {
            session.workspace(num).map(|ws| WorkspaceInfo {
                name: num.to_string(),
                focused: num == current,
                urgent: session.workspace_is_urgent(num),
                window_count: ws.managed_ids().len() as u32,
                rect: rect_info(&ws.screen()),
            })
        })
        .collect()
}

/// The managed windows as seen by clients, optionally filtered by workspace
/// name. `None` means all workspaces; an unknown or unparsable name yields
/// an empty list.
fn windows(state: &WmState, workspace: Option<&str>) -> Vec<WindowInfo> {
    let Some(session) = state.session.as_ref() else {
        return Vec::new();
    };
    let session = lock_session(session);
    let focused = session.focused();

    // If a workspace filter is given, parse it as a number.
    // If parsing fails, return empty list (unknown/unparsable name).
    let filter_ws = match workspace {
        Some(name) => match name.parse::<u32>() {
            Ok(num) => Some(num),
            Err(_) => return Vec::new(),
        },
        None => None,
    };

    let mut result = Vec::new();
    for num in session.workspace_numbers() {
        if let Some(filter) = filter_ws
            && num != filter
        {
            continue;
        }
        if let Some(ws) = session.workspace(num) {
            for (id, rect) in ws.layout() {
                result.push(WindowInfo {
                    window_id: id,
                    name: ws.title(id).unwrap_or_default().to_owned(),
                    window_class: String::new(),
                    workspace: num.to_string(),
                    focused: focused == Some(id),
                    urgent: session.is_urgent(id),
                    floating: ws.is_floating(id),
                    rect: rect_info(&rect),
                });
            }
        }
    }
    result
}

/// Focus a window. If the window is on a different workspace, switch to that
/// workspace and focus the window there (i3 behavior).
///
/// This pushes an X11Action to the action channel so the X11 event loop
/// performs the actual window management (unmap/map, layout, input focus).
fn focus_window(state: &mut WmState, window_id: u32) -> Reply {
    let Some(session) = state.session.as_ref() else {
        return Reply::error("no_session", "X11 backend not active");
    };
    // Check if the window is managed (read-only check on the session)
    let ws_num = {
        let session = lock_session(session);
        session.window_workspace(window_id)
    };
    if ws_num.is_none() {
        return Reply::error(
            "window_not_found",
            format!("window {window_id} is not managed"),
        );
    }
    // Send the action to the X11 event loop
    if let Some(sender) = state.action_sender() {
        if sender
            .send(crate::state::X11Action::FocusWindow { window_id })
            .is_err()
        {
            return Reply::error("action_failed", "X11 event loop not accepting actions");
        }
        // Wake up the event loop to process the action
        if let Some(wakeup) = &state.wakeup {
            tracing::debug!(
                window = window_id,
                "IPC: sending FocusWindow action and waking up event loop"
            );
            wakeup();
        } else {
            tracing::warn!("IPC: no wakeup available for FocusWindow action");
        }
        Reply::Ok
    } else {
        Reply::error("no_action_channel", "X11 action channel not available")
    }
}

/// Lock the shared session, recovering from a poisoned lock — a panic anywhere
/// must not blind the IPC server.
fn lock_session(session: &Arc<Mutex<Session>>) -> MutexGuard<'_, Session> {
    session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn rect_info(rect: &Rect) -> RectInfo {
    RectInfo::new(rect.x, rect.y, rect.width, rect.height)
}

/// Serve requests from clients on the Unix socket at `path`.
///
/// Kept for callers that run until the process exits. The WM binary uses
/// [`serve_with_shutdown`] so it can stop and join the server thread.
#[cfg(unix)]
pub fn serve(state: WmState, path: &Path) -> std::io::Result<()> {
    serve_inner(state, path, None)
}

/// Serve requests until `stop` becomes true.
///
/// The accept loop is non-blocking with a short wait so it observes `stop`.
/// On shutdown every client connection is shut down to unblock its reader,
/// all connection threads are joined, and the owned socket file is removed.
#[cfg(unix)]
pub fn serve_with_shutdown(
    state: WmState,
    path: &Path,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    serve_inner(state, path, Some(stop))
}

#[cfg(unix)]
fn serve_inner(
    state: WmState,
    path: &Path,
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> std::io::Result<()> {
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let server = i3neu_protocol::socket::Server::bind(path)?;
    tracing::info!(path = %server.path().display(), "IPC server listening");
    server.set_nonblocking(true)?;

    let state = std::sync::Arc::new(std::sync::Mutex::new(state));
    let mut connections: Vec<(UnixStream, std::thread::JoinHandle<()>)> = Vec::new();
    let should_stop = |stop: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>| {
        stop.as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    };

    loop {
        // Reap finished connection threads so long-running servers do not
        // accumulate JoinHandles for clients that already disconnected.
        let mut index = 0;
        while index < connections.len() {
            if connections[index].1.is_finished() {
                let (_, handle) = connections.remove(index);
                let _ = handle.join();
            } else {
                index += 1;
            }
        }
        if should_stop(&stop) {
            break;
        }
        match server.try_accept() {
            Ok(Some(conn)) => {
                let state = std::sync::Arc::clone(&state);
                let shutdown_handle = match conn.try_clone_stream() {
                    Ok(stream) => stream,
                    Err(err) => {
                        tracing::error!(?err, "IPC client connection clone failed");
                        continue;
                    }
                };
                let handle = std::thread::Builder::new()
                    .name("i3neu-ipc-client".to_owned())
                    .spawn(move || handle_connection(conn, state));
                match handle {
                    Ok(handle) => connections.push((shutdown_handle, handle)),
                    Err(err) => tracing::error!(?err, "IPC client thread failed to spawn"),
                }
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(err) => {
                tracing::error!(?err, "IPC accept failed; continuing");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    // Unblock every connection reader, then join all connection threads.
    for (stream, _) in &connections {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
    for (_, handle) in connections {
        let _ = handle.join();
    }
    if let Err(err) = server.remove_socket() {
        tracing::warn!(?err, "could not remove IPC socket file on shutdown");
    }
    tracing::info!("IPC server stopped");
    Ok(())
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

/// Serialize a reply to a JSON *object* — **without** the trailing newline.
///
/// The line terminator is added exactly once, by [`Conn::write_line`].
/// `encode_line` must not be used here: it already appends the newline, so
/// feeding its output to `write_line` would terminate every reply twice and
/// desynchronize the stream (that bug made every second reply on a connection
/// an empty line).
#[cfg(unix)]
fn handle_reply(reply: &Reply) -> String {
    match serde_json::to_string(reply) {
        Ok(json) => json,
        Err(err) => {
            // A `Reply` is always serializable, so this is a programming bug
            // — log it instead of panicking (the event loop must never panic,
            // and this runs on a client thread anyway).
            tracing::error!(?err, "failed to serialize IPC reply");
            String::from(r#"{"type":"error","code":"internal","message":"serialization failed"}"#)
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

    fn session_state() -> WmState {
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "first").unwrap();
        session.lock().unwrap().manage(202, "second").unwrap();
        state().with_session(session)
    }

    #[test]
    fn session_backed_status_reports_real_windows() {
        let mut state = session_state();
        match handle_request(&mut state, Request::GetWindows { workspace: None }) {
            Reply::Windows { windows } => {
                assert_eq!(windows.len(), 2);
                assert_eq!(windows[0].window_id, 101);
                assert_eq!(windows[0].name, "first");
                assert_eq!(windows[0].workspace, "1");
                // Two horizontal tiles: half the screen each.
                assert_eq!(
                    windows[0].rect,
                    i3neu_protocol::RectInfo::new(0, 0, 500, 800)
                );
                assert_eq!(
                    windows[1].rect,
                    i3neu_protocol::RectInfo::new(500, 0, 500, 800)
                );
                // The newest window holds focus.
                assert!(!windows[0].focused);
                assert!(windows[1].focused);
            }
            other => panic!("expected Windows, got {other:?}"),
        }
        match handle_request(&mut state, Request::GetWorkspaces) {
            Reply::Workspaces { workspaces } => {
                assert_eq!(workspaces.len(), 1);
                assert_eq!(workspaces[0].name, "1");
                assert!(workspaces[0].focused);
                assert_eq!(workspaces[0].window_count, 2);
                assert_eq!(
                    workspaces[0].rect,
                    i3neu_protocol::RectInfo::new(0, 0, 1000, 800)
                );
            }
            other => panic!("expected Workspaces, got {other:?}"),
        }
    }

    #[test]
    fn session_backed_status_reports_floating_base_state() {
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "floating").unwrap();
        session.lock().unwrap().toggle_floating(101).unwrap();
        session.lock().unwrap().set_fullscreen(101, true).unwrap();
        let mut state = state().with_session(session);

        match handle_request(&mut state, Request::GetWindows { workspace: None }) {
            Reply::Windows { windows } => {
                assert_eq!(windows.len(), 1);
                assert!(windows[0].floating);
                assert!(windows[0].focused);
            }
            other => panic!("expected Windows, got {other:?}"),
        }
    }

    #[test]
    fn session_urgency_is_reported_for_windows_and_workspaces() {
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "urgent").unwrap();
        session.lock().unwrap().set_urgent(101, true).unwrap();
        let mut state = state().with_session(session);

        match handle_request(&mut state, Request::GetWindows { workspace: None }) {
            Reply::Windows { windows } => {
                assert_eq!(windows.len(), 1);
                assert!(windows[0].urgent);
            }
            other => panic!("expected Windows, got {other:?}"),
        }
        match handle_request(&mut state, Request::GetWorkspaces) {
            Reply::Workspaces { workspaces } => {
                assert_eq!(workspaces.len(), 1);
                assert!(workspaces[0].urgent);
            }
            other => panic!("expected Workspaces, got {other:?}"),
        }
    }

    #[test]
    fn workspace_filter_on_single_workspace() {
        let mut state = session_state();
        // No filter and the right name: both windows.
        assert!(matches!(
            handle_request(&mut state, Request::GetWindows { workspace: None }),
            Reply::Windows { windows } if windows.len() == 2
        ));
        assert!(matches!(
            handle_request(&mut state, Request::GetWindows { workspace: Some("1".into()) }),
            Reply::Windows { windows } if windows.len() == 2
        ));
        // Any other name: nothing lives there.
        assert!(matches!(
            handle_request(&mut state, Request::GetWindows { workspace: Some("9".into()) }),
            Reply::Windows { windows } if windows.is_empty()
        ));
    }

    /// Test with two workspaces: GetWorkspaces returns both sorted with correct focused/window_count.
    #[test]
    fn get_workspaces_with_two_workspaces() {
        let mut state = session_state();
        // Add a second workspace with a window
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "first").unwrap();
        session.lock().unwrap().manage(202, "second").unwrap();
        session.lock().unwrap().switch_workspace(2);
        session.lock().unwrap().manage(303, "third").unwrap();
        state = state.with_session(session);

        // GetWorkspaces should return both workspaces, sorted, with correct focused flag
        match handle_request(&mut state, Request::GetWorkspaces) {
            Reply::Workspaces { workspaces } => {
                assert_eq!(workspaces.len(), 2);
                assert_eq!(workspaces[0].name, "1");
                assert!(!workspaces[0].focused); // workspace 1 not focused
                assert_eq!(workspaces[0].window_count, 2);
                assert_eq!(workspaces[1].name, "2");
                assert!(workspaces[1].focused); // workspace 2 focused
                assert_eq!(workspaces[1].window_count, 1);
            }
            other => panic!("expected Workspaces, got {other:?}"),
        }
    }

    /// GetWindows without filter includes windows from all workspaces (including hidden).
    #[test]
    fn get_windows_no_filter_includes_all_workspaces() {
        let mut state = session_state();
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "first").unwrap();
        session.lock().unwrap().manage(202, "second").unwrap();
        session.lock().unwrap().switch_workspace(2);
        session.lock().unwrap().manage(303, "third").unwrap();
        state = state.with_session(session);

        // No filter: all windows from all workspaces
        match handle_request(&mut state, Request::GetWindows { workspace: None }) {
            Reply::Windows { windows } => {
                assert_eq!(windows.len(), 3);
                let ids: std::collections::HashSet<u32> =
                    windows.iter().map(|w| w.window_id).collect();
                assert!(ids.contains(&101));
                assert!(ids.contains(&202));
                assert!(ids.contains(&303));
            }
            other => panic!("expected Windows, got {other:?}"),
        }
    }

    /// GetWindows with filter on workspace "2" returns only windows from workspace 2.
    #[test]
    fn get_windows_filter_on_workspace_2() {
        let mut state = session_state();
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "first").unwrap();
        session.lock().unwrap().manage(202, "second").unwrap();
        session.lock().unwrap().switch_workspace(2);
        session.lock().unwrap().manage(303, "third").unwrap();
        state = state.with_session(session);

        // Filter on workspace 2
        match handle_request(
            &mut state,
            Request::GetWindows {
                workspace: Some("2".into()),
            },
        ) {
            Reply::Windows { windows } => {
                assert_eq!(windows.len(), 1);
                assert_eq!(windows[0].window_id, 303);
                assert_eq!(windows[0].workspace, "2");
            }
            other => panic!("expected Windows, got {other:?}"),
        }
    }

    /// GetWindows with unknown or unparsable workspace name returns empty list.
    #[test]
    fn get_windows_unknown_workspace_returns_empty() {
        let mut state = session_state();
        let session = Arc::new(Mutex::new(Session::new(Rect::new(0, 0, 1000, 800))));
        session.lock().unwrap().manage(101, "first").unwrap();
        session.lock().unwrap().manage(202, "second").unwrap();
        state = state.with_session(session);

        // Unknown workspace name
        assert!(matches!(
            handle_request(&mut state, Request::GetWindows { workspace: Some("9".into()) }),
            Reply::Windows { windows } if windows.is_empty()
        ));
        // Unparsable workspace name
        assert!(matches!(
            handle_request(&mut state, Request::GetWindows { workspace: Some("not-a-number".into()) }),
            Reply::Windows { windows } if windows.is_empty()
        ));
    }

    #[test]
    fn window_operations_report_not_implemented_yet() {
        let mut state = state();
        // FocusWindow is implemented but requires a session; without one it returns
        // "no_session" instead of "not_implemented".
        let reply = handle_request(&mut state, Request::FocusWindow { window_id: 1 });
        match reply {
            Reply::Error { code, .. } => assert_eq!(code, "no_session"),
            other => panic!("expected error, got {other:?}"),
        }
        // MoveWindow and ResizeWindow are still not implemented.
        let reply = handle_request(
            &mut state,
            Request::MoveWindow {
                window_id: 1,
                direction: Direction::Left,
            },
        );
        assert!(matches!(reply, Reply::Error { code, .. } if code == "not_implemented"));
        let reply = handle_request(
            &mut state,
            Request::ResizeWindow {
                window_id: 1,
                direction: Direction::Left,
                delta: 0.1,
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
