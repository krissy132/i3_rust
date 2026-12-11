//! Robustness and crash tests: the WM must survive being killed, broken
//! configs, and injected panics — the "unbreakable" principle of AGENTS.md.
//!
//! Scenarios run against a real Xvfb and the real WM binary (see [`common`]).
//! Xvfb is mandatory on platforms that support X11; only where X11 testing is
//! unsupported (the Windows dev box) do they print the loud [`SKIP_MSG`]
//! marker instead of running.

mod common;

use std::fs;
use std::process::Command;

use common::{
    SCREEN_H, SCREEN_W, SKIP_MSG, assert_tiles_screen, hermetic_config, setup, unique, wm_bin,
};
use i3neu_protocol::SOCKET_ENV_VAR;
use i3neu_wm_core::Rect;

/// The full screen, as a rect.
const FULL: Rect = Rect::new(0, 0, SCREEN_W, SCREEN_H);

#[test]
fn kill9_leaves_windows_behind_and_a_new_wm_takes_over() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let mut wins = Vec::with_capacity(3);
    for i in 0..3 {
        let win = env.client.create_window(&format!("win-{i}"), false);
        env.client.map_window(win);
        wins.push(win);
    }
    assert_tiles_screen(&env.client.wait_tiles(&wins));

    // kill -9: no cleanup, no shutdown handshake, no IPC.
    env.wm.kill_forcibly();
    assert!(!env.wm.alive(), "WM should be dead after kill -9");

    // The windows survive: X neither unmaps nor destroys them when the WM dies.
    for &win in &wins {
        assert!(
            env.client.is_mapped(win),
            "a window vanished when the WM was killed"
        );
    }

    // A new WM must take over the display: the recorded PID property is
    // stale (the process is gone), so claim_instance has to accept it.
    let mut takeover = common::Wm::start(&env.xvfb);
    assert!(
        takeover.alive(),
        "new WM refused to take over a crashed display"
    );

    // The new WM manages fresh windows normally…
    let fresh = env.client.create_window("after-crash", false);
    env.client.map_window(fresh);
    assert_eq!(env.client.wait_tiled(fresh), FULL);

    // …and the old windows are still on screen (unmanaged, but alive).
    for &win in &wins {
        assert!(env.client.is_mapped(win));
    }
}

#[test]
fn broken_config_at_startup_still_starts_with_fallback() {
    let Some(xvfb) = common::Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };

    let broken = unique("broken-config.toml");
    fs::write(&broken, "!!! this is not valid TOML !!!").expect("write broken config");

    // The WM must start anyway — fallback chain: broken primary → backup →
    // built-in default. A broken config can never brick the session.
    let mut wm = common::Wm::start_with(&xvfb, Some(&broken));
    assert!(wm.alive(), "WM refused to start with a broken config");

    let client = common::Client::connect(&xvfb);
    let win = client.create_window("fallback", false);
    client.map_window(win);
    assert_eq!(
        client.wait_tiled(win),
        FULL,
        "WM does not tile with a fallback config"
    );

    // The fallback was reported on stderr.
    let stderr = wm.stderr();
    assert!(
        stderr.contains("fallback"),
        "WM did not report the config fallback: {stderr}"
    );
}

#[test]
fn broken_config_on_reload_is_rejected_and_wm_survives() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let win = env.client.create_window("reload-test", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);

    // Break the config file the WM is running with.
    let config_path = env.wm.config_path.clone().expect("hermetic config path");
    fs::write(&config_path, "!!! broken !!!").expect("break the config");

    // The CLI reload must fail cleanly with reload_failed…
    let out = Command::new(wm_bin())
        .arg("reload")
        .env(SOCKET_ENV_VAR, &env.wm.socket)
        .output()
        .expect("failed to run the reload CLI");
    assert!(
        !out.status.success(),
        "reload of a broken config must fail, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("reload_failed"),
        "reload did not report reload_failed: {stderr}"
    );

    // …the WM stays up, and the running window keeps its tiled geometry.
    assert!(env.wm.alive(), "WM died on a broken reload");
    assert_eq!(
        env.client.wait_tiled(win),
        FULL,
        "window geometry broke on reload"
    );
}

#[test]
fn injected_panic_does_not_kill_the_event_loop() {
    let Some(xvfb) = common::Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };

    // The test hook panics inside the supervisor right after the 2nd processed
    // event — the loop must keep processing everything afterwards.
    let mut wm = common::Wm::start_with_env(
        &xvfb,
        Some(&hermetic_config()),
        &[("I3NEU_TEST_PANIC_AFTER_EVENTS", "2")],
    );

    let client = common::Client::connect(&xvfb);
    let mut wins = Vec::with_capacity(5);
    for i in 0..5 {
        let win = client.create_window(&format!("win-{i}"), false);
        client.map_window(win);
        wins.push(win);
    }
    assert_tiles_screen(&client.wait_tiles(&wins));

    assert!(wm.alive(), "WM died on the injected panic");
    assert!(
        wm.stderr().contains("injected panic"),
        "the panic hook never fired (stderr: {})",
        wm.stderr()
    );
}

/// Phase 4 (persistence): a corrupted state file must not brick startup —
/// the WM has to come up with an empty session instead. Ignored until
/// persistence lands; see plan.md.
#[test]
#[ignore = "Phase 4 (persistence) not implemented yet: corrupted state files must not brick startup"]
fn corrupted_persistence_state_starts_empty() {
    // Once persistence exists: write a corrupted state file next to the
    // config, start the WM, and assert it starts with an empty session
    // (no crash, no refusal).
}
