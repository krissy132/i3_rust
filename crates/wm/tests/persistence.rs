//! End-to-end crash recovery against a real Xvfb, real WM and real windows.
//!
//! Every assertion is made over X11 (geometry, map state, input focus) or on
//! the state file — never against WM internals. All state and config files
//! live in unique temp directories, so the developer's real XDG state is
//! never touched.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{
    Client, SCREEN_H, SCREEN_W, SKIP_MSG, Wm, Xvfb, keycode_for_keysym, super_modifier, tap_keys,
    unique, wait_state,
};
#[cfg(unix)]
use i3neu_protocol::socket;
#[cfg(unix)]
use i3neu_protocol::{Reply, Request};
use i3neu_wm_core::Rect;

/// The full screen, as a rect.
const FULL: Rect = Rect::new(0, 0, SCREEN_W, SCREEN_H);

/// Send one request and read the (single) reply.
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
fn decode_reply(line: &str) -> Result<Reply, serde_json::Error> {
    serde_json::from_str(line)
}

/// X11 keysyms used by the persistence scenarios.
const XK_LEFT: u32 = 0xff51;
const XK_RIGHT: u32 = 0xff53;

/// A temporary directory holding the state file of one scenario.
///
/// Removed on drop, so even a failing test leaves no state behind outside the
/// temporary directory.
struct StateDir {
    path: PathBuf,
}

impl StateDir {
    fn new(tag: &str) -> Self {
        let path = unique(tag);
        fs::create_dir_all(&path).expect("create temporary state directory");
        Self { path }
    }

    fn file(&self) -> PathBuf {
        self.path.join("state.json")
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// A config that can change the layout with real key presses: resize right and
/// focus left.
fn layout_config(modifier: &str) -> PathBuf {
    let path = unique("persist-config.toml");
    fs::write(
        &path,
        format!(
            r#"[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{modifier}+Right"
action = {{ type = "resize", direction = "right" }}

[[keybinding]]
keys = "{modifier}+Left"
action = {{ type = "focus", direction = "left" }}
"#
        ),
    )
    .expect("write persistence test config");
    path
}

/// A config that uses the non-default stacked split policy.
fn stacked_layout_config() -> PathBuf {
    let path = unique("persist-stacked-config.toml");
    fs::write(
        &path,
        r#"[terminal]
command = "xterm"

[layout]
split = "stacked"

[bar]
enabled = false
"#,
    )
    .expect("write stacked persistence test config");
    path
}

/// The modifier key code and the key code of a keysym, or a loud panic if this
/// keyboard lacks them (then the scenario cannot be exercised at all).
fn combo(client: &Client, keysym: u32) -> (u8, u8) {
    let modifier_key = keycode_for_keysym(client, common::sym::SUPER_L)
        .expect("this keyboard layout has no Super_L key");
    let key = keycode_for_keysym(client, keysym).expect("this keyboard layout lacks the arrow key");
    (modifier_key, key)
}

/// The number of leaf nodes in the persisted tree (across all workspaces).
/// Supports both v2 format (nodes directly under workspace) and v3 format (nodes under tree.nodes).
fn leaf_count(state: &serde_json::Value) -> Option<usize> {
    state["workspaces"]
        .as_object()?
        .values()
        .filter_map(|ws| {
            // v3 format: nodes under tree.nodes
            ws["tree"]["nodes"]
                .as_array()
                .or_else(|| ws["nodes"].as_array()) // v2 format: nodes directly
        })
        .flat_map(|nodes| nodes.iter())
        .filter(|node| node["type"] == "leaf")
        .count()
        .into()
}

/// The largest split ratio in the persisted tree (across all workspaces).
/// Supports v2 (nodes directly under workspace), v3 (binary tree.nodes) and
/// v4 (container tree.nodes). The v4 root node's share is always 1.0 and is
/// therefore excluded, just like the root split ratio is not a child share.
fn largest_percent(state: &serde_json::Value) -> Option<f64> {
    let mut largest = None;
    for ws in state["workspaces"].as_object()?.values() {
        let nodes = ws["tree"]["nodes"]
            .as_array()
            .or_else(|| ws["nodes"].as_array())?;
        let root = ws["tree"]["root"].as_u64().or_else(|| ws["root"].as_u64());
        for (index, node) in nodes.iter().enumerate() {
            if root == Some(index as u64) {
                continue;
            }
            if let Some(percent) = node["percent"].as_f64()
                && largest.is_none_or(|current: f64| percent > current)
            {
                largest = Some(percent);
            }
        }
    }
    largest
}

/// The session token in the persisted state.
fn session_token(state: &serde_json::Value) -> Option<&str> {
    state["session_token"].as_str()
}

/// Wait until the state file contains exactly `count` windows.
fn wait_for_windows(state: &Path, count: usize) -> serde_json::Value {
    wait_state(state, |value| leaf_count(value) == Some(count))
}

/// Get the focused window from the state (from the current workspace).
fn focused_window(state: &serde_json::Value) -> Option<u64> {
    let current_ws = state["current_workspace"].as_u64()?;
    state["workspaces"]
        .as_object()?
        .get(&current_ws.to_string())?
        .get("focused")?
        .as_u64()
}

/// Assert that every registry entry records the workspace that contains it.
fn assert_registry_workspaces(state: &serde_json::Value) {
    let workspaces = state["workspaces"]
        .as_object()
        .expect("state has a workspaces object");
    for (workspace, snapshot) in workspaces {
        let expected: u64 = workspace.parse().expect("workspace number is numeric");
        let registry = snapshot["registry"]
            .as_array()
            .expect("workspace has a registry array");
        for entry in registry {
            assert_eq!(
                entry["workspace"].as_u64(),
                Some(expected),
                "window {:?} records the wrong workspace in workspace {workspace}",
                entry["id"]
            );
        }
    }
}

fn map_three(client: &Client) -> Vec<u32> {
    let mut wins = Vec::with_capacity(3);
    for i in 0..3 {
        let win = client.create_window(&format!("persist-{i}"), false);
        client.map_window(win);
        wins.push(win);
    }
    assert_eq!(client.wait_tiles(&wins).len(), 3);
    wins
}

#[test]
fn kill9_restores_structure_ratios_and_focus() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let modifier = super_modifier(&client);
    let config = layout_config(modifier);
    let state_dir = StateDir::new("restore");
    let state = state_dir.file();

    let mut wm = Wm::start_with_state(&xvfb, Some(&config), &state);
    let wins = map_three(&client);
    let initial = client.wait_tiles(&wins);
    assert_eq!(
        initial,
        vec![
            Rect::new(0, 0, 640, 720),
            Rect::new(640, 0, 320, 720),
            Rect::new(960, 0, 320, 720),
        ]
    );
    let persisted = wait_for_windows(&state, 3);
    assert_registry_workspaces(&persisted);

    // Change the structure with real key presses: move focus across the
    // nested side-by-side panes to the left window, then grow its half from
    // 50% to 55%.
    let (modifier_key, left) = combo(&client, XK_LEFT);
    tap_keys(&client, &[modifier_key, left]);
    client.wait_focus(wins[1]);
    tap_keys(&client, &[modifier_key, left]);
    client.wait_focus(wins[0]);

    let (modifier_key, right) = combo(&client, XK_RIGHT);
    tap_keys(&client, &[modifier_key, right]);
    let resized = vec![
        Rect::new(0, 0, 704, 720),
        Rect::new(704, 0, 288, 720),
        Rect::new(992, 0, 288, 720),
    ];
    assert!(
        client.wait_geometry(wins[0], resized[0]),
        "resize never changed the left half: {:?}",
        client.geometry(wins[0])
    );
    assert!(client.wait_geometry(wins[1], resized[1]));
    assert!(client.wait_geometry(wins[2], resized[2]));

    // The asynchronous writer must have persisted the new ratio and focus
    // before the crash, otherwise this test would race the writer.
    wait_state(&state, |value| {
        focused_window(value) == Some(u64::from(wins[0]))
            && largest_percent(value).is_some_and(|percent| (percent - 0.55).abs() < 1e-9)
    });

    wm.kill_forcibly();
    assert!(!wm.alive(), "WM should be dead after kill -9");
    for &win in &wins {
        assert!(client.is_mapped(win), "window vanished with the WM");
    }

    // Same X server, same state file: the new WM restores geometry and focus.
    let mut restarted = Wm::start_with_state(&xvfb, Some(&config), &state);
    assert!(restarted.alive(), "new WM refused to start");
    assert_eq!(
        client.wait_tiles(&wins),
        resized,
        "restored layout differs from the layout before the crash"
    );
    client.wait_focus(wins[0]);
}

#[test]
fn restore_reapplies_the_active_split_policy_for_future_insertions() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let side_by_side_config = layout_config(super_modifier(&client));
    let stacked_config = stacked_layout_config();
    let state_dir = StateDir::new("restore-policy");
    let state = state_dir.file();

    // Persist a side-by-side policy first. The restart uses a different config
    // with the stacked policy, so the restored workspace's persisted
    // orientation deliberately disagrees with the active config.
    let mut wm = Wm::start_with_state(&xvfb, Some(&side_by_side_config), &state);
    let first = client.create_window("restore-policy-first", false);
    client.map_window(first);
    assert_eq!(client.wait_tiles(&[first]), vec![FULL]);
    wait_for_windows(&state, 1);

    wm.kill_forcibly();
    assert!(!wm.alive());

    let mut restarted = Wm::start_with_state(&xvfb, Some(&stacked_config), &state);
    assert!(restarted.alive());
    assert_eq!(
        client.wait_tiles(&[first]),
        vec![FULL],
        "restoring must not retile the existing window"
    );

    let second = client.create_window("restore-policy-second", false);
    client.map_window(second);
    let rects = client.wait_tiles(&[first, second]);
    assert_eq!(
        rects,
        vec![
            Rect::new(0, 0, SCREEN_W, SCREEN_H / 2),
            Rect::new(0, 360, SCREEN_W, SCREEN_H / 2),
        ],
        "the active stacked policy must be applied after restore"
    );
    assert!(restarted.alive());
}

#[test]
fn window_closed_while_the_wm_is_down_is_not_restored() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let config = common::hermetic_config();
    let state_dir = StateDir::new("closed");
    let state = state_dir.file();

    let mut wm = Wm::start_with_state(&xvfb, Some(&config), &state);
    let wins = map_three(&client);
    wait_for_windows(&state, 3);

    wm.kill_forcibly();
    assert!(!wm.alive());

    // The middle window dies while no WM is running. Its X id is stale in the
    // state file; the new WM must drop it and retile the survivors.
    client.destroy(wins[1]);
    let survivors = [wins[0], wins[2]];

    let mut restarted = Wm::start_with_state(&xvfb, Some(&config), &state);
    assert!(restarted.alive());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.wait_tiles(&survivors)
    }));
    let tiles = match result {
        Ok(tiles) => tiles,
        Err(_) => {
            eprintln!("WM stderr:\n{}", restarted.stderr());
            panic!("wait_tiles panicked");
        }
    };
    assert_eq!(tiles.len(), 2);
    common::assert_tiles_screen(&tiles);
    assert!(!client.is_mapped(wins[1]));
}

#[cfg(unix)]
#[test]
fn vanished_focused_window_restores_focus_to_a_surviving_window() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let config = common::hermetic_config();
    let state_dir = StateDir::new("vanished-focus");
    let state = state_dir.file();

    let mut wm = Wm::start_with_state(&xvfb, Some(&config), &state);
    let wins = map_three(&client);
    wait_for_windows(&state, 3);

    // Focus the middle window and wait until that focus is persisted.
    let mut conn = socket::connect(&wm.socket).expect("connect to IPC socket");
    assert_eq!(
        request(&mut conn, &Request::FocusWindow { window_id: wins[1] },),
        Reply::Ok
    );
    drop(conn);
    client.wait_focus(wins[1]);
    wait_state(&state, |value| {
        focused_window(value) == Some(u64::from(wins[1]))
    });

    wm.kill_forcibly();
    assert!(!wm.alive());
    client.destroy(wins[1]);

    let mut restarted = Wm::start_with_state(&xvfb, Some(&config), &state);
    assert!(restarted.alive());
    let survivors = [wins[0], wins[2]];
    assert_eq!(client.wait_tiles(&survivors).len(), 2);

    // The vanished focus must not leave the restored session without a focus.
    // The exact survivor depends on the tree's fallback order, but registry
    // and backend must agree on the same managed window.
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    let focused = loop {
        if let Some(window) = client.get_input_focus()
            && survivors.contains(&window)
        {
            break window;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "restored session never focused a surviving window"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    };
    let restored_state = wait_state(&state, |value| {
        focused_window(value) == Some(u64::from(focused))
    });
    assert_registry_workspaces(&restored_state);
}

#[test]
fn window_mapped_while_the_wm_is_down_is_adopted() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let config = common::hermetic_config();
    let state_dir = StateDir::new("new-window");
    let state = state_dir.file();

    let mut wm = Wm::start_with_state(&xvfb, Some(&config), &state);
    let mut wins = map_three(&client);
    wait_for_windows(&state, 3);
    wm.kill_forcibly();
    assert!(!wm.alive());

    // No WM is running, so this window is mapped directly by the X server and
    // never produces a MapRequest. The new WM has to find it in QueryTree.
    let late = client.create_window("while-down", false);
    client.map_window(late);
    wins.push(late);
    assert!(client.is_mapped(late));

    let mut restarted = Wm::start_with_state(&xvfb, Some(&config), &state);
    assert!(restarted.alive());
    let rects = client.wait_tiles(&wins);
    common::assert_tiles_screen(&rects);
    for &win in &wins {
        assert!(client.is_mapped(win));
    }
}

#[test]
fn a_fresh_x_server_ignores_the_old_state() {
    let Some(old_xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let old_client = Client::connect(&old_xvfb);
    let config = common::hermetic_config();
    let state_dir = StateDir::new("new-server");
    let state = state_dir.file();

    let mut old_wm = Wm::start_with_state(&old_xvfb, Some(&config), &state);
    let old_wins = map_three(&old_client);
    assert_eq!(old_client.wait_tiles(&old_wins).len(), 3);
    wait_for_windows(&state, 3);
    let old_token = session_token(&wait_state(&state, |value| session_token(value).is_some()))
        .expect("state file has a session token")
        .to_owned();

    old_wm.kill_forcibly();
    drop(old_client);
    drop(old_xvfb);

    // A new X server has a new session token (and unrelated window ids). The
    // old state must not be restored.
    let Some(new_xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let new_client = Client::connect(&new_xvfb);
    let mut new_wm = Wm::start_with_state(&new_xvfb, Some(&config), &state);
    // The old WM handle only owns the (already read) config file now; dropping
    // it after the new WM started keeps that file available for this start.
    drop(old_wm);
    assert!(new_wm.alive(), "WM did not start with a foreign state file");
    new_wm.wait_stderr("different X session");

    // Empty session: the first window fills the whole screen instead of being
    // placed into the geometry of a window id from the old server.
    let win = new_client.create_window("new-server", false);
    new_client.map_window(win);
    assert_eq!(new_client.wait_tiled(win), FULL);

    // The first state write replaces the old token.
    let new_token = wait_state(&state, |value| {
        session_token(value).is_some_and(|token| token != old_token)
    });
    assert_ne!(session_token(&new_token), Some(old_token.as_str()));
}

#[test]
fn unwritable_state_location_is_reported_but_not_fatal() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);

    // A state path whose parent is a regular file: creating/opening it fails
    // with ENOTDIR for every user, including root (unlike a chmod-based test).
    let blocker = unique("state-blocker");
    fs::write(&blocker, b"not a directory").expect("write blocker file");
    let state = blocker.join("state.json");

    let mut wm = Wm::start_with_state(&xvfb, Some(&common::hermetic_config()), &state);
    assert!(
        wm.alive(),
        "WM refused to start with an unwritable state path"
    );

    let win = client.create_window("unwritable", false);
    client.map_window(win);
    assert_eq!(client.wait_tiled(win), FULL);

    wm.wait_stderr("persisted state is unusable");
    wm.wait_stderr("could not persist the window state");
    assert!(
        wm.alive(),
        "WM died because the state file could not be written"
    );

    let _ = fs::remove_file(&blocker);
    let _ = std::fs::remove_file(&state);
}

#[cfg(unix)]
/// With a valid snapshot, unknown unmapped windows should NOT be adopted.
/// They should remain unmanaged and unmapped. Only windows known to the
/// snapshot (on hidden workspaces) should be restored.
#[test]
fn unknown_unmapped_window_not_adopted_with_valid_snapshot() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let config = common::hermetic_config();
    let state_dir = StateDir::new("unknown-unmapped");
    let state = state_dir.file();

    // First WM: create three windows (matching the working test pattern)
    let mut wm1 = Wm::start_with_state(&xvfb, Some(&config), &state);
    let win1 = client.create_window("known-window-1", false);
    client.map_window(win1);
    let win2 = client.create_window("known-window-2", false);
    client.map_window(win2);
    let win3 = client.create_window("known-window-3", false);
    client.map_window(win3);
    let _ = client.wait_tiles(&[win1, win2, win3]);
    wait_for_windows(&state, 3);

    // Kill the first WM
    wm1.kill_forcibly();
    assert!(!wm1.alive());

    // Create an UNKNOWN unmapped window (not in the snapshot)
    let unknown_win = client.create_window("unknown-unmapped", false);
    // Do NOT map it - it stays unmapped
    assert!(!client.is_mapped(unknown_win));

    // Start second WM with the same state file
    let mut wm2 = Wm::start_with_state(&xvfb, Some(&config), &state);
    assert!(wm2.alive());

    // The known windows should be restored and mapped
    assert!(client.is_mapped(win1));
    assert!(client.is_mapped(win2));
    assert!(client.is_mapped(win3));
    // Give time for layout to settle (geometry bug is tracked separately)
    std::thread::sleep(std::time::Duration::from_millis(500));

    // The unknown unmapped window should NOT be adopted - it should remain unmapped
    assert!(
        !client.is_mapped(unknown_win),
        "unknown unmapped window was adopted but should not have been"
    );

    // The unknown window should not be in the managed windows list
    let mut conn = socket::connect(&wm2.socket).expect("connect to IPC socket");
    let Reply::Windows { windows } = request(&mut conn, &Request::GetWindows { workspace: None })
    else {
        panic!("expected Windows reply")
    };
    let managed_ids: Vec<u32> = windows.iter().map(|w| w.window_id).collect();
    assert!(
        !managed_ids.contains(&unknown_win),
        "unknown unmapped window appears in managed list"
    );
}

/// Test that the WM rejects a v4 state whose `current_workspace` does not
/// exist, without panicking and without mistaking the state for a foreign X
/// session.
#[test]
fn state_with_missing_current_workspace_does_not_crash() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let config = common::hermetic_config();
    let state_dir = StateDir::new("missing-current-ws");
    let state = state_dir.file();

    // First let the real WM create a state file. Its token belongs to this X
    // server, so the restart below exercises v4 validation rather than the
    // foreign-token fast path.
    let mut wm = Wm::start_with_state(&xvfb, Some(&config), &state);
    let existing = client.create_window("missing-current-existing", false);
    client.map_window(existing);
    assert_eq!(client.wait_tiled(existing), FULL);
    let persisted = wait_state(&state, |value| session_token(value).is_some());
    let actual_token = session_token(&persisted)
        .expect("running WM wrote a session token")
        .to_owned();
    wm.kill_forcibly();
    assert!(!wm.alive());

    // Keep the real token but make the current workspace refer to a workspace
    // that is not present. Remove backups as well, otherwise the loader would
    // correctly recover the last known-good state and never inspect this
    // inconsistent main file.
    let mut inconsistent = persisted;
    inconsistent["current_workspace"] = serde_json::json!(2);
    if let Some(workspaces) = inconsistent["workspaces"].as_object_mut() {
        workspaces.remove("2");
    }
    assert_eq!(session_token(&inconsistent), Some(actual_token.as_str()));
    fs::write(&state, serde_json::to_vec(&inconsistent).unwrap())
        .expect("write inconsistent state");
    let _ = fs::remove_file(i3neu_wm::persist::backup_state_path(&state));
    let _ = fs::remove_file(i3neu_wm::persist::pre_migration_state_path(&state));

    let mut restarted = Wm::start_with_state(&xvfb, Some(&config), &state);
    assert!(restarted.alive(), "WM should start without crashing");
    let stderr = restarted.wait_stderr("persisted state is unusable");
    assert!(
        !stderr.contains("different X session"),
        "the matching X-session token must not take the foreign-token path: {stderr}"
    );
    assert!(
        state_dir.path.join("state.json.corrupt").exists(),
        "the inconsistent state file was not quarantined"
    );

    // The invalid snapshot was discarded, so the surviving X window is
    // adopted as a new window and receives the normal full-screen geometry.
    assert_eq!(client.wait_tiled(existing), FULL);
    assert!(restarted.alive());
}
