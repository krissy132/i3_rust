//! X11 integration tests for EWMH struts (`_NET_WM_STRUT` and
//! `_NET_WM_STRUT_PARTIAL`).
//!
//! Every scenario runs against its own Xvfb display, the real WM binary and
//! real dock/panel windows. The observable contract is the geometry of a
//! managed, tiled window: a mapped dock must shrink the tiling area, an
//! unmapped/destroyed dock (or a deleted strut property) must release exactly
//! that space again. All waits poll the X server; there are no fixed sleeps.

mod common;

use std::fs;
use std::time::Instant;

use common::{
    Client, Env, SCREEN_H, SCREEN_W, SKIP_MSG, STARTUP_TIMEOUT, Wm, Xvfb, keycode_for_keysym, sym,
    tap_keys,
};
use i3neu_wm_core::Rect;
use x11rb::protocol::xproto::Window;

const FULL: Rect = Rect::new(0, 0, SCREEN_W, SCREEN_H);

/// Start Xvfb + a test client, map the docks given by `(atom, values)`, and
/// only then start the WM. This is the "docks already exist at WM startup"
/// path.
fn startup_env(docks: &[(&str, &[u32])]) -> Option<Env> {
    let xvfb = Xvfb::start()?;
    let client = Client::connect(&xvfb);
    for (index, (atom, values)) in docks.iter().enumerate() {
        let dock = client.create_window(&format!("startup-dock-{index}"), true);
        client.set_cardinal_property(dock, atom, values);
        client.map_window(dock);
        wait_viewable(&client, dock);
    }
    let wm = Wm::start(&xvfb);
    Some(Env { wm, xvfb, client })
}

fn wait_viewable(client: &Client, window: Window) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if client.is_viewable(window) {
            return;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }
    panic!("dock window {window} never became viewable");
}

fn create_dock(client: &Client, title: &str) -> Window {
    let dock = client.create_window(title, true);
    client.configure(dock, 0, 0, SCREEN_W, 30);
    client.map_window(dock);
    wait_viewable(client, dock);
    dock
}

fn assert_rect(client: &Client, window: Window, expected: Rect) {
    if !client.wait_geometry(window, expected) {
        panic!(
            "window {window} never reached {expected:?}; last geometry {:?}",
            client.geometry(window)
        );
    }
}

fn map_tiled(client: &Client, title: &str) -> Window {
    let window = client.create_window(title, false);
    client.map_window(window);
    window
}

/// A config with a `workspace 2` binding, so a new workspace can be created
/// and the strut application can be checked on it too.
fn workspace_config(client: &Client) -> std::path::PathBuf {
    let modifier = common::super_modifier(client);
    let config = format!(
        r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{modifier}+q"
action = {{ type = "workspace", number = 2 }}
"#
    );
    let path = common::unique("strut-workspace-config.toml");
    fs::write(&path, config).expect("write workspace test config");
    path
}

fn press_workspace_2(client: &Client) {
    let modifier = keycode_for_keysym(client, sym::SUPER_L)
        .expect("this keyboard has no Super_L key for the workspace binding");
    let key = keycode_for_keysym(client, sym::Q)
        .expect("this keyboard has no Q key for the workspace binding");
    tap_keys(client, &[modifier, key]);
}

#[test]
fn dock_mapped_before_wm_reserves_space() {
    let Some(mut env) = startup_env(&[("_NET_WM_STRUT", &[0, 0, 30, 0])]) else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-startup");
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );
    assert!(env.wm.alive(), "WM died with a startup dock");
}

#[test]
fn multiple_startup_docks_combine_on_different_edges() {
    let Some(mut env) = startup_env(&[
        ("_NET_WM_STRUT", &[40, 0, 0, 0]),
        ("_NET_WM_STRUT", &[0, 0, 0, 50]),
    ]) else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-multiple-startup");
    assert_rect(
        &env.client,
        window,
        Rect::new(40, 0, SCREEN_W - 40, SCREEN_H - 50),
    );
    assert!(env.wm.alive(), "WM died with multiple startup docks");
}

#[test]
fn unmapping_and_remapping_dock_updates_reservation() {
    let Some(mut env) = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-unmap");
    assert_rect(&env.client, window, FULL);

    let dock = create_dock(&env.client, "unmap-dock");
    env.client
        .set_cardinal_property(dock, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    // The dock still exists and keeps its property, but it is hidden: its
    // reservation must disappear completely, not linger or double up.
    env.client.unmap_window(dock);
    assert_rect(&env.client, window, FULL);

    env.client.map_window(dock);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    env.client.unmap_window(dock);
    assert_rect(&env.client, window, FULL);

    assert!(env.wm.alive(), "WM died while unmapping/remapping a dock");
}

#[test]
fn strut_set_while_unmapped_is_read_on_map() {
    let Some(mut env) = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-map-read");
    assert_rect(&env.client, window, FULL);

    // A dock that is created and configured, but not mapped yet. Its strut
    // must not reserve anything: the property change cannot even be delivered
    // because an unmapped window is not watched.
    let dock = env.client.create_window("unmapped-dock", true);
    env.client.configure(dock, 0, 0, SCREEN_W, 30);
    env.client
        .set_cardinal_property(dock, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    assert_rect(&env.client, window, FULL);

    // Mapping reads the already-present property (the MapNotify path).
    env.client.map_window(dock);
    wait_viewable(&env.client, dock);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    assert!(env.wm.alive(), "WM died reading a strut on map");
}

#[test]
fn deleting_strut_property_releases_space() {
    let Some(mut env) = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-delete");
    assert_rect(&env.client, window, FULL);

    let dock = create_dock(&env.client, "delete-dock");
    env.client
        .set_cardinal_property(dock, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    // The window stays mapped; only the property disappears.
    env.client.delete_property(dock, "_NET_WM_STRUT");
    assert_rect(&env.client, window, FULL);

    // The watch must still be installed: setting the property again reserves
    // space without a new map event.
    env.client
        .set_cardinal_property(dock, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    env.client.delete_property(dock, "_NET_WM_STRUT");
    assert_rect(&env.client, window, FULL);

    assert!(env.wm.alive(), "WM died while deleting a strut property");
}

#[test]
fn destroying_dock_releases_space() {
    let Some(mut env) = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-destroy");
    assert_rect(&env.client, window, FULL);

    let dock = create_dock(&env.client, "destroy-dock");
    env.client
        .set_cardinal_property(dock, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    env.client.destroy(dock);
    assert_rect(&env.client, window, FULL);

    assert!(env.wm.alive(), "WM died while destroying a dock");
}

#[test]
fn overlapping_docks_reserve_the_maximum_not_the_sum() {
    let Some(mut env) = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-overlap");
    assert_rect(&env.client, window, FULL);

    let first = create_dock(&env.client, "top-dock-20");
    env.client
        .set_cardinal_property(first, "_NET_WM_STRUT", &[0, 0, 20, 0]);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 20, SCREEN_W, SCREEN_H - 20),
    );

    let second = create_dock(&env.client, "top-dock-30");
    env.client
        .set_cardinal_property(second, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    // Two docks on the same edge: 30, not 20 + 30.
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    env.client.unmap_window(second);
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 20, SCREEN_W, SCREEN_H - 20),
    );

    env.client.unmap_window(first);
    assert_rect(&env.client, window, FULL);

    assert!(env.wm.alive(), "WM died with overlapping docks");
}

#[test]
fn partial_strut_reserves_space() {
    let Some(mut env) = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let window = map_tiled(&env.client, "strut-partial");
    assert_rect(&env.client, window, FULL);

    let dock = create_dock(&env.client, "partial-dock");
    env.client.set_cardinal_property(
        dock,
        "_NET_WM_STRUT_PARTIAL",
        &[0, 0, 30, 0, 0, 0, 0, 0, 0, 1279, 0, 0],
    );
    assert_rect(
        &env.client,
        window,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    env.client.delete_property(dock, "_NET_WM_STRUT_PARTIAL");
    assert_rect(&env.client, window, FULL);

    assert!(env.wm.alive(), "WM died with a partial strut");
}

#[test]
fn struts_apply_to_a_new_workspace() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let config = workspace_config(&client);
    let wm = Wm::start_with(&xvfb, Some(&config));
    let mut env = Env { wm, xvfb, client };

    let first = map_tiled(&env.client, "workspace-1-window");
    assert_rect(&env.client, first, FULL);
    env.client.wait_focus(first);

    let dock = create_dock(&env.client, "workspace-dock");
    env.client
        .set_cardinal_property(dock, "_NET_WM_STRUT", &[0, 0, 30, 0]);
    assert_rect(
        &env.client,
        first,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    // Switch to workspace 2 (creating it) and open a window there. The dock is
    // still mapped, so the new workspace must reserve the same space.
    press_workspace_2(&env.client);
    wait_until("workspace switch", || !env.client.is_mapped(first));

    let second = map_tiled(&env.client, "workspace-2-window");
    assert_rect(
        &env.client,
        second,
        Rect::new(0, 30, SCREEN_W, SCREEN_H - 30),
    );

    assert!(env.wm.alive(), "WM died after switching workspaces");
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(common::POLL_INTERVAL);
    }
    panic!("timed out waiting for {what}");
}
