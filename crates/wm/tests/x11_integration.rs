//! Xvfb integration tests: a real X server, the real WM binary, real windows.
//!
//! Every scenario runs against its own Xvfb display and WM process (see
//! [`common`]). Xvfb is **mandatory** on platforms that support X11: if it
//! cannot be found, started, or reached, the test fails loudly with the exact
//! cause (see [`common::SetupError`]). Only on platforms where X11 testing is
//! unsupported (the Windows dev box) is the test skipped, with the loud
//! [`common::SKIP_MSG`] marker that `scripts/check.sh` and CI treat as an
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
    // The acceptance scenario on a 1280x720 desktop: the first window takes
    // the left half, the second and third split the right half into top and
    // bottom. Rects are read back from the X server, not from the WM.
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
            Rect::new(640, 0, 640, 360),
            Rect::new(640, 360, 640, 360),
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
    let mut second = wm_command(&env.xvfb, &unique("second-ipc"), None)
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

    // Map a window *before* any WM exists: the WM never sees the MapRequest,
    // so the window stays mapped but unmanaged.
    let client = common::Client::connect(&xvfb);
    let win = client.create_window("pre-wm", false);
    client.map_window(win);
    assert!(
        client.is_mapped(win),
        "the pre-mapped window should stay mapped"
    );

    // Start the WM; it must now fulfil a ConfigureRequest for that unmanaged
    // window exactly as requested (ICCCM: no client may hang on a configure).
    let wm = common::Wm::start(&xvfb);
    client.configure(win, 50, 60, 200, 150);
    assert!(
        client.wait_geometry(win, Rect::new(50, 60, 200, 150)),
        "the WM did not fulfil the ConfigureRequest for the unmanaged window"
    );

    // The WM is fully functional: a new window tiles the full screen.
    let win2 = client.create_window("after-wm", false);
    client.map_window(win2);
    assert_eq!(client.wait_tiled(win2), FULL);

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
