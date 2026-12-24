#![cfg(unix)]

//! Integration tests for the bar running inside the real WM: the WM's passive
//! root button grab must coexist with the bar's temporary drag grab, without
//! confining or permanently holding the pointer.

mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::{Client, Wm, Xvfb, pointer_button, pointer_move, unique};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, GrabMode, GrabStatus, MapState, Window,
};
use x11rb::rust_connection::RustConnection;

fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn find_dock_window(conn: &RustConnection, root: Window) -> Option<Window> {
    let dock_atom = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let type_atom = conn
        .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let children = conn.query_tree(root).ok()?.reply().ok()?.children;
    for window in children {
        let attributes = conn.get_window_attributes(window).ok()?.reply().ok()?;
        if !attributes.override_redirect || attributes.map_state != MapState::VIEWABLE {
            continue;
        }
        let reply = conn
            .get_property(false, window, type_atom, AtomEnum::ATOM, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if reply
            .value32()
            .is_some_and(|mut atoms| atoms.any(|atom| atom == dock_atom))
        {
            return Some(window);
        }
    }
    None
}

fn geometry(conn: &RustConnection, window: Window) -> Option<(i16, i16, u16, u16)> {
    let reply = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((reply.x, reply.y, reply.width, reply.height))
}

fn pointer_grabbed_elsewhere(conn: &RustConnection, root: Window) -> bool {
    let status = conn
        .grab_pointer(
            true,
            root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            x11rb::CURRENT_TIME,
        )
        .expect("GrabPointer")
        .reply()
        .expect("GrabPointer reply")
        .status;
    if status == GrabStatus::SUCCESS {
        conn.ungrab_pointer(x11rb::CURRENT_TIME)
            .expect("UngrabPointer")
            .check()
            .expect("UngrabPointer check");
        conn.flush().expect("flush pointer ungrab");
    }
    status != GrabStatus::SUCCESS
}

#[test]
fn wm_bar_drag_works_through_the_root_grab_and_leaves_pointer_free() {
    let xvfb = Xvfb::try_start().expect("Xvfb must start");
    let config = unique("wm-bar-pointer-config.toml");
    std::fs::write(
        &config,
        "[terminal]\ncommand = \"xterm\"\n\n[bar]\nenabled = true\nposition = \"top\"\nheight = 28\nfont_family = \"DejaVuSans\"\nmodules = []\n",
    )
    .expect("write config");
    let _wm = Wm::start_with(&xvfb, Some(&config));
    let client = Client::connect(&xvfb);
    let probe = Client::connect(&xvfb);

    let dock =
        wait_for(|| find_dock_window(client.conn(), client.root)).expect("bar must be mapped");
    let initial = geometry(client.conn(), dock).expect("bar geometry");
    assert_eq!(
        (initial.0, initial.1, initial.2, initial.3),
        (0, 0, 1280, 28)
    );

    // Two real client windows: the newest is focused.
    let win1 = client.create_window("bar-focus-1", false);
    let win2 = client.create_window("bar-focus-2", false);
    client.map_window(win1);
    client.map_window(win2);
    let rect1 = client.wait_tiled(win1);
    let rect2 = client.wait_tiled(win2);
    assert!(!rect1.is_degenerate() && !rect2.is_degenerate());
    assert!(
        rect1.x + rect2.x >= 0 && rect1.y >= 28 && rect2.y >= 28,
        "tiling must respect the bar strut: {rect1:?} {rect2:?}"
    );
    client.wait_focus(win2);

    // At rest the pointer is free.
    assert!(!pointer_grabbed_elsewhere(probe.conn(), probe.root));

    // Drag the bar down. The WM's passive button grab on the root must replay
    // the click to the bar, which then owns a temporary pointer grab.
    pointer_move(&client, 500, 14);
    pointer_button(&client, common::BUTTON_PRESS, 1, 500, 14);
    wait_for(|| pointer_grabbed_elsewhere(probe.conn(), probe.root).then_some(()))
        .expect("bar drag must hold a temporary pointer grab");
    pointer_move(&client, 500, 320);
    wait_for(|| {
        let (_, y, _, _) = geometry(client.conn(), dock)?;
        (y > 100).then_some(())
    })
    .expect("bar must follow the pointer while dragged inside the WM session");
    let (_, pointer_y) = client.pointer_position().expect("query pointer");
    assert!(
        pointer_y > 200,
        "the pointer must not be confined during the WM/bar drag (y={pointer_y})"
    );

    pointer_button(&client, common::BUTTON_RELEASE, 1, 500, 320);
    wait_for(|| (!pointer_grabbed_elsewhere(probe.conn(), probe.root)).then_some(()))
        .expect("bar must release the pointer grab after the drag");
    wait_for(|| {
        let (_, y, _, _) = geometry(client.conn(), dock)?;
        (y == 0).then_some(())
    })
    .expect("bar must dock after the drag");

    // Click-to-focus still works after the bar interaction: the WM's passive
    // button grab was not lost or stuck in a frozen state.
    let win1_rect = client.geometry(win1).expect("win1 geometry");
    let x = (win1_rect.x + win1_rect.width as i32 / 2) as i16;
    let y = (win1_rect.y + win1_rect.height as i32 / 2) as i16;
    common::click_at(&client, x, y);
    client.wait_focus(win1);

    // Pointer remains free and another client can grab it; the bar's grab is
    // definitely gone.
    assert!(!pointer_grabbed_elsewhere(probe.conn(), probe.root));
    probe
        .conn()
        .grab_pointer(
            true,
            probe.root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            x11rb::CURRENT_TIME,
        )
        .expect("GrabPointer")
        .reply()
        .expect("GrabPointer reply");
    probe
        .conn()
        .ungrab_pointer(x11rb::CURRENT_TIME)
        .expect("UngrabPointer")
        .check()
        .expect("UngrabPointer check");
}
