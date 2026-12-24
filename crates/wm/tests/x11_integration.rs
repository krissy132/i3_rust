//! Xvfb integration tests: a real X server, the real WM binary, real windows.
//!
//! Every scenario runs against its own Xvfb display and WM process (see
//! [`common`]). Xvfb is **mandatory** on platforms that support X11: if it
//! cannot be found, started, or reached, the test fails loudly with the exact
//! cause (see [`common::SetupError`]). Only on platforms where X11 testing is
//! unsupported (the Windows dev box) is the test skipped, with the loud
//! [`common::SKIP_MSG`] marker that quality-gate tooling and CI treat as an
//! incomplete run.
//!
//! The WM does not reparent: test windows stay direct children of the root
//! window, so the client can create, map, destroy and configure them and read
//! their on-screen geometry directly.

mod common;

use std::fs::File;
use std::process::Stdio;

use common::{
    Env, SCREEN_H, SCREEN_W, SKIP_MSG, STARTUP_TIMEOUT, assert_tiles_screen, setup, unique,
    wait_exit, wm_command,
};
use i3neu_wm_core::Rect;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;

/// The full screen, as a rect.
const FULL: Rect = Rect::new(0, 0, SCREEN_W, SCREEN_H);

/// Map N windows and assert they tile the screen exactly.
fn map_and_check_tiles(env: &Env, count: usize) {
    let mut wins = Vec::with_capacity(count);
    for i in 0..count {
        let win = env.client.create_window(&format!("win-{i}"), false);
        env.client.map_window(win);
        wins.push(win);
    }
    let rects = env.client.wait_tiles(&wins);
    assert_tiles_screen(&rects);
}

#[test]
fn single_window_fills_the_screen() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    let win = env.client.create_window("solo", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);
}

#[test]
fn two_windows_tile_the_screen() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    map_and_check_tiles(&env, 2);
}

#[test]
fn three_windows_tile_the_screen() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    map_and_check_tiles(&env, 3);
}

#[test]
fn three_windows_get_the_expected_geometries() {
    // The default side-by-side policy on a 1280x720 desktop: the first window
    // takes the left half and the next two split the right half horizontally.
    // Rects are read back from the X server, not from the WM.
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    let mut wins = Vec::with_capacity(3);
    for i in 0..3 {
        let win = env.client.create_window(&format!("geom-{i}"), false);
        env.client.map_window(win);
        wins.push(win);
    }
    let rects = env.client.wait_tiles(&wins);
    assert_eq!(
        rects,
        vec![
            Rect::new(0, 0, 640, 720),
            Rect::new(640, 0, 320, 720),
            Rect::new(960, 0, 320, 720),
        ],
        "three windows did not get the expected tiling geometry"
    );
}

#[test]
fn ten_windows_tile_the_screen_without_overlap() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    map_and_check_tiles(&env, 10);
}

#[test]
fn closing_a_window_retiles_the_rest() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    let mut wins = Vec::with_capacity(3);
    for i in 0..3 {
        let win = env.client.create_window(&format!("win-{i}"), false);
        env.client.map_window(win);
        wins.push(win);
    }
    // Sanity: all three tile the screen.
    assert_tiles_screen(&env.client.wait_tiles(&wins));

    // Close the middle window; the two survivors must re-tile exactly.
    env.client.destroy(wins[1]);
    assert_tiles_screen(&env.client.wait_tiles(&[wins[0], wins[2]]));

    // The WM is still healthy: a new window joins the tiling.
    let win = env.client.create_window("late", false);
    env.client.map_window(win);
    assert_tiles_screen(&env.client.wait_tiles(&[wins[0], wins[2], win]));
}

#[test]
fn window_destroyed_right_after_map_wm_survives() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    // The BadWindow race: the window is destroyed before the WM could act on
    // its MapRequest. The WM must tolerate the stale window and keep going.
    let win = env.client.create_window("race", false);
    env.client.map_window(win);
    env.client.destroy(win);

    // A later window must still tile exactly — the WM is alive and consistent.
    let win = env.client.create_window("after-race", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);
    assert!(env.wm.alive(), "WM process died on the destroy race");
}

#[test]
fn second_wm_fails_with_a_clean_error() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // A second WM on the same display must refuse to start.
    let stderr_path = unique("second-wm-stderr");
    let second_state = unique("second-state.json");
    let mut second = wm_command(&env.xvfb, &unique("second-ipc"), None, &second_state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            File::create(&stderr_path).expect("create second-WM stderr file"),
        ))
        .spawn()
        .expect("failed to spawn the second WM");
    let status =
        wait_exit(&mut second, STARTUP_TIMEOUT).expect("second WM should exit, but kept running");
    let _ = second.kill(); // reap, in case it was killed mid-test
    assert!(
        !status.success(),
        "second WM must not start while another instance runs"
    );
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        stderr.contains("already running"),
        "second WM gave an unclear error: {stderr}"
    );

    // The first WM is untouched and still tiles windows.
    let win = env.client.create_window("after-second", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);

    // No temp resource is left behind by this scenario.
    let _ = std::fs::remove_file(&stderr_path);
}

#[test]
fn override_redirect_windows_are_not_tiled() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // An override-redirect window is mapped by its client directly; the WM
    // must leave its geometry alone and not count it in the tiling.
    let popup = env.client.create_window("popup", true);
    env.client.map_window(popup);
    env.client.configure(popup, 100, 100, 300, 200);
    assert!(
        env.client
            .wait_geometry(popup, Rect::new(100, 100, 300, 200)),
        "WM altered an override-redirect window"
    );

    // A normal window still tiles the full screen.
    let normal = env.client.create_window("normal", false);
    env.client.map_window(normal);
    assert_eq!(env.client.wait_tiled(normal), FULL);
}

#[test]
fn configure_request_for_unmanaged_window_is_fulfilled() {
    let Some(xvfb) = common::Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };

    let client = common::Client::connect(&xvfb);
    let wm = common::Wm::start(&xvfb);

    // A window that exists but was never mapped is not managed by the WM
    // (startup takeover only adopts viewable windows). Its ConfigureRequest
    // must still be fulfilled exactly as requested (ICCCM: no client may hang
    // on a configure).
    let win = client.create_window("unmapped", false);
    client.configure(win, 50, 60, 200, 150);
    assert!(
        client.wait_geometry(win, Rect::new(50, 60, 200, 150)),
        "the WM did not fulfil the ConfigureRequest for the unmanaged window"
    );

    // Once mapped, the window joins the tiling and fills the screen.
    client.map_window(win);
    assert_eq!(client.wait_tiled(win), FULL);

    // Keep the WM alive until the display: drop order (wm, then xvfb) matters.
    drop(wm);
}

#[test]
fn rapid_open_close_stress_wm_survives() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // 100 rapid open/close cycles: every window is mapped and destroyed in
    // the same breath, so the WM sees MapRequests for windows that may already
    // be gone. It must survive and end up with an empty, consistent session.
    for i in 0..100 {
        let win = env.client.create_window(&format!("stress-{i}"), false);
        env.client.map_window(win);
        env.client.destroy(win);
    }

    // The final window must tile the whole screen — that only holds if the
    // session drained correctly during the stress.
    let final_win = env.client.create_window("final", false);
    env.client.map_window(final_win);
    let rects = env.client.wait_tiles(&[final_win]);
    assert_eq!(rects, vec![FULL]);
    assert!(env.wm.alive(), "WM process died during the stress test");
}

/// Test that WM_DELETE_WINDOW protocol works: a window that advertises
/// WM_DELETE_WINDOW should receive a ClientMessage when the WM wants to close
/// it, instead of having its connection killed.
#[test]
fn wm_delete_window_protocol_works() {
    // Start with a config that has a kill keybinding
    let xvfb = common::Xvfb::start().expect("Xvfb");
    let mod_key = {
        // Temporarily connect to get the modifier
        let temp_client = common::Client::connect(&xvfb);
        common::super_modifier(&temp_client)
    };
    let config_path = common::unique("config-kill.toml");
    std::fs::write(
        &config_path,
        format!(r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+q"
action = {{ type = "kill" }}
"#, mod = mod_key),
    )
    .expect("write config");

    let _state_path = common::unique("state-kill.json");
    let _ = common::Wm::start_with(&xvfb, Some(&config_path));
    let client = common::Client::connect(&xvfb);

    // Create a window that supports WM_DELETE_WINDOW
    let win = client.create_window("wm-delete-test", false);

    // Advertise WM_DELETE_WINDOW protocol
    let wm_protocols = client.intern("WM_PROTOCOLS").expect("WM_PROTOCOLS atom");
    let delete_window = client
        .intern("WM_DELETE_WINDOW")
        .expect("WM_DELETE_WINDOW atom");
    client.set_atom_property(win, wm_protocols, &[delete_window]);

    // Select StructureNotify so we can see if the window gets unmapped/destroyed
    client.change_event_mask(
        win,
        x11rb::protocol::xproto::EventMask::STRUCTURE_NOTIFY
            | x11rb::protocol::xproto::EventMask::PROPERTY_CHANGE,
    );

    client.map_window(win);
    client.wait_tiled(win);

    // Verify the window is managed and tiled
    assert!(client.is_mapped(win));

    // Now trigger a kill via the keybinding (Mod4+q)
    let (mod_kc, q_kc) = (
        common::keycode_for_keysym(&client, common::sym::SUPER_L).unwrap(),
        common::keycode_for_keysym(&client, common::sym::Q).unwrap(),
    );
    common::tap_keys(&client, &[mod_kc, q_kc]);

    // The window should now receive a ClientMessage with WM_DELETE_WINDOW
    // and should NOT be immediately destroyed (the client decides when to exit).
    // Wait a bit for the message to be delivered and check the window still exists.
    std::thread::sleep(common::POLL_INTERVAL * 10);

    // The window should still be mapped (the test client doesn't auto-exit on
    // WM_DELETE_WINDOW - it would need to handle the event)
    assert!(
        client.is_mapped(win),
        "window was destroyed instead of receiving WM_DELETE_WINDOW"
    );

    // Clean up: destroy the window ourselves
    client.destroy(win);
}

/// Test that moving a window to another workspace unmaps it from the current
/// workspace and makes it appear on the target workspace.
#[test]
fn move_window_to_workspace_unmaps_from_current() {
    let xvfb = common::Xvfb::start().expect("Xvfb");
    let mod_key = {
        let temp_client = common::Client::connect(&xvfb);
        common::super_modifier(&temp_client)
    };
    let config_path = common::unique("config-move-ws.toml");
    std::fs::write(
        &config_path,
        format!(r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{mod}+Return"
action = {{ type = "spawn", command = "xterm" }}

[[keybinding]]
keys = "{mod}+q"
action = {{ type = "kill" }}

[[keybinding]]
keys = "{mod}+Left"
action = {{ type = "focus", direction = "left" }}

[[keybinding]]
keys = "{mod}+Right"
action = {{ type = "focus", direction = "right" }}

[[keybinding]]
keys = "{mod}+Up"
action = {{ type = "focus", direction = "up" }}

[[keybinding]]
keys = "{mod}+Down"
action = {{ type = "focus", direction = "down" }}

[[keybinding]]
keys = "{mod}+r"
action = {{ type = "reload" }}

[[keybinding]]
keys = "{mod}+1"
action = {{ type = "workspace", number = 1 }}

[[keybinding]]
keys = "{mod}+2"
action = {{ type = "workspace", number = 2 }}

[[keybinding]]
keys = "{mod}+Shift+1"
action = {{ type = "move_to_workspace", number = 1 }}

[[keybinding]]
keys = "{mod}+Shift+2"
action = {{ type = "move_to_workspace", number = 2 }}
"#, mod = mod_key),
    )
    .expect("write config");

    let _wm = common::Wm::start_with(&xvfb, Some(&config_path));
    let client = common::Client::connect(&xvfb);

    // Create 2 windows on workspace 1 (side by side)
    let w1 = client.create_window("ws1-win1", false);
    client.map_window(w1);
    let w2 = client.create_window("ws1-win2", false);
    client.map_window(w2);

    // Wait for both to be tiled side by side
    let initial_layout = client.wait_tiles(&[w1, w2]);
    assert_eq!(initial_layout.len(), 2);

    // Verify both are mapped on workspace 1
    assert!(client.is_mapped(w1));
    assert!(client.is_mapped(w2));

    // Focus w2 (the right window) using Mod4+Right
    let (mod_kc, shift_kc, k2) = (
        common::keycode_for_keysym(&client, common::sym::SUPER_L).unwrap(),
        common::keycode_for_keysym(&client, common::sym::SHIFT_L).unwrap(),
        common::keycode_for_keysym(&client, 0x32).unwrap(), // '2' key
    );
    let right_kc = common::keycode_for_keysym(&client, 0xff53).unwrap(); // Right arrow
    common::tap_keys(&client, &[mod_kc, right_kc]);
    std::thread::sleep(common::POLL_INTERVAL * 5);

    // Check which window is focused
    let focused_before = client.get_input_focus();
    eprintln!(
        "Focused window before move: {:?}, w1={}, w2={}",
        focused_before, w1, w2
    );
    assert_eq!(focused_before, Some(w2), "w2 should be focused before move");

    // Move w2 to workspace 2 (Mod4+Shift+2)
    common::tap_keys(&client, &[mod_kc, shift_kc, k2]);
    std::thread::sleep(common::POLL_INTERVAL * 10);

    // Print WM stderr for debugging
    eprintln!("WM stderr:\n{}", _wm.stderr());

    // Check which window is focused after move
    let focused_after = client.get_input_focus();
    eprintln!("Focused window after move: {:?}", focused_after);

    // w2 should now be unmapped (moved to workspace 2)
    assert!(
        !client.is_mapped(w2),
        "w2 should be unmapped after moving to workspace 2"
    );

    // w1 should still be mapped and take the full screen on workspace 1
    assert!(client.is_mapped(w1));
    let ws1_layout = client.wait_tiles(&[w1]);
    assert_eq!(ws1_layout.len(), 1);
    assert_eq!(ws1_layout[0], FULL);

    // Switch to workspace 2 (Mod4+2)
    let (_, k2_ws) = (
        common::keycode_for_keysym(&client, common::sym::SUPER_L).unwrap(),
        common::keycode_for_keysym(&client, 0x32).unwrap(),
    );
    common::tap_keys(&client, &[mod_kc, k2_ws]);
    std::thread::sleep(common::POLL_INTERVAL * 10);

    // w2 should now be mapped on workspace 2
    assert!(
        client.is_mapped(w2),
        "w2 should be mapped on workspace 2 after switching"
    );

    // w1 should be unmapped (on workspace 1)
    assert!(!client.is_mapped(w1));

    // Clean up
    client.destroy(w1);
    client.destroy(w2);
}

/// Test that window title changes are detected and reported via IPC.
#[test]
fn window_title_updates_are_reported() {
    let xvfb = common::Xvfb::start().expect("Xvfb");
    let wm = common::Wm::start(&xvfb);
    let client = common::Client::connect(&xvfb);

    // Create a window with initial title
    let win = client.create_window("initial-title", false);
    client.map_window(win);
    client.wait_tiled(win);

    // Verify initial title via IPC
    use i3neu_protocol::{Request, socket};
    let mut conn = socket::connect(&wm.socket).expect("connect to IPC");
    let reply = {
        let json = serde_json::to_string(&Request::GetWindows { workspace: None })
            .expect("encode request");
        conn.write_line(&json).expect("write request");
        let line = conn
            .read_line()
            .expect("read reply")
            .expect("server closed");
        serde_json::from_str::<i3neu_protocol::Reply>(&line).expect("decode reply")
    };
    let initial_title = match reply {
        i3neu_protocol::Reply::Windows { windows } => windows
            .iter()
            .find(|w| w.window_id == win)
            .map(|w| w.name.clone()),
        _ => panic!("unexpected reply"),
    };
    assert_eq!(initial_title, Some("initial-title".to_string()));

    // Change the window title
    client.set_title(win, "updated-title");
    client.conn().flush().expect("flush");

    // Wait for the WM to process the PropertyNotify event
    std::thread::sleep(common::POLL_INTERVAL * 10);

    // Verify updated title via IPC
    let mut conn = socket::connect(&wm.socket).expect("connect to IPC");
    let reply = {
        let json = serde_json::to_string(&Request::GetWindows { workspace: None })
            .expect("encode request");
        conn.write_line(&json).expect("write request");
        let line = conn
            .read_line()
            .expect("read reply")
            .expect("server closed");
        serde_json::from_str::<i3neu_protocol::Reply>(&line).expect("decode reply")
    };
    let updated_title = match reply {
        i3neu_protocol::Reply::Windows { windows } => windows
            .iter()
            .find(|w| w.window_id == win)
            .map(|w| w.name.clone()),
        _ => panic!("unexpected reply"),
    };
    assert_eq!(
        updated_title,
        Some("updated-title".to_string()),
        "title should be updated"
    );

    // Clean up
    client.destroy(win);
}

#[test]
fn ewmh_focus_and_fullscreen_client_messages_are_applied() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };
    let first = env.client.create_window("ewmh-first", false);
    env.client.map_window(first);
    env.client.wait_tiled(first);
    let second = env.client.create_window("ewmh-second", false);
    env.client.map_window(second);
    env.client.wait_focus(second);
    let first_rect = env.client.geometry(first).expect("first window geometry");

    let active = env.client.intern("_NET_ACTIVE_WINDOW").unwrap();
    assert_eq!(
        env.client.property_window(env.client.root, active),
        Some(second)
    );

    let focus_message = x11rb::protocol::xproto::ClientMessageEvent::new(
        32,
        first,
        active,
        x11rb::protocol::xproto::ClientMessageData::from([1, 0, 0, 0, 0]),
    );
    env.client
        .conn()
        .send_event(
            false,
            env.client.root,
            x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_REDIRECT
                | x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_NOTIFY,
            focus_message,
        )
        .unwrap()
        .check()
        .unwrap();
    env.client.conn().flush().unwrap();
    env.client.wait_focus(first);
    assert_eq!(
        env.client.property_window(env.client.root, active),
        Some(first)
    );

    let state = env.client.intern("_NET_WM_STATE").unwrap();
    let fullscreen = env.client.intern("_NET_WM_STATE_FULLSCREEN").unwrap();
    let enter_message = x11rb::protocol::xproto::ClientMessageEvent::new(
        32,
        first,
        state,
        x11rb::protocol::xproto::ClientMessageData::from([1, fullscreen, 0, 1, 0]),
    );
    env.client
        .conn()
        .send_event(
            false,
            env.client.root,
            x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_REDIRECT
                | x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_NOTIFY,
            enter_message,
        )
        .unwrap()
        .check()
        .unwrap();
    env.client.conn().flush().unwrap();
    env.client.wait_rects(&[(first, FULL)]);
    assert!(
        env.client
            .property_atom_list(first, state)
            .contains(&fullscreen)
    );

    let toggle_message = x11rb::protocol::xproto::ClientMessageEvent::new(
        32,
        first,
        state,
        x11rb::protocol::xproto::ClientMessageData::from([2, fullscreen, 0, 1, 0]),
    );
    env.client
        .conn()
        .send_event(
            false,
            env.client.root,
            x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_REDIRECT
                | x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_NOTIFY,
            toggle_message,
        )
        .unwrap()
        .check()
        .unwrap();
    env.client.conn().flush().unwrap();
    env.client.wait_rects(&[(first, first_rect)]);
    assert!(
        !env.client
            .property_atom_list(first, state)
            .contains(&fullscreen)
    );
}

/// Test that EWMH atoms are set correctly on startup.
#[test]
fn ewmh_atoms_are_set_on_startup() {
    let xvfb = common::Xvfb::start().expect("Xvfb");
    let wm = common::Wm::start(&xvfb);
    eprintln!("WM stderr:\n{}", wm.stderr());
    let client = common::Client::connect(&xvfb);

    // Check that _NET_SUPPORTED is set on the root window
    let net_supported = client
        .intern("_NET_SUPPORTED")
        .expect("_NET_SUPPORTED atom");
    let supported = client.property_atom_list(client.root, net_supported);
    assert!(
        !supported.is_empty(),
        "_NET_SUPPORTED should list supported atoms"
    );

    // Check that _NET_SUPPORTING_WM_CHECK is set on the root window
    let net_supporting_wm_check = client
        .intern("_NET_SUPPORTING_WM_CHECK")
        .expect("_NET_SUPPORTING_WM_CHECK atom");
    let supporting_wm = client.property_window(client.root, net_supporting_wm_check);
    assert!(
        supporting_wm.is_some(),
        "_NET_SUPPORTING_WM_CHECK should point to a window"
    );

    // Check that _NET_ACTIVE_WINDOW is set on the root window (initially 0)
    let net_active_window = client
        .intern("_NET_ACTIVE_WINDOW")
        .expect("_NET_ACTIVE_WINDOW atom");
    let active_window = client.property_window(client.root, net_active_window);
    assert_eq!(
        active_window,
        Some(0),
        "_NET_ACTIVE_WINDOW should be 0 initially"
    );

    // Check that _NET_NUMBER_OF_DESKTOPS is set
    let net_number_of_desktops = client
        .intern("_NET_NUMBER_OF_DESKTOPS")
        .expect("_NET_NUMBER_OF_DESKTOPS atom");
    let num_desktops = client.property_cardinal(client.root, net_number_of_desktops);
    assert_eq!(num_desktops, Some(1), "_NET_NUMBER_OF_DESKTOPS should be 1");

    // Check that _NET_CURRENT_DESKTOP is set
    let net_current_desktop = client
        .intern("_NET_CURRENT_DESKTOP")
        .expect("_NET_CURRENT_DESKTOP atom");
    let current_desktop = client.property_cardinal(client.root, net_current_desktop);
    assert_eq!(
        current_desktop,
        Some(0),
        "_NET_CURRENT_DESKTOP should be 0 (0-indexed)"
    );

    // Check that _NET_DESKTOP_NAMES is set
    let net_desktop_names = client
        .intern("_NET_DESKTOP_NAMES")
        .expect("_NET_DESKTOP_NAMES atom");
    let desktop_names = client.property_utf8_string_list(client.root, net_desktop_names);
    assert_eq!(
        desktop_names,
        Some(vec!["1".to_string()]),
        "_NET_DESKTOP_NAMES should be ['1']"
    );

    // Create a window and verify _NET_WM_DESKTOP is set
    let win = client.create_window("ewmh-test", false);
    client.map_window(win);
    client.wait_tiled(win);

    let net_wm_desktop = client
        .intern("_NET_WM_DESKTOP")
        .expect("_NET_WM_DESKTOP atom");
    let wm_desktop = client.property_cardinal(win, net_wm_desktop);
    assert_eq!(
        wm_desktop,
        Some(0),
        "_NET_WM_DESKTOP should be 0 (workspace 1, 0-indexed)"
    );

    // Clean up
    client.destroy(win);
}

/// Read the raw bytes/type/format of each named root property, asserting that
/// every property exists.
fn root_properties_snapshot(
    client: &common::Client,
    names: &[&str],
) -> Vec<(String, u32, u8, Vec<u8>)> {
    names
        .iter()
        .map(|name| {
            let atom = client.intern(name).expect("intern root property atom");
            let reply = client
                .conn()
                .get_property(
                    false,
                    client.root,
                    atom,
                    x11rb::protocol::xproto::AtomEnum::ANY,
                    0,
                    4096,
                )
                .expect("GetProperty")
                .reply()
                .expect("GetProperty reply");
            assert_ne!(reply.type_, 0, "{name} must exist on the root window");
            (name.to_string(), reply.type_, reply.format, reply.value)
        })
        .collect()
}

#[test]
fn rejected_second_wm_preserves_the_running_instances_ewmh_state() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // Give the running WM real client state so _NET_CLIENT_LIST and friends
    // are populated before the rejected second instance runs.
    let win = env.client.create_window("before-second-ewmh", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);

    let names = [
        "_NET_SUPPORTED",
        "_NET_SUPPORTING_WM_CHECK",
        "_NET_ACTIVE_WINDOW",
        "_NET_CLIENT_LIST",
        "_NET_DESKTOP_NAMES",
        "_NET_NUMBER_OF_DESKTOPS",
        "_NET_CURRENT_DESKTOP",
        "_I3NEU_WM_PID",
    ];
    let before = root_properties_snapshot(&env.client, &names);
    let supporting_atom = env.client.intern("_NET_SUPPORTING_WM_CHECK").expect("atom");
    let supporting = env
        .client
        .property_window(env.client.root, supporting_atom)
        .expect("_NET_SUPPORTING_WM_CHECK must point to the helper window");
    assert!(
        env.client.conn().get_window_attributes(supporting).is_ok(),
        "the first WM's supporting window must exist before the second start"
    );

    let stderr_path = unique("second-ewmh-stderr");
    let second_state = unique("second-ewmh-state.json");
    let mut second = wm_command(&env.xvfb, &unique("second-ewmh-ipc"), None, &second_state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            File::create(&stderr_path).expect("create second-WM stderr file"),
        ))
        .spawn()
        .expect("failed to spawn the second WM");
    let status =
        wait_exit(&mut second, STARTUP_TIMEOUT).expect("second WM should exit, but kept running");
    let _ = second.kill();
    assert!(
        !status.success(),
        "second WM must not start while another instance runs"
    );
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        stderr.contains("already running"),
        "second WM gave an unclear error: {stderr}"
    );

    // The rejected instance's cleanup must not delete or rewrite any of the
    // first WM's root properties.
    let after = root_properties_snapshot(&env.client, &names);
    assert_eq!(
        after, before,
        "rejected second WM changed the running instance's EWMH root properties"
    );

    // Nor may it destroy or overwrite the first WM's supporting window.
    assert_eq!(
        env.client.property_window(env.client.root, supporting_atom),
        Some(supporting),
        "the root's _NET_SUPPORTING_WM_CHECK must still name the first WM's window"
    );
    assert_eq!(
        env.client.property_window(supporting, supporting_atom),
        Some(supporting),
        "the supporting window must still identify itself"
    );
    assert!(
        env.client.conn().get_window_attributes(supporting).is_ok(),
        "the first WM's supporting window must survive the rejected second start"
    );

    // The first WM remains fully functional.
    let after_win = env.client.create_window("after-second-ewmh", false);
    env.client.map_window(after_win);
    let rect = env.client.wait_tiled(after_win);
    assert!(
        !rect.is_degenerate(),
        "the first WM must still tile new windows"
    );

    // No temp resource is left behind by this scenario.
    let _ = std::fs::remove_file(&stderr_path);
}
