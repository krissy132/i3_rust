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
    oversized
        .write_line(&"x".repeat(2 * 1024 * 1024))
        .expect("write oversized line");
    assert!(
        oversized
            .read_line()
            .expect("read after oversized line")
            .is_none(),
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

/// The raw-socket tests above are Unix-only; this stub keeps the suite
/// visibly skipping on platforms without Unix sockets instead of silently
/// running nothing.
#[test]
#[cfg(not(unix))]
fn raw_ipc_tests_require_unix() {
    println!("{SKIP_MSG} (raw IPC sockets are Unix-only)");
}
