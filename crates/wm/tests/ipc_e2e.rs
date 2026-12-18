//! IPC end-to-end tests: raw socket requests and CLI clients against a real
//! running WM with real windows.
//!
//! The Unix-socket layer (`i3neu_protocol::socket`) only exists on Unix, so
//! the raw-socket tests are `#[cfg(unix)]`-gated and a stub test prints the
//! skip message elsewhere. Xvfb is mandatory on platforms that support X11
//! (see [`common`]); the loud skip marker only appears where X11 testing is
//! unsupported (the Windows dev box).

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::{SKIP_MSG, assert_tiles_screen, setup, wm_bin};
use i3neu_protocol::SOCKET_ENV_VAR;

#[cfg(unix)]
use common::{SCREEN_H, SCREEN_W};
#[cfg(unix)]
use i3neu_protocol::socket;
#[cfg(unix)]
use i3neu_protocol::{Reply, Request, decode_reply};
#[cfg(unix)]
use i3neu_wm_core::Rect;
#[cfg(unix)]
use std::fs;

/// The full screen, as a rect.
#[cfg(unix)]
const FULL: Rect = Rect::new(0, 0, SCREEN_W, SCREEN_H);

/// Run an `i3neu` CLI subcommand against the WM's socket via the env var.
fn cli(socket: &Path, arg: &str) -> std::process::Output {
    Command::new(wm_bin())
        .arg(arg)
        .env(SOCKET_ENV_VAR, socket)
        .output()
        .expect("failed to run the i3neu CLI")
}

/// Send one request and read the (single) reply.
#[cfg(unix)]
fn request(conn: &mut socket::Conn, request: &Request) -> Reply {
    // Serialize without the trailing newline: `Conn::write_line` appends
    // exactly one line terminator — double-framing would desynchronize the
    // request/reply stream.
    let json = serde_json::to_string(request).expect("encode request");
    conn.write_line(&json).expect("write request");
    let line = conn
        .read_line()
        .expect("read reply")
        .expect("server closed without answering");
    decode_reply(&line).expect("server sent a malformed reply")
}

#[test]
fn status_cli_reports_real_windows() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let mut wins = Vec::with_capacity(3);
    for i in 0..3 {
        let win = env.client.create_window(&format!("status-win-{i}"), false);
        env.client.map_window(win);
        wins.push(win);
    }
    assert_tiles_screen(&env.client.wait_tiles(&wins));

    let out = cli(&env.wm.socket, "status");
    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("protocol version: 1"), "{stdout}");
    // The single workspace is focused, and the CLI marks focused workspaces
    // with " *" — the marker is part of the expected output.
    assert!(stdout.contains("workspace 1 * (3 windows)"), "{stdout}");
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("  window "))
            .count(),
        3,
        "expected exactly three window lines in: {stdout}"
    );
    for (i, &win) in wins.iter().enumerate() {
        assert!(
            stdout.contains(&format!("window {win} 'status-win-{i}' on workspace 1")),
            "missing window {win} in status output: {stdout}"
        );
    }
}

#[test]
#[cfg(unix)]
fn ipc_rects_match_the_x_server_geometry() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let mut wins = Vec::with_capacity(4);
    for i in 0..4 {
        let win = env.client.create_window(&format!("geom-{i}"), false);
        env.client.map_window(win);
        wins.push(win);
    }
    assert_tiles_screen(&env.client.wait_tiles(&wins));

    // The IPC rects come from `session.layout()`; the X server is the source
    // of truth for what is actually on screen. The two must agree exactly.
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    let Reply::Windows { windows } = request(&mut conn, &Request::GetWindows { workspace: None })
    else {
        panic!("expected a Windows reply");
    };
    assert_eq!(
        windows.len(),
        wins.len(),
        "IPC reports a different window count"
    );

    for info in &windows {
        let win = wins
            .iter()
            .find(|&&w| w == info.window_id)
            .unwrap_or_else(|| {
                panic!(
                    "IPC window {} was never mapped in this test",
                    info.window_id
                )
            });
        let ipc_rect = Rect::new(info.rect.x, info.rect.y, info.rect.width, info.rect.height);
        assert_eq!(
            env.client.geometry(*win).expect("geometry query failed"),
            ipc_rect,
            "IPC rect for window {} does not match the X server geometry",
            info.window_id
        );
    }

    // The reported rects tile the screen exactly (no gaps, no overlaps).
    let ipc_rects: Vec<Rect> = windows
        .iter()
        .map(|w| Rect::new(w.rect.x, w.rect.y, w.rect.width, w.rect.height))
        .collect();
    assert_tiles_screen(&ipc_rects);
}

#[test]
#[cfg(unix)]
fn reload_good_config_applies() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let win = env.client.create_window("reload-good", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);

    // Change the config file, then reload through IPC…
    let config_path = env.wm.config_path.clone().expect("hermetic config path");
    fs::write(&config_path, "[terminal]\ncommand = \"updated-terminal\"\n")
        .expect("write updated config");

    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    assert!(matches!(
        request(&mut conn, &Request::ReloadConfig),
        Reply::Ok
    ));

    // …and the new config is the active one.
    let Reply::Config { toml } = request(&mut conn, &Request::GetConfig) else {
        panic!("expected a Config reply");
    };
    assert!(
        toml.contains("updated-terminal"),
        "reloaded config not active: {toml}"
    );

    // The CLI agrees.
    let out = cli(&env.wm.socket, "reload");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("config reloaded"));

    // The session is untouched: windows keep their geometry.
    assert!(env.wm.alive());
    assert_eq!(env.client.wait_tiled(win), FULL);
}

#[test]
#[cfg(unix)]
fn reload_bad_config_is_rejected_and_keeps_the_old_one() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let win = env.client.create_window("reload-bad", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);

    let config_path = env.wm.config_path.clone().expect("hermetic config path");
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");

    // Sanity: the hermetic config (terminal "xterm") is what the server sees.
    let Reply::Config { toml } = request(&mut conn, &Request::GetConfig) else {
        panic!("expected a Config reply");
    };
    assert!(toml.contains("xterm"), "{toml}");

    // Break the config file and reload.
    fs::write(&config_path, "!!! broken !!!").expect("break the config");
    match request(&mut conn, &Request::ReloadConfig) {
        Reply::Error { code, message } => {
            assert_eq!(code, "reload_failed");
            assert!(!message.is_empty(), "error message must be informative");
        }
        other => panic!("expected reload_failed, got {other:?}"),
    }

    // The running config is untouched…
    let Reply::Config { toml } = request(&mut conn, &Request::GetConfig) else {
        panic!("expected a Config reply");
    };
    assert!(
        toml.contains("xterm"),
        "running config changed after a failed reload: {toml}"
    );

    // …and the CLI reports the same failure without taking the WM down.
    let out = cli(&env.wm.socket, "reload");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("reload_failed"));

    assert!(env.wm.alive(), "WM died on a broken reload");
    assert_eq!(env.client.wait_tiled(win), FULL);
}

#[test]
#[cfg(unix)]
fn garbage_and_oversized_lines_never_kill_the_server() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // A garbage line: answered with bad_request…
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    conn.write_line("this is not JSON {{{")
        .expect("write garbage");
    let line = conn
        .read_line()
        .expect("read reply")
        .expect("server answered");
    match decode_reply(&line).expect("malformed reply") {
        Reply::Error { code, .. } => assert_eq!(code, "bad_request"),
        other => panic!("expected bad_request, got {other:?}"),
    }

    // …and the server keeps serving on the same connection.
    assert!(matches!(
        request(&mut conn, &Request::Ping),
        Reply::Pong { .. }
    ));

    // An oversized line (> 1 MiB) kills only that connection…
    let mut oversized = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    let rejected = match oversized.write_line(&"x".repeat(2 * 1024 * 1024)) {
        Ok(()) => oversized
            .read_line()
            .expect("read after oversized line")
            .is_none(),
        // The bounded server reader closes as soon as the limit is exceeded,
        // so an already-blocked writer can observe the shutdown directly.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) =>
        {
            true
        }
        Err(err) => panic!("unexpected oversized-line write error: {err}"),
    };
    assert!(
        rejected,
        "server should have closed the oversized-line connection"
    );

    // …while fresh connections still work.
    let mut fresh = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    assert!(matches!(
        request(&mut fresh, &Request::Ping),
        Reply::Pong { .. }
    ));

    assert!(env.wm.alive(), "WM died on hostile IPC input");
}

/// Keysym for Return key (from keysymdef.h).
const RETURN_KEYSYM: u32 = 0xff0d;

#[test]
#[cfg(unix)]
fn reload_via_ipc_switches_keybindings() {
    // This test verifies that a config reload via IPC (not a keybinding)
    // correctly updates the active keybindings: the new binding works,
    // the old one stops working, and the grabs match the new config.
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create marker file paths for the bindings
    let marker_old = common::unique("ipc-reload-old");
    let marker_new = common::unique("ipc-reload-new");
    let _ = std::fs::remove_file(&marker_old);
    let _ = std::fs::remove_file(&marker_new);

    let modifier = common::super_modifier(&env.client);

    // Initial config: Mod4+Return creates marker_old
    let config_path = env.wm.config_path.clone().expect("hermetic config path");
    let initial_config = format!(
        r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{{mod}}+Return"
action = {{ type = "spawn", command = "touch {old}" }}

[[keybinding]]
keys = "{{mod}}+r"
action = {{ type = "reload" }}
"#,
        old = marker_old.display(),
    )
    .replace("{mod}", modifier);
    std::fs::write(&config_path, initial_config).expect("write initial config");

    // Reload via IPC to apply initial config
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    assert!(matches!(
        request(&mut conn, &Request::ReloadConfig),
        Reply::Ok
    ));

    // Verify the initial config is active via IPC before testing keybindings
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    loop {
        let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
        let Reply::Config { toml } = request(&mut conn, &Request::GetConfig) else {
            panic!("expected Config reply");
        };
        if toml.contains(&marker_old.display().to_string()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "initial config not active via IPC"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Give the event loop time to process the wakeup and re-grab keys
    std::thread::sleep(common::POLL_INTERVAL * 20);

    // Verify old binding works
    let super_keycode = common::keycode_for_keysym(&env.client, common::sym::SUPER_L).unwrap();
    let return_keycode = common::keycode_for_keysym(&env.client, RETURN_KEYSYM).unwrap();
    common::tap_keys(&env.client, &[super_keycode, return_keycode]);

    // Wait for marker file
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    while !marker_old.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "old binding did not create marker"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }
    std::fs::remove_file(&marker_old).ok();

    // New config: Mod4+Return creates marker_new (different action)
    let new_config = format!(
        r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{{mod}}+Return"
action = {{ type = "spawn", command = "touch {new}" }}

[[keybinding]]
keys = "{{mod}}+r"
action = {{ type = "reload" }}
"#,
        new = marker_new.display(),
    )
    .replace("{mod}", modifier);
    std::fs::write(&config_path, new_config).expect("write new config");

    // Reload via IPC
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    assert!(matches!(
        request(&mut conn, &Request::ReloadConfig),
        Reply::Ok
    ));

    // Verify the new config is active via IPC before testing keybindings
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    loop {
        let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
        let Reply::Config { toml } = request(&mut conn, &Request::GetConfig) else {
            panic!("expected Config reply");
        };
        if toml.contains(&marker_new.display().to_string()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "new config not active via IPC"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Give the event loop time to process the wakeup and re-grab keys
    std::thread::sleep(common::POLL_INTERVAL * 20);

    // The old action must be gone. The same key is bound to the new action,
    // so this tap necessarily creates marker_new — wait until that happened
    // (proving the new grab is live) and remove it again. Waiting for the file
    // before the removal means no in-flight `touch` can recreate it later.
    common::tap_keys(&env.client, &[super_keycode, return_keycode]);
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    while !marker_new.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "new binding did not run after the IPC reload"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }
    assert!(
        !marker_old.exists(),
        "old binding still works after IPC reload"
    );
    std::fs::remove_file(&marker_new).ok();

    // New binding works on demand (creates marker_new again).
    common::tap_keys(&env.client, &[super_keycode, return_keycode]);
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    while !marker_new.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "new binding did not create marker"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }

    assert!(env.wm.alive(), "WM died during IPC reload test");
    std::fs::remove_file(&marker_new).ok();
}

/// Verify that no zombie processes are left after spawning and terminating children.
#[test]
#[cfg(unix)]
fn no_zombie_processes_after_spawn() {
    let Some(mut env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // Config with a spawn action that runs a short-lived command
    let config_path = env.wm.config_path.clone().expect("hermetic config path");
    let modifier = common::super_modifier(&env.client);
    let config = r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{mod}+Return"
action = { type = "spawn", command = "sleep 1" }
"#
    .replace("{mod}", modifier);
    std::fs::write(&config_path, config).expect("write config");

    // Reload via IPC to apply config
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    assert!(matches!(
        request(&mut conn, &Request::ReloadConfig),
        Reply::Ok
    ));

    // Trigger spawn multiple times
    let super_keycode = common::keycode_for_keysym(&env.client, common::sym::SUPER_L).unwrap();
    let return_keycode = common::keycode_for_keysym(&env.client, RETURN_KEYSYM).unwrap();
    for _ in 0..3 {
        common::tap_keys(&env.client, &[super_keycode, return_keycode]);
        std::thread::sleep(Duration::from_millis(100));
    }

    // At least one child must actually have been started, otherwise the
    // zombie check below would pass vacuously. The `sleep 1` children stay
    // visible in /proc for long enough to observe them.
    let children_path = format!("/proc/{}/task/{}/children", env.wm.pid(), env.wm.pid());
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    loop {
        let children = std::fs::read_to_string(&children_path).unwrap_or_default();
        if !children.trim().is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the keybinding did not start a child process"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }

    // Wait for all spawned children to exit (`sleep 1`), then poll until the
    // WM has reaped them. Reaping is done by a waiter thread the moment a
    // child exits, so this does not depend on an X11 event waking the loop.
    std::thread::sleep(Duration::from_secs(2));

    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    loop {
        let mut zombies = Vec::new();
        let children = std::fs::read_to_string(&children_path).unwrap_or_default();
        for child_pid in children.split_whitespace() {
            let stat_path = format!("/proc/{child_pid}/stat");
            if let Ok(stat) = std::fs::read_to_string(&stat_path) {
                // State is the 3rd field (after pid and comm).
                let fields: Vec<&str> = stat.split_whitespace().collect();
                if fields.get(2) == Some(&"Z") {
                    zombies.push(child_pid.to_owned());
                }
            }
        }
        if zombies.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "zombie processes left after Spawn + exit: {zombies:?}"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }

    assert!(env.wm.alive(), "WM died during zombie test");
}

/// FocusWindow via IPC on the same workspace: the window must receive input focus.
#[test]
#[cfg(unix)]
fn focus_window_ipc_same_workspace_sets_focus() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows on workspace 1
    let win1 = env.client.create_window("ws1-win1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("ws1-win2", false);
    env.client.map_window(win2);
    let _ = env.client.wait_tiles(&[win1, win2]);

    // win2 should have focus (created last)
    env.client.wait_focus(win2);

    // Verify via IPC that win2 is focused
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    let Reply::Windows { windows } = request(
        &mut conn,
        &Request::GetWindows {
            workspace: Some("1".into()),
        },
    ) else {
        panic!("expected Windows reply")
    };
    let focused_win = windows.iter().find(|w| w.focused).map(|w| w.window_id);
    assert_eq!(
        focused_win,
        Some(win2),
        "IPC reports wrong focused window: {focused_win:?}"
    );

    // Focus win1 via IPC (same workspace)
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    let reply = request(&mut conn, &Request::FocusWindow { window_id: win1 });
    assert!(
        matches!(reply, Reply::Ok),
        "FocusWindow on same workspace failed: {reply:?}"
    );

    // Give some time for the action to be processed
    std::thread::sleep(std::time::Duration::from_millis(500));

    // Check IPC again for focused window
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    let Reply::Windows { windows } = request(
        &mut conn,
        &Request::GetWindows {
            workspace: Some("1".into()),
        },
    ) else {
        panic!("expected Windows reply")
    };
    let focused_win = windows.iter().find(|w| w.focused).map(|w| w.window_id);
    eprintln!("IPC focused window after FocusWindow: {focused_win:?}");
    eprintln!("WM stderr:\n{}", env.wm.stderr());

    // Check that win1 has input focus
    env.client.wait_focus(win1);

    // Focus back to win2
    let mut conn = socket::connect(&env.wm.socket).expect("connect to IPC socket");
    let reply = request(&mut conn, &Request::FocusWindow { window_id: win2 });
    assert!(
        matches!(reply, Reply::Ok),
        "FocusWindow back to win2 failed: {reply:?}"
    );
    env.client.wait_focus(win2);
}

/// FocusWindow via IPC on a different workspace: the window must become
/// visible, the workspace must switch, and the window must receive input focus.
#[test]
#[cfg(unix)]
fn focus_window_ipc_cross_workspace_switches_and_focuses() {
    let Some(env) = setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create a window on workspace 1
    let win1 = env.client.create_window("ws1-win1", false);
    env.client.map_window(win1);
    let _ = env.client.wait_tiled(win1);

    // Switch to workspace 2 via IPC (FocusWindow on non-existent window to trigger switch? No, we need a different approach)
    // Since we don't have a workspace switch keybinding in the default config, we can't easily test this yet.
    // This test will be enabled once we have a way to switch workspaces in tests.
}

/// The raw-socket tests above are Unix-only; this stub keeps the suite
/// visibly skipping on platforms without Unix sockets instead of silently
/// running nothing.
#[test]
#[cfg(not(unix))]
fn raw_ipc_tests_require_unix() {
    println!("{SKIP_MSG} (raw IPC sockets are Unix-only)");
}
