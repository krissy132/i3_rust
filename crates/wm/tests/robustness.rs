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

    // The new WM adopts the windows that survived the crash (Phase 4); they
    // are tiled again instead of being left unmanaged.
    let restored_rects = env.client.wait_tiles(&wins);
    assert_tiles_screen(&restored_rects);

    // The new WM manages fresh windows normally and puts them into the same
    // tiling as the adopted ones.
    let fresh = env.client.create_window("after-crash", false);
    env.client.map_window(fresh);
    let mut all = wins.clone();
    all.push(fresh);
    assert_tiles_screen(&env.client.wait_tiles(&all));

    // Deliberate specification change in Phase 4: the old windows are not
    // merely alive, they are managed by the new WM — which is exactly what
    // the four rects tiling the screen above prove. The map check stays as a
    // second, independent observation.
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
    // With fallback config (bar enabled by default), the tiling area excludes
    // the bar. The bar starts concurrently with the IPC server, so wait for
    // the final rectangle instead of sampling the first stable tiling (which
    // can still be the full screen before the bar window is mapped).
    let expected_with_bar = Rect::new(0, 28, 1280, 692);
    client.wait_rects(&[(win, expected_with_bar)]);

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
/// the WM has to come up with an empty session instead, and the unusable file
/// is moved aside so the next start does not parse it again.
#[test]
fn corrupted_persistence_state_starts_empty() {
    let variants: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("truncated", br#"{"version":1,"session_token":"abc""#.to_vec()),
        (
            "binary garbage",
            vec![0x00, 0xff, 0xfe, 0x7f, 0x01, 0x02, 0x03],
        ),
        ("valid JSON, wrong schema", br#"{"hello":"world"}"#.to_vec()),
        (
            "unsupported version",
            br#"{"version":999,"session_token":"abc","next_orientation":"vertical","tree":{"version":1,"nodes":[],"root":null,"focused":null}}"#
                .to_vec(),
        ),
        (
            "invalid tree (cycle)",
            br#"{"version":1,"session_token":"abc","next_orientation":"vertical","tree":{"version":1,"nodes":[{"type":"split","orientation":"horizontal","percent":0.5,"first":1,"second":1},{"type":"split","orientation":"vertical","percent":0.5,"first":0,"second":0}],"root":0,"focused":null}}"#
                .to_vec(),
        ),
        (
            "oversized file",
            vec![b'x'; (i3neu_wm::persist::MAX_STATE_BYTES + 10) as usize],
        ),
    ];

    for (name, content) in variants {
        let Some(xvfb) = common::Xvfb::start() else {
            println!("{SKIP_MSG}");
            return;
        };
        let client = common::Client::connect(&xvfb);
        let state_dir = unique(&format!("corrupt-{name}"));
        fs::create_dir_all(&state_dir).expect("create state directory");
        let state_path = state_dir.join("state.json");
        fs::write(&state_path, &content).expect("write corrupt state file");

        let mut wm = common::Wm::start_with_state(&xvfb, Some(&hermetic_config()), &state_path);
        assert!(
            wm.alive(),
            "{name}: WM refused to start with a corrupt state file"
        );
        wm.wait_stderr("persisted state is unusable");
        assert!(
            state_dir.join("state.json.corrupt").exists(),
            "{name}: the corrupt file was not moved aside"
        );

        // Empty session: the first window fills the whole screen instead of
        // being fitted into a persisted tree.
        let win = client.create_window(&format!("corrupt-{name}"), false);
        client.map_window(win);
        assert_eq!(
            client.wait_tiled(win),
            FULL,
            "{name}: WM did not start with an empty session"
        );

        drop(wm);
        drop(xvfb);
        let _ = fs::remove_dir_all(&state_dir);
    }
}
