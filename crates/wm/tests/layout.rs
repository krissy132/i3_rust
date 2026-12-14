//! Layout-policy integration tests: deterministic split orientation and
//! configurable movement axes.
//!
//! These tests use the real WM binary, a real X server, real client windows,
//! and real XTEST key presses. Assertions are made over X11 geometry and input
//! focus, never against WM internals.

mod common;

use std::time::{Duration, Instant};

use common::{
    Client, SCREEN_H, SCREEN_W, SKIP_MSG, Wm, Xvfb, keycode_for_keysym, super_modifier, sym,
    tap_keys, unique,
};
use i3neu_protocol::socket;
use i3neu_protocol::{Reply, Request, decode_reply};
use i3neu_wm_core::Rect;

const HALF_W: i32 = 640;
const HALF_H: i32 = 360;
const QUARTER_W: u32 = 320;
const QUARTER_H: u32 = 180;
const THREE_QUARTER_W: i32 = 960;
const THREE_QUARTER_H: i32 = 540;

/// Start a WM with the requested layout policy and optional keybindings.
fn start_wm(split: &str, movement_axes: &str, keybindings: &str) -> Option<(Xvfb, Wm, Client)> {
    let xvfb = Xvfb::start()?;
    let client = Client::connect(&xvfb);
    let modifier = super_modifier(&client);
    let config = format!(
        r#"
[terminal]
command = "xterm"

[layout]
split = "{split}"
movement_axes = "{movement_axes}"

[bar]
enabled = false

{keybindings}
"#
    )
    .replace("{mod}", modifier);
    let path = unique("layout-config.toml");
    std::fs::write(&path, config).expect("write layout test config");
    let wm = Wm::start_with(&xvfb, Some(&path));
    Some((xvfb, wm, client))
}

/// Send one IPC request and decode its reply.
fn request(connection: &mut socket::Conn, request: &Request) -> Reply {
    let json = serde_json::to_string(request).expect("encode request");
    connection.write_line(&json).expect("write request");
    let line = connection
        .read_line()
        .expect("read reply")
        .expect("WM closed without answering the request");
    decode_reply(&line).expect("decode reply")
}

/// Wait until the WM reports `expected` as its focused workspace.
fn wait_for_focused_workspace(connection: &mut socket::Conn, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = request(connection, &Request::GetWorkspaces);
        if let Reply::Workspaces { workspaces } = reply
            && workspaces
                .iter()
                .any(|workspace| workspace.focused && workspace.name == expected)
        {
            return;
        }
        if Instant::now() >= deadline {
            panic!("workspace {expected} did not become focused");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Map three client windows and return their ids and settled geometry.
fn map_three(client: &Client) -> (Vec<u32>, Vec<Rect>) {
    let windows: Vec<u32> = (0..3)
        .map(|index| {
            let window = client.create_window(&format!("layout-window-{index}"), false);
            client.map_window(window);
            window
        })
        .collect();
    let rects = client.wait_tiles(&windows);
    (windows, rects)
}

#[test]
fn side_by_side_split_is_deterministic() {
    let Some((_xvfb, mut wm, client)) = start_wm("side_by_side", "normal", "") else {
        println!("{SKIP_MSG}");
        return;
    };

    let (_windows, rects) = map_three(&client);
    assert_eq!(
        rects,
        vec![
            Rect::new(0, 0, SCREEN_W / 2, SCREEN_H),
            Rect::new(HALF_W, 0, QUARTER_W, SCREEN_H),
            Rect::new(THREE_QUARTER_W, 0, QUARTER_W, SCREEN_H),
        ]
    );
    assert!(
        wm.alive(),
        "the WM died while applying the side-by-side policy"
    );
}

#[test]
fn stacked_split_is_deterministic() {
    let Some((_xvfb, mut wm, client)) = start_wm("stacked", "normal", "") else {
        println!("{SKIP_MSG}");
        return;
    };

    let (_windows, rects) = map_three(&client);
    assert_eq!(
        rects,
        vec![
            Rect::new(0, 0, SCREEN_W, SCREEN_H / 2),
            Rect::new(0, HALF_H, SCREEN_W, QUARTER_H),
            Rect::new(0, THREE_QUARTER_H, SCREEN_W, QUARTER_H),
        ]
    );
    assert!(wm.alive(), "the WM died while applying the stacked policy");
}

#[test]
fn stacked_split_is_used_after_floating_and_workspace_transfers() {
    let bindings = r#"
[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+g"
action = { type = "move_to_workspace", number = 2 }

[[keybinding]]
keys = "{mod}+1"
action = { type = "workspace", number = 1 }

[[keybinding]]
keys = "{mod}+2"
action = { type = "workspace", number = 2 }
"#;
    let Some((_xvfb, mut wm, client)) = start_wm("stacked", "normal", bindings) else {
        println!("{SKIP_MSG}");
        return;
    };

    let source = client.create_window("stacked-source", false);
    client.map_window(source);
    let movable = client.create_window("stacked-movable", false);
    client.map_window(movable);
    let initial = client.wait_tiles(&[source, movable]);
    assert_eq!(initial[0], Rect::new(0, 0, SCREEN_W, SCREEN_H / 2));
    assert_eq!(initial[1], Rect::new(0, HALF_H, SCREEN_W, SCREEN_H / 2));
    client.wait_focus(movable);

    let modifier = keycode_for_keysym(&client, sym::SUPER_L).expect("Super_L keycode");
    let toggle_float = keycode_for_keysym(&client, 0x66).expect("f keycode"); // f
    let move_to_workspace = keycode_for_keysym(&client, 0x67).expect("g keycode"); // g
    let workspace_one = keycode_for_keysym(&client, 0x31).expect("1 keycode");
    let workspace_two = keycode_for_keysym(&client, 0x32).expect("2 keycode");

    // Floating the focused pane leaves only one tiled pane. Tiling it again
    // must use the configured stacked axis, not a historical alternating one.
    tap_keys(&client, &[modifier, toggle_float]);
    assert!(
        client.wait_geometry(source, Rect::new(0, 0, SCREEN_W, SCREEN_H)),
        "the remaining tiled pane must expand while the other pane floats"
    );
    tap_keys(&client, &[modifier, toggle_float]);
    let refloated = client.wait_tiles(&[source, movable]);
    assert_eq!(refloated[0], Rect::new(0, 0, SCREEN_W, SCREEN_H / 2));
    assert_eq!(refloated[1], Rect::new(0, HALF_H, SCREEN_W, SCREEN_H / 2));

    // Put one pane on workspace 2, return to workspace 1, and transfer the
    // other pane there. The target already has a tiled window, so the transfer
    // must insert the moved pane using the stacked policy.
    let mut connection = socket::connect(&wm.socket).expect("connect to WM IPC socket");
    tap_keys(&client, &[modifier, workspace_two]);
    wait_for_focused_workspace(&mut connection, "2");
    let target = client.create_window("stacked-target", false);
    client.map_window(target);
    assert_eq!(
        client.wait_tiled(target),
        Rect::new(0, 0, SCREEN_W, SCREEN_H)
    );

    tap_keys(&client, &[modifier, workspace_one]);
    wait_for_focused_workspace(&mut connection, "1");
    client.wait_focus(movable);
    tap_keys(&client, &[modifier, move_to_workspace]);
    tap_keys(&client, &[modifier, workspace_two]);
    wait_for_focused_workspace(&mut connection, "2");

    let transferred = client.wait_tiles(&[target, movable]);
    assert_eq!(transferred[0], Rect::new(0, 0, SCREEN_W, SCREEN_H / 2));
    assert_eq!(transferred[1], Rect::new(0, HALF_H, SCREEN_W, SCREEN_H / 2));
    assert!(
        wm.alive(),
        "the WM died while applying stacked float and transfer policies"
    );
}

#[test]
fn swapped_movement_axes_apply_to_real_focus_and_move_actions() {
    let bindings = r#"
[[keybinding]]
keys = "{mod}+Up"
action = { type = "focus", direction = "up" }

[[keybinding]]
keys = "{mod}+Down"
action = { type = "move", direction = "down" }
"#;
    let Some((_xvfb, mut wm, client)) = start_wm("side_by_side", "swapped", bindings) else {
        println!("{SKIP_MSG}");
        return;
    };

    let left = client.create_window("layout-left", false);
    client.map_window(left);
    let right = client.create_window("layout-right", false);
    client.map_window(right);
    client.wait_tiles(&[left, right]);

    // The newly mapped right window owns the focus. In swapped mode, the
    // configured Up action is interpreted as physical Left.
    client.wait_focus(right);
    let modifier = keycode_for_keysym(&client, sym::SUPER_L).expect("Super_L keycode");
    let up = keycode_for_keysym(&client, sym::UP).expect("Up keycode");
    tap_keys(&client, &[modifier, up]);
    client.wait_focus(left);

    // Down maps to physical Right, so moving the focused left window swaps it
    // with the window on its right.
    let down = keycode_for_keysym(&client, sym::DOWN).expect("Down keycode");
    tap_keys(&client, &[modifier, down]);
    let rects = client.wait_tiles(&[left, right]);
    assert_eq!(rects[0], Rect::new(HALF_W, 0, SCREEN_W / 2, SCREEN_H));
    assert_eq!(rects[1], Rect::new(0, 0, SCREEN_W / 2, SCREEN_H));
    assert!(
        wm.alive(),
        "the WM died while applying swapped movement axes"
    );
}

#[test]
fn swapped_resize_action_runs_through_the_movement_policy() {
    let bindings = r#"
[[keybinding]]
keys = "{mod}+Up"
action = { type = "resize", direction = "up" }
"#;
    let Some((_xvfb, mut wm, client)) = start_wm("side_by_side", "swapped", bindings) else {
        println!("{SKIP_MSG}");
        return;
    };

    let left = client.create_window("resize-left", false);
    client.map_window(left);
    let right = client.create_window("resize-right", false);
    client.map_window(right);
    client.wait_tiles(&[left, right]);
    client.wait_focus(right);

    // Up maps to physical Left in swapped mode, so the focused right-hand
    // side shrinks and the left-hand side grows by one resize step.
    let modifier = keycode_for_keysym(&client, sym::SUPER_L).expect("Super_L keycode");
    let up = keycode_for_keysym(&client, sym::UP).expect("Up keycode");
    tap_keys(&client, &[modifier, up]);

    let rects = client.wait_tiles(&[left, right]);
    assert_eq!(rects[0], Rect::new(0, 0, 704, SCREEN_H));
    assert_eq!(rects[1], Rect::new(704, 0, 576, SCREEN_H));
    assert!(
        wm.alive(),
        "the WM died while applying a swapped resize action"
    );
}

#[test]
fn a_valid_reload_changes_future_actions_without_retiling_existing_windows() {
    let bindings = r#"
[[keybinding]]
keys = "{mod}+Up"
action = { type = "focus", direction = "up" }
"#;
    let Some((_xvfb, mut wm, client)) = start_wm("side_by_side", "normal", bindings) else {
        println!("{SKIP_MSG}");
        return;
    };

    let left = client.create_window("reload-left", false);
    client.map_window(left);
    let right = client.create_window("reload-right", false);
    client.map_window(right);
    let before = client.wait_tiles(&[left, right]);
    assert_eq!(before[0], Rect::new(0, 0, SCREEN_W / 2, SCREEN_H));
    assert_eq!(before[1], Rect::new(HALF_W, 0, SCREEN_W / 2, SCREEN_H));
    client.wait_focus(right);

    let modifier = super_modifier(&client);
    let config = format!(
        r#"
[terminal]
command = "xterm"

[layout]
split = "stacked"
movement_axes = "swapped"

[bar]
enabled = false

[[keybinding]]
keys = "{modifier}+Up"
action = {{ type = "focus", direction = "up" }}
"#
    );
    let config_path = wm.config_path.clone().expect("WM config path");
    std::fs::write(&config_path, config).expect("write reloaded layout config");

    let mut connection = socket::connect(&wm.socket).expect("connect to WM IPC socket");
    let request = serde_json::to_string(&Request::ReloadConfig).expect("encode reload request");
    connection
        .write_line(&request)
        .expect("write reload request");
    let reply = connection
        .read_line()
        .expect("read reload reply")
        .expect("WM closed without answering the reload request");
    assert_eq!(reply, r#"{"type":"ok"}"#);

    // Give the X11 thread a moment to consume the published generation.
    std::thread::sleep(Duration::from_millis(300));

    // Existing geometry is deliberately unchanged by a policy reload.
    let after_reload = client.wait_tiles(&[left, right]);
    assert_eq!(after_reload, before);

    // The new movement mapping is active: Up now means physical Left.
    let modifier_keycode = keycode_for_keysym(&client, sym::SUPER_L).expect("Super_L keycode");
    let up = keycode_for_keysym(&client, sym::UP).expect("Up keycode");
    tap_keys(&client, &[modifier_keycode, up]);
    client.wait_focus(left);

    // The new split policy is active for future insertions. The focused left
    // pane is split vertically; the already-restored right pane stays intact.
    let third = client.create_window("reload-third", false);
    client.map_window(third);
    let rects = client.wait_tiles(&[left, right, third]);
    assert_eq!(rects[0], Rect::new(0, 0, SCREEN_W / 2, SCREEN_H / 2));
    assert_eq!(rects[1], Rect::new(HALF_W, 0, SCREEN_W / 2, SCREEN_H));
    assert_eq!(rects[2], Rect::new(0, HALF_H, SCREEN_W / 2, SCREEN_H / 2));
    assert!(
        wm.alive(),
        "the WM died after applying a valid layout reload"
    );
}

#[test]
fn an_invalid_layout_reload_keeps_the_previous_policy_active() {
    let bindings = r#"
[[keybinding]]
keys = "{mod}+Up"
action = { type = "focus", direction = "up" }

[[keybinding]]
keys = "{mod}+Down"
action = { type = "focus", direction = "down" }
"#;
    let Some((_xvfb, mut wm, client)) = start_wm("stacked", "normal", bindings) else {
        println!("{SKIP_MSG}");
        return;
    };

    let top = client.create_window("invalid-reload-top", false);
    client.map_window(top);
    let bottom = client.create_window("invalid-reload-bottom", false);
    client.map_window(bottom);
    client.wait_tiles(&[top, bottom]);
    client.wait_focus(bottom);

    let modifier_keycode = keycode_for_keysym(&client, sym::SUPER_L).expect("Super_L keycode");
    let up = keycode_for_keysym(&client, sym::UP).expect("Up keycode");
    tap_keys(&client, &[modifier_keycode, up]);
    client.wait_focus(top);

    let modifier = super_modifier(&client);
    let config = format!(
        r#"
[terminal]
command = "xterm"

[layout]
split = "side_by_side"
movement_axes = "diagonal"

[bar]
enabled = false

[[keybinding]]
keys = "{modifier}+Down"
action = {{ type = "focus", direction = "down" }}
"#
    );
    let config_path = wm.config_path.clone().expect("WM config path");
    std::fs::write(&config_path, config).expect("write invalid reloaded layout config");

    let mut connection = socket::connect(&wm.socket).expect("connect to WM IPC socket");
    let request = serde_json::to_string(&Request::ReloadConfig).expect("encode reload request");
    connection
        .write_line(&request)
        .expect("write reload request");
    let reply = connection
        .read_line()
        .expect("read reload reply")
        .expect("WM closed without answering the reload request");
    let reply = decode_reply(&reply).expect("decode reload reply");
    assert!(
        matches!(reply, Reply::Error { ref code, .. } if code == "reload_failed"),
        "unexpected reload reply: {reply:?}"
    );

    // No generation is published for an invalid config, so the old movement
    // mapping remains active. Down still means physical Down.
    std::thread::sleep(Duration::from_millis(300));
    let down = keycode_for_keysym(&client, sym::DOWN).expect("Down keycode");
    tap_keys(&client, &[modifier_keycode, down]);
    client.wait_focus(bottom);

    // The old split policy is still active too: a new window is stacked.
    let third = client.create_window("invalid-reload-third", false);
    client.map_window(third);
    let rects = client.wait_tiles(&[top, bottom, third]);
    assert_eq!(rects[0], Rect::new(0, 0, SCREEN_W, SCREEN_H / 2));
    assert_eq!(rects[1], Rect::new(0, HALF_H, SCREEN_W, SCREEN_H / 4));
    assert_eq!(
        rects[2],
        Rect::new(0, THREE_QUARTER_H, SCREEN_W, SCREEN_H / 4)
    );
    assert!(
        wm.alive(),
        "the WM died after rejecting an invalid layout reload"
    );
}
