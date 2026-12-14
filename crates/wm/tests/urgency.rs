//! EWMH urgency integration coverage.
//!
//! The real WM observes `_NET_WM_STATE_DEMANDS_ATTENTION` on managed windows
//! and reports the resulting state through IPC for both the window and its
//! workspace.

#[cfg(unix)]
mod common;

#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use common::{SKIP_MSG, setup};
#[cfg(unix)]
use i3neu_protocol::socket;
#[cfg(unix)]
use i3neu_protocol::{Reply, Request, decode_reply};
#[cfg(unix)]
use x11rb::connection::Connection;
#[cfg(unix)]
use x11rb::protocol::xproto::Window;

#[cfg(unix)]
fn request(conn: &mut socket::Conn, request: &Request) -> Reply {
    let json = serde_json::to_string(request).expect("encode request");
    conn.write_line(&json).expect("write request");
    let line = conn
        .read_line()
        .expect("read reply")
        .expect("server closed without answering");
    decode_reply(&line).expect("server sent a malformed reply")
}

#[cfg(unix)]
fn wait_for_urgency(conn: &mut socket::Conn, window: Window, expected: bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let Reply::Windows { windows } = request(conn, &Request::GetWindows { workspace: None })
        else {
            panic!("expected a Windows reply");
        };
        let window_urgent = windows
            .iter()
            .find(|info| info.window_id == window)
            .map(|info| info.urgent)
            .unwrap_or(false);

        let Reply::Workspaces { workspaces } = request(conn, &Request::GetWorkspaces) else {
            panic!("expected a Workspaces reply");
        };
        let workspace_urgent = workspaces
            .iter()
            .find(|info| info.name == "1")
            .map(|info| info.urgent)
            .unwrap_or(false);

        if window_urgent == expected && workspace_urgent == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "urgency did not become {expected}: window={window_urgent}, workspace={workspace_urgent}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn demands_attention_state_is_reported_and_can_be_cleared() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let state_atom = env
        .client
        .intern("_NET_WM_STATE")
        .expect("must intern _NET_WM_STATE");
    let attention_atom = env
        .client
        .intern("_NET_WM_STATE_DEMANDS_ATTENTION")
        .expect("must intern _NET_WM_STATE_DEMANDS_ATTENTION");
    let supported_atom = env
        .client
        .intern("_NET_SUPPORTED")
        .expect("must intern _NET_SUPPORTED");
    assert!(
        env.client
            .property_atom_list(env.client.root, supported_atom)
            .contains(&attention_atom),
        "_NET_SUPPORTED must advertise _NET_WM_STATE_DEMANDS_ATTENTION"
    );

    let window = env.client.create_window("urgent", false);
    // Set the initial state before mapping: the WM must adopt it while
    // managing the window, not only react to later property changes.
    env.client
        .set_atom_property(window, state_atom, &[attention_atom]);
    env.client.conn().flush().expect("flush urgency property");
    env.client.map_window(window);
    env.client.wait_tiled(window);

    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    wait_for_urgency(&mut conn, window, true);

    // Removing the state atom must clear both window and workspace urgency.
    env.client.set_atom_property(window, state_atom, &[]);
    env.client.conn().flush().expect("flush urgency removal");
    wait_for_urgency(&mut conn, window, false);

    // Re-adding it exercises the live PropertyNotify path.
    env.client
        .set_atom_property(window, state_atom, &[attention_atom]);
    env.client
        .conn()
        .flush()
        .expect("flush urgency re-addition");
    wait_for_urgency(&mut conn, window, true);
}

#[cfg(not(unix))]
#[test]
fn demands_attention_state_is_reported_and_can_be_cleared() {
    // no-assert-ok: X11 is unsupported on this platform, so this only reports the skip.
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}
