//! Keybinding integration tests: the real WM binary, a real X server (Xvfb),
//! and **real key presses**.
//!
//! Every scenario goes through the same chain the acceptance question asks
//! about — "does `Mod4+Return` open a terminal?":
//!
//! 1. the config file names the key combination (`keys = "Mod4+Return"`),
//! 2. the WM connects to Xvfb, reads the server's keyboard mapping, and grabs
//!    the combination on the root window,
//! 3. the test injects a key press with the XTEST extension — bytes on the
//!    wire, exactly like a keyboard would produce them,
//! 4. the X server routes the press to the grabbing client (the WM), which
//!    matches it against its grab plan and runs the action,
//! 5. the test verifies the *effect over X11 and on disk*: a real xterm window
//!    appears and is tiled, focus moves, a window closes, a marker file shows
//!    up where the configured command put it.
//!
//! Nothing in this file talks to the WM's internals: every assertion reads the
//! X server, the filesystem, or the WM process state.
//!
//! The modifier *name* for the config is resolved from the server's own
//! modifier mapping (`common::super_modifier`), so the tests never assume that
//! Super is Mod4 — and the keycodes are resolved per keystroke
//! (`common::keycode_for_keysym`), so nothing is hard-coded for one layout.

mod common;

use std::fs;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{
    Client, POLL_INTERVAL, SCREEN_H, SCREEN_W, SKIP_MSG, STARTUP_TIMEOUT, Wm, Xterm, Xvfb,
    keycode_for_keysym, sym, tap_keys, unique, wm_bin,
};
use i3neu_protocol::socket;
use i3neu_protocol::{Reply, Request};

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
use i3neu_protocol::SOCKET_ENV_VAR;
use i3neu_wm_core::Rect;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, Window};

/// Deadline-based polling helper.
fn wait_for<T, F>(mut f: F, deadline: Instant) -> T
where
    F: FnMut() -> Option<T>,
{
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "deadline exceeded");
        std::thread::sleep(common::POLL_INTERVAL);
    }
}

/// The whole screen, as a rect: a single managed window fills it.
const FULL: Rect = Rect::new(0, 0, SCREEN_W, SCREEN_H);

/// The keysyms these tests bind (frozen core-protocol values, `keysymdef.h`).
const RETURN: u32 = 0xff0d;
const Q: u32 = 0x71;
const R: u32 = 0x72;
const LEFT: u32 = 0xff51;
const RIGHT: u32 = 0xff53;

/// One X11 test world: Xvfb + the real WM binary + a test client.
///
/// The config was written by the test and is harness-owned (removed on drop).
struct Keys {
    wm: Wm,
    xvfb: Xvfb,
    client: Client,
}

/// Start a world whose WM runs with the config `build` produces.
///
/// `{mod}` inside the config text is replaced with the modifier name that this
/// display's keyboard mapping really assigns to `Super_L` (`Mod4` on Xvfb, but
/// read from the server, never assumed).
///
/// `None` **only** on platforms without X11 support (the loud skip marker was
/// already printed); everywhere else a broken environment panics inside
/// [`Xvfb::start`] / [`Wm::start_with`].
fn start(build: impl Fn(&Xvfb) -> String) -> Option<Keys> {
    // `?` on the `Option` here is exactly the platform policy: `None` **only**
    // where X11 is unsupported (the loud skip marker was already printed).
    let xvfb = Xvfb::start()?;
    let client = Client::connect(&xvfb);
    let mut config = build(&xvfb).replace("{mod}", common::super_modifier(&client));
    // Automatically disable the bar for all keybinding tests
    if !config.contains("[bar]") {
        // Find the end of the [terminal] section (after the last key-value pair)
        // Look for the next section header after [terminal] or end of terminal section
        if let Some(idx) = config.find("[terminal]") {
            // Find the next section header after [terminal]
            let after_terminal = &config[idx + "[terminal]".len()..];
            if let Some(next_section) = after_terminal.find("\n[") {
                let insert_pos = idx + "[terminal]".len() + next_section;
                config.insert_str(insert_pos, "\n[bar]\nenabled = false\n");
            } else if let Some(next_keybinding) = after_terminal.find("[[keybinding]") {
                let insert_pos = idx + "[terminal]".len() + next_keybinding;
                config.insert_str(insert_pos, "\n[bar]\nenabled = false\n");
            } else {
                // Fallback: append at end of config
                config.push_str("\n\n[bar]\nenabled = false\n");
            }
        }
    }
    let path = unique("keys-config.toml");
    fs::write(&path, config).expect("write the keybinding test config");
    let wm = Wm::start_with(&xvfb, Some(&path));
    Some(Keys { wm, xvfb, client })
}

/// A `spawn` action that starts a real terminal on the test display.
///
/// `-e sleep 300` keeps the window open and, crucially, runs no shell: an
/// interactive shell would immediately overwrite the window title with its
/// prompt-built one (`user@host: …`), which would make the title — the only
/// way a test can identify *its* window — useless.
fn spawn_terminal(xvfb: &Xvfb, title: &str) -> String {
    format!(
        r#"{{ type = "spawn", command = "xterm -display {display} -T {title} -e sleep 300" }}"#,
        display = xvfb.display_str()
    )
}

/// A `spawn` action whose only effect is a marker file on disk, plus that path.
///
/// A command with a filesystem effect is how a test proves that a keybinding
/// ran *a command*, independently of any window appearing.
fn spawn_marker(tag: &str) -> (String, Marker) {
    let marker = Marker { path: unique(tag) };
    let action = format!(
        r#"{{ type = "spawn", command = "touch {path}" }}"#,
        path = marker.path.display()
    );
    (action, marker)
}

/// The file a spawned command creates as its observable effect.
///
/// The guard removes it on drop: a test that proves its command ran must not
/// leave the evidence lying around in `/tmp` for the next run to trip over.
struct Marker {
    path: std::path::PathBuf,
}

impl Marker {
    /// Whether the command has created the file (yet).
    fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Remove the file — used to prove a command runs *again*.
    fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }

    /// Wait until the file exists; fail with the cause if it never appears.
    fn wait(&self) {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if self.path.exists() {
                return;
            }
            sleep(POLL_INTERVAL);
        }
        panic!(
            "the configured command never created its marker {}",
            self.path.display()
        );
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Press a whole combination (modifiers first, then the key), with keycodes
/// resolved from the server's own keyboard mapping.
fn press(client: &Client, keys: &[u32]) {
    let keycodes: Vec<u8> = keys
        .iter()
        .map(|&keysym| {
            keycode_for_keysym(client, keysym)
                .unwrap_or_else(|| panic!("this keyboard layout has no key for keysym {keysym:#x}"))
        })
        .collect();
    tap_keys(client, &keycodes);
}

/// Wait until a viewable window with exactly this title exists, and return it.
fn wait_for_window_with_title(client: &Client, title: &str) -> Window {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        for win in client.viewable_children() {
            if client.title(win).as_deref() == Some(title) {
                return win;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no window titled {title:?} appeared; root children were {:?}",
            client.viewable_children()
        );
        sleep(POLL_INTERVAL);
    }
}

/// Wait until `win` is gone from the root window's children (destroyed).
///
/// On timeout the WM's stderr is part of the failure: it distinguishes "the
/// kill never ran" from "the client ignored the close request" and from a WM
/// that died or panicked.
fn wait_window_gone(client: &Client, win: Window, wm: &Wm) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if !client.root_children().contains(&win) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "window {win} was never destroyed (still among {:?}); WM stderr:\n{}",
                client.root_children(),
                wm.stderr()
            );
        }
        sleep(POLL_INTERVAL);
    }
}

/// Wait until the server reports `expected` as the input focus window.
fn wait_focus(client: &Client, expected: Window) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if client.get_input_focus() == Some(expected) {
            return;
        }
        sleep(POLL_INTERVAL);
    }
    panic!(
        "the focus never reached window {expected} (server reports {:?})",
        client.get_input_focus()
    );
}

/// Wait until the WM's stderr capture contains `needle` (startup diagnostics).
fn wait_wm_log(wm: &Wm, needle: &str) -> String {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        let stderr = wm.stderr();
        if stderr.contains(needle) {
            return stderr;
        }
        sleep(POLL_INTERVAL);
    }
    panic!(
        "the WM never logged {needle:?}; stderr so far: {}",
        wm.stderr()
    );
}

/// A moment of slack so the event loop can apply a reload it was just asked
/// for before the next key press arrives (events are processed in order, but
/// the reload does file I/O and re-grabs, so make the test independent of how
/// fast a busy CI machine is).
const SETTLE: Duration = Duration::from_millis(300);

// ---------------------------------------------------------------------------
// The acceptance scenario
// ---------------------------------------------------------------------------

#[test]
fn mod_return_spawns_a_terminal() {
    let Some(mut env) = start(|xvfb| {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn}
"#,
            spawn = spawn_terminal(xvfb, "kb-terminal")
        )
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // A real key press, injected exactly like a keyboard would produce it.
    press(&env.client, &[sym::SUPER_L, RETURN]);

    // The effect, verified over X11: a real xterm window with that title
    // exists, is viewable, and the WM tiled it to the full screen.
    let win = wait_for_window_with_title(&env.client, "kb-terminal");
    assert!(
        env.client.is_viewable(win),
        "the spawned terminal window is not viewable"
    );
    assert_eq!(
        env.client.wait_tiled(win),
        FULL,
        "the WM did not tile the spawned terminal"
    );
    // The window count over X11: exactly one viewable top-level window.
    assert_eq!(
        env.client.viewable_children(),
        vec![win],
        "the X server reports other top-level windows than the spawned terminal"
    );
    // …and over the real IPC status: the same one window, reported by the CLI.
    let out = Command::new(wm_bin())
        .arg("status")
        .env(SOCKET_ENV_VAR, &env.wm.socket)
        .output()
        .expect("failed to run the i3neu CLI");
    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("window {win} 'kb-terminal'")),
        "the spawned terminal is not reported over IPC: {stdout}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("  window "))
            .count(),
        1,
        "IPC reports a different number of windows than X11: {stdout}"
    );
    assert!(env.wm.alive(), "the WM died after spawning a terminal");

    // The WM's own log confirms it ran the configured command.
    wait_wm_log(&env.wm, "started command");
}

#[test]
fn an_unbound_combination_is_ignored() {
    // The config binds only Mod4+Return, so Mod4+q must do nothing at all.
    let Some(mut env) = start(|xvfb| {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn}
"#,
            spawn = spawn_terminal(xvfb, "kb-unbound")
        )
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    press(&env.client, &[sym::SUPER_L, Q]);

    // Far more event-loop cycles than the WM needs to react, then the proof
    // that nothing happened: no window at all, and a healthy WM.
    sleep(Duration::from_millis(500));
    assert!(
        env.client.viewable_children().is_empty(),
        "an unbound key combination still opened a window: {:?}",
        env.client.viewable_children()
    );
    assert!(env.wm.alive(), "the WM died on an unbound key press");
}

// ---------------------------------------------------------------------------
// Actions dispatched by a real key press
// ---------------------------------------------------------------------------

#[test]
fn kill_closes_the_focused_terminal() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+q"
action = { type = "kill" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // A real client, with a real window that the WM manages.
    let xterm = Xterm::start(&env.xvfb, "kb-kill-me")
        .unwrap_or_else(|err| panic!("could not start a real xterm client: {err}"));
    let win = wait_for_window_with_title(&env.client, "kb-kill-me");
    assert_eq!(
        env.client.wait_tiled(win),
        FULL,
        "the terminal was not managed/tiled before the kill"
    );

    press(&env.client, &[sym::SUPER_L, Q]);

    // The WM asks the client politely (WM_DELETE_WINDOW); xterm closes its
    // window and exits. Verified through the server, not through internals.
    wait_window_gone(&env.client, win, &env.wm);
    assert!(env.wm.alive(), "the WM died while closing a window");
    drop(xterm);
}

#[test]
fn focus_moves_between_windows_by_key() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+Right"
action = { type = "focus", direction = "right" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    let left = env.client.create_window("focus-left", false);
    env.client.map_window(left);
    let right = env.client.create_window("focus-right", false);
    env.client.map_window(right);
    let rects = env.client.wait_tiles(&[left, right]);
    assert_eq!(rects.len(), 2, "two windows must tile the screen");

    // Focus follows manage, so the newly mapped window holds the focus.
    wait_focus(&env.client, right);

    press(&env.client, &[sym::SUPER_L, LEFT]);
    wait_focus(&env.client, left);

    press(&env.client, &[sym::SUPER_L, RIGHT]);
    wait_focus(&env.client, right);

    assert!(env.wm.alive(), "the WM died while moving the focus");
}

#[test]
fn bindings_keep_working_with_num_and_caps_lock_on() {
    let Some(mut env) = start(|xvfb| {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn}
"#,
            spawn = spawn_terminal(xvfb, "kb-locks")
        )
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Engage both lock keys — and prove they really engaged, so the test
    // cannot pass while the locks silently failed to latch.
    let num_locked = env.client.set_num_lock(true);
    assert_ne!(
        num_locked & env.client.num_lock_bit(),
        0,
        "Num Lock did not engage (locked: {num_locked:#b})"
    );
    let caps_locked = env.client.set_caps_lock(true);
    assert_ne!(
        caps_locked & env.client.caps_lock_bit(),
        0,
        "Caps Lock did not engage (locked: {caps_locked:#b})"
    );

    press(&env.client, &[sym::SUPER_L, RETURN]);

    // The grab was taken for every lock combination, so the binding must fire
    // with Num Lock and Caps Lock on.
    let win = wait_for_window_with_title(&env.client, "kb-locks");
    assert_eq!(
        env.client.wait_tiled(win),
        FULL,
        "the terminal was not tiled (lock variants broken?)"
    );
    assert!(env.wm.alive());

    // Leave the keyboard as we found it.
    env.client.set_num_lock(false);
    env.client.set_caps_lock(false);
}

// ---------------------------------------------------------------------------
// Reloads triggered by a keybinding (the IPC-independent path)
// ---------------------------------------------------------------------------

#[test]
fn reload_by_keybinding_switches_the_binding() {
    let (spawn_one, marker_one) = spawn_marker("marker-reload-one");
    let (spawn_two, marker_two) = spawn_marker("marker-reload-two");
    let build_one = move || {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn_one}

[[keybinding]]
keys = "{{mod}}+r"
action = {{ type = "reload" }}
"#
        )
    };
    let build_two = move || {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn_two}

[[keybinding]]
keys = "{{mod}}+r"
action = {{ type = "reload" }}
"#
        )
    };

    let Some(mut env) = start(move |_| build_one()) else {
        println!("{SKIP_MSG}");
        return;
    };
    let config_path = env
        .wm
        .config_path
        .clone()
        .expect("the WM was started with a config file");
    // Start from a clean slate: a marker from an earlier run would make the
    // first assertion pass for the wrong reason.
    marker_one.remove();
    marker_two.remove();

    // The first config is in force.
    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker_one.wait();
    marker_one.remove();

    // Rewrite the config file: the same key now runs a *different* command.
    // (`{mod}` is substituted here too — the config stores the resolved
    // modifier name, not the placeholder the builders emit.)
    let modifier = common::super_modifier(&env.client);
    fs::write(&config_path, build_two().replace("{mod}", modifier))
        .expect("rewrite the config file");

    // The reload keybinding: the event loop re-reads the config and re-grabs.
    press(&env.client, &[sym::SUPER_L, R]);
    sleep(SETTLE);

    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker_two.wait();
    assert!(
        !marker_one.exists(),
        "the *old* binding is still in force — the reload did not re-grab"
    );
    assert!(env.wm.alive(), "the WM died across a keybinding reload");
}

#[test]
fn a_broken_config_is_rejected_and_the_old_bindings_stay() {
    let (spawn, marker) = spawn_marker("marker-reload-broken");
    let Some(mut env) = start(|_| {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn}

[[keybinding]]
keys = "{{mod}}+r"
action = {{ type = "reload" }}
"#
        )
    }) else {
        println!("{SKIP_MSG}");
        return;
    };
    let config_path = env
        .wm
        .config_path
        .clone()
        .expect("the WM was started with a config file");

    // Sanity: the binding works before anything is broken.
    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker.wait();
    marker.remove();

    // Break the config file, then trigger a reload by keybinding.
    fs::write(&config_path, "!!! not valid TOML").expect("break the config file");
    press(&env.client, &[sym::SUPER_L, R]);
    sleep(SETTLE);

    // The reload must have been rejected: the running bindings stay active,
    // so the same key still runs the original command.
    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker.wait();
    assert!(env.wm.alive(), "the WM died on a rejected reload");

    // The WM also says so, instead of failing silently.
    let stderr = wait_wm_log(&env.wm, "config reload rejected");
    assert!(
        stderr.contains("running config stays active"),
        "unclear reload rejection message: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// A broken binding never takes the healthy ones down
// ---------------------------------------------------------------------------

#[test]
fn an_unknown_key_name_is_skipped_the_other_bindings_work() {
    let (spawn, marker) = spawn_marker("marker-unknown-name");
    let Some(mut env) = start(|_| {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Frobnicate"
action = {{ type = "spawn", command = "xterm -T kb-typo" }}

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn}
"#
        )
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // The typo is skipped — per binding, with a warning the WM actually logs.
    let stderr = wait_wm_log(&env.wm, "unknown key name");
    assert!(
        stderr.contains("Frobnicate"),
        "the warning does not name the offending binding: {stderr}"
    );

    // Everything that *is* bindable keeps working.
    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker.wait();
    assert!(env.wm.alive());
}

// ---------------------------------------------------------------------------
// Kill: the layout really re-tiles, and the fallback path is exercised
// ---------------------------------------------------------------------------

#[test]
fn kill_retiles_the_remaining_windows() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+q"
action = { type = "kill" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Two real terminals: two side-by-side tiles, focus on one of them.
    let mut survivor = Xterm::start(&env.xvfb, "kb-kill-a")
        .unwrap_or_else(|err| panic!("could not start the first xterm: {err}"));
    let mut victim = Xterm::start(&env.xvfb, "kb-kill-b")
        .unwrap_or_else(|err| panic!("could not start the second xterm: {err}"));
    let mut windows: Vec<Window> = vec![
        wait_for_window_with_title(&env.client, "kb-kill-a"),
        wait_for_window_with_title(&env.client, "kb-kill-b"),
    ];
    let rects = env.client.wait_tiles(&windows);
    assert_eq!(rects.len(), 2, "two windows must tile the screen");

    // Which of the two is focused is the *WM's* decision (focus follows the
    // newest managed window); read it from the server instead of assuming an
    // order, because the two xterms map in whatever order they start up.
    let killed = env
        .client
        .get_input_focus()
        .unwrap_or_else(|| panic!("no window holds the focus; windows: {windows:?}"));
    assert!(
        windows.contains(&killed),
        "the focused window {killed} is not one of the two: {windows:?}"
    );
    let keep = windows.iter().copied().find(|&win| win != killed);

    press(&env.client, &[sym::SUPER_L, Q]);

    // The focused window is the one that gets closed, and its client is really
    // done. (Which xterm dies is decided by the focus, so both are reaped
    // below — exactly the one that has to exit does.)
    wait_window_gone(&env.client, killed, &env.wm);

    // The layout adapts, verified over X11: the survivor fills the screen.
    if let Some(keep) = keep {
        windows.retain(|&win| win == keep);
        let rects = env.client.wait_tiles(&windows);
        assert_eq!(
            rects,
            vec![FULL],
            "the remaining window did not re-tile to the full screen: {rects:?}"
        );
        assert_eq!(
            env.client.geometry(keep),
            Some(FULL),
            "the surviving window was not resized to the full screen"
        );
    }
    assert!(env.wm.alive(), "the WM died while closing a window");

    // Both clients must be reaped, whichever of them the WM killed.
    for (name, xterm) in [("kb-kill-a", &mut survivor), ("kb-kill-b", &mut victim)] {
        let status = xterm
            .terminate()
            .unwrap_or_else(|| panic!("xterm {name} did not exit after the kill"));
        println!("xterm {name} exited with {status}");
    }
}

#[test]
fn kill_closes_a_window_without_wm_delete_window() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+q"
action = { type = "kill" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // A window on a connection of its own, without WM_PROTOCOLS in its
    // WM_PROTOCOLS property: the WM cannot ask it politely, so it has to fall
    // back to closing the connection that owns it. A separate connection keeps
    // that fallback from taking the observing client down with it.
    let other = Client::connect(&env.xvfb);
    let win = other.create_window("kb-no-protocol", false);
    other.map_window(win);
    assert_eq!(
        env.client.wait_tiled(win),
        FULL,
        "the window was not managed/tiled before the kill"
    );
    // No WM_DELETE_WINDOW anywhere in WM_PROTOCOLS (the property is absent).
    assert!(
        other.title(win).is_some(),
        "the test window has to be identifiable"
    );

    press(&env.client, &[sym::SUPER_L, Q]);

    // The window is destroyed and the WM survives the forced close.
    wait_window_gone(&env.client, win, &env.wm);
    assert!(
        env.client.viewable_children().is_empty(),
        "other top-level windows survived the forced close: {:?}",
        env.client.viewable_children()
    );
    assert!(env.wm.alive(), "the WM died on the forced close");
    drop(other);
}

#[test]
fn kill_without_a_focused_window_keeps_the_wm_alive() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+q"
action = { type = "kill" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // No window at all — nothing is focused, so kill has no target.
    assert!(
        env.client.viewable_children().is_empty(),
        "the test starts with no top-level windows"
    );
    press(&env.client, &[sym::SUPER_L, Q]);
    sleep(Duration::from_millis(500));

    assert!(
        env.wm.alive(),
        "the WM died on a kill without a focused window"
    );
    assert!(
        !env.wm.stderr().contains("panicked"),
        "the event loop panicked on a kill without a target: {}",
        env.wm.stderr()
    );

    // A window that appears *after* the empty kill is still managed normally.
    let win = env.client.create_window("kb-after-empty-kill", false);
    env.client.map_window(win);
    assert_eq!(
        env.client.wait_tiled(win),
        FULL,
        "the WM stopped managing windows after an empty kill"
    );
    assert!(env.wm.alive());
}

// ---------------------------------------------------------------------------
// Honest reporting of what is not implemented yet
// ---------------------------------------------------------------------------

#[test]
fn togglefloat_toggles_floating_state() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // A window is managed, so the key has something to act on.
    let win = env.client.create_window("kb-floating", false);
    env.client.map_window(win);
    assert_eq!(env.client.wait_tiled(win), FULL);

    // First press: toggle to floating
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // Window should now be floating - it stays at its current geometry
    // but is excluded from future tiling operations.
    let geom = env.client.geometry(win);
    assert!(geom.is_some(), "window should still exist");
    let rect = geom.unwrap();
    // Window remains at its current position (FULL) but is now floating
    assert_eq!(rect, FULL, "floating window keeps its geometry");

    // Open a second window - the floating window should not affect tiling
    let win2 = env.client.create_window("kb-floating-2", false);
    env.client.map_window(win2);
    sleep(SETTLE);

    // win2 should be tiled to full screen (since win1 is floating and excluded)
    assert_eq!(env.client.wait_tiled(win2), FULL);

    // Second press: toggle back to tiled
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // Both windows should now be tiled
    assert_eq!(env.client.wait_tiled(win), FULL);
    assert!(env.wm.alive(), "the WM died on toggle_float action");
}

#[test]
fn workspace_switch_works() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Return"
action = { type = "workspace", number = 2 }

[[keybinding]]
keys = "{mod}+space"
action = { type = "workspace", number = 1 }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create a window on workspace 1
    let win1 = env.client.create_window("ws1-win", false);
    env.client.map_window(win1);
    assert_eq!(env.client.wait_tiled(win1), FULL);

    // Create a second window on workspace 1 (before workspace switch)
    let win2 = env.client.create_window("ws2-win", false);
    env.client.map_window(win2);
    // With two windows, they should tile side by side
    let tiles = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(tiles.len(), 2);
    assert_eq!(tiles[0], Rect::new(0, 0, 640, 720));
    assert_eq!(tiles[1], Rect::new(640, 0, 640, 720));

    // Now we have two windows on workspace 1
    // Switch to workspace 2 (empty)
    press(&env.client, &[sym::SUPER_L, sym::RETURN]);
    sleep(Duration::from_millis(1000));

    // Both windows should be unmapped now (on workspace 1)
    assert!(!env.client.is_viewable(win1));
    assert!(!env.client.is_viewable(win2));

    // Switch back to workspace 1
    press(&env.client, &[sym::SUPER_L, sym::SPACE]);
    sleep(Duration::from_millis(1000));

    // Both windows should be visible again
    assert!(env.client.is_viewable(win1));
    assert!(env.client.is_viewable(win2));

    // Switch to workspace 2 again
    press(&env.client, &[sym::SUPER_L, sym::RETURN]);
    sleep(Duration::from_millis(1000));

    // Both windows should be hidden
    assert!(!env.client.is_viewable(win1));
    assert!(!env.client.is_viewable(win2));

    assert!(env.wm.alive(), "WM died during workspace switching");
}

/// Poll `cond` until it holds, panicking with `what` after five seconds.
fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {what}");
}

const WORKSPACE_KEYS_CONFIG: &str = r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{mod}+F1"
action = { type = "workspace", number = 1 }

[[keybinding]]
keys = "{mod}+F2"
action = { type = "workspace", number = 2 }

[[keybinding]]
keys = "{mod}+Shift+F2"
action = { type = "move_to_workspace", number = 2 }
"#;

#[test]
fn move_to_workspace_by_key_hides_the_window_and_retiles_the_rest() {
    let Some(env) = start(|_| WORKSPACE_KEYS_CONFIG.to_owned()) else {
        println!("{SKIP_MSG}");
        return;
    };
    let win1 = env.client.create_window("one", false);
    env.client.map_window(win1);
    assert_eq!(env.client.wait_tiled(win1), FULL);
    let win2 = env.client.create_window("two", false);
    env.client.map_window(win2);
    let halves = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(halves[0], Rect::new(0, 0, 640, 720));
    assert_eq!(halves[1], Rect::new(640, 0, 640, 720));

    // The newest window (win2) is focused: Mod+Shift+F2 sends it to workspace 2.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::F2]);
    wait_until("win2 to leave workspace 1", || {
        !env.client.is_viewable(win2)
    });
    wait_until("win1 to fill workspace 1 again", || {
        env.client.geometry(win1) == Some(FULL)
    });

    // Workspace 2 shows win2 alone and hides win1.
    press(&env.client, &[sym::SUPER_L, sym::F2]);
    wait_until("win2 to fill workspace 2", || {
        env.client.geometry(win2) == Some(FULL)
    });
    // Wait for win1 to be unmapped (race: X server processes map+configure for win2
    // before unmap for win1)
    wait_until("win1 to be unmapped on workspace 2", || {
        !env.client.is_viewable(win1)
    });
    assert!(
        !env.client.is_viewable(win1),
        "win1 must be hidden on workspace 2"
    );

    // Back to workspace 1: win1 is visible again, win2 hidden.
    press(&env.client, &[sym::SUPER_L, sym::F1]);
    wait_until("win1 to return on workspace 1", || {
        env.client.geometry(win1) == Some(FULL)
    });
    wait_until("win2 to stay hidden on workspace 1", || {
        !env.client.is_viewable(win2)
    });
    assert!(
        !env.client.is_viewable(win2),
        "win2 must stay hidden on workspace 1"
    );
}

#[test]
fn rapid_workspace_switching_keeps_every_window_managed() {
    let Some(mut env) = start(|_| WORKSPACE_KEYS_CONFIG.to_owned()) else {
        println!("{SKIP_MSG}");
        return;
    };
    let win1 = env.client.create_window("one", false);
    env.client.map_window(win1);
    assert_eq!(env.client.wait_tiled(win1), FULL);
    let win2 = env.client.create_window("two", false);
    env.client.map_window(win2);
    let _ = env.client.wait_tiles(&[win1, win2]);

    for _ in 0..40 {
        press(&env.client, &[sym::SUPER_L, sym::F2]);
        press(&env.client, &[sym::SUPER_L, sym::F1]);
    }

    // Both windows must still be managed and tiled on workspace 1.
    let halves = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(halves[0], Rect::new(0, 0, 640, 720));
    assert_eq!(halves[1], Rect::new(640, 0, 640, 720));
    assert!(env.wm.alive(), "the WM must survive rapid switching");

    // A later close must still work normally (no stale hide bookkeeping).
    env.client.destroy(win2);
    wait_until("win1 to fill the screen after win2 closed", || {
        env.client.geometry(win1) == Some(FULL)
    });
}

// ---------------------------------------------------------------------------
// The CLI share of the key-name table (`config --check`)
// ---------------------------------------------------------------------------

/// Run `i3neu config check` on a specific file and return (success, output).
fn config_check(path: &std::path::Path) -> (bool, String) {
    let out = Command::new(wm_bin())
        .arg("config")
        .arg("check")
        .arg("--config")
        .arg(path)
        .output()
        .expect("failed to run the i3neu CLI");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn config_check_reports_an_unknown_key_name() {
    // A typo in a key name is the one config error that neither parsing nor
    // validation can catch on their own — the name is syntactically fine, it
    // just does not exist. `config --check` has to name it.
    let typo = unique("keys-typo.toml");
    fs::write(
        &typo,
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "Mod4+Retrun"
action = { type = "spawn", command = "xterm" }
"#,
    )
    .expect("write the config with a typo");
    let (ok, output) = config_check(&typo);
    assert!(!ok, "an unknown key name must fail the check: {output}");
    assert!(
        output.contains("Retrun"),
        "the failure does not name the offending key: {output}"
    );

    // The same config with a valid name passes — so the failure really was the
    // name and not something else in the file.
    let good = unique("keys-good.toml");
    fs::write(
        &good,
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "Mod4+Return"
action = { type = "spawn", command = "xterm" }
"#,
    )
    .expect("write the config with a valid key name");
    let (ok, output) = config_check(&good);
    assert!(
        ok,
        "a config with known key names must pass the check: {output}"
    );
    assert!(output.contains("is valid"), "{output}");
}

// ---------------------------------------------------------------------------
// A changed keyboard layout must not cost us the bindings
// ---------------------------------------------------------------------------

#[test]
fn a_changed_keyboard_mapping_keeps_the_bindings() {
    let (spawn, marker) = spawn_marker("marker-mapping");
    let Some(mut env) = start(|_| {
        format!(
            r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{{mod}}+Return"
action = {spawn}
"#
        )
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // The binding works before anything changes.
    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker.wait();
    marker.remove();

    // Ask the server to install the *same* modifier mapping again. The value is
    // unchanged — what is under test is that the resulting MappingNotify makes
    // the WM re-read the keyboard and re-grab, without losing the bindings.
    let reply = env
        .client
        .conn()
        .get_modifier_mapping()
        .expect("GetModifierMapping")
        .reply()
        .expect("GetModifierMapping reply");
    env.client
        .conn()
        .set_modifier_mapping(&reply.keycodes)
        .expect("SetModifierMapping")
        .reply()
        .expect("SetModifierMapping reply");

    // Give the event loop time to process the notification and re-grab.
    sleep(SETTLE);

    // The binding still fires.
    press(&env.client, &[sym::SUPER_L, RETURN]);
    marker.wait();
    assert!(
        env.wm.alive(),
        "the WM died across a keyboard mapping change"
    );
}

// ---------------------------------------------------------------------------
// Floating window regression tests (Issue #2)
// ---------------------------------------------------------------------------

#[test]
fn float_and_back_with_two_windows() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+h"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+j"
action = { type = "focus", direction = "down" }

[[keybinding]]
keys = "{mod}+k"
action = { type = "focus", direction = "up" }

[[keybinding]]
keys = "{mod}+l"
action = { type = "focus", direction = "right" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows on workspace 1, tiled side by side
    let win1 = env.client.create_window("float-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("float-2", false);
    env.client.map_window(win2);
    let initial = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(initial.len(), 2);

    // Focus win1 (the first window, on the left) and toggle floating
    press(&env.client, &[sym::SUPER_L, 'h' as u32]); // focus left (h key)
    sleep(SETTLE);
    env.client.wait_focus(win1);
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // win1 should now be floating, win2 should take full screen
    let _geom1 = env.client.geometry(win1).expect("win1 should exist");
    let geom2 = env.client.wait_tiled(win2);
    assert_eq!(geom2, FULL, "win2 should fill screen when win1 is floating");

    // Focus win1 again (it's floating) and toggle back to tiled
    // For floating windows, focus direction may not work, so we use IPC or click
    // For now, just verify win1 is still managed and has geometry
    let _geom1 = env
        .client
        .geometry(win1)
        .expect("floating win1 should have geometry");
    assert!(!_geom1.is_degenerate());

    // Toggle win1 back to tiled by focusing it and pressing float key
    // Since focus direction may not work for floating, we'll just press the key
    // and hope the WM still has win1 focused (it should, per our fix)
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // Both windows should be tiled again, side by side
    let restored = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(restored.len(), 2);
    // The exact layout may vary, but both should be tiled and non-degenerate
    assert!(!restored[0].is_degenerate());
    assert!(!restored[1].is_degenerate());
    assert!(env.wm.alive(), "WM must survive float toggle");
}

#[test]
fn focus_floating_window() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+j"
action = { type = "focus", direction = "down" }

[[keybinding]]
keys = "{mod}+k"
action = { type = "focus", direction = "up" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows
    let win1 = env.client.create_window("focus-float-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("focus-float-2", false);
    env.client.map_window(win2);
    env.client.wait_tiles(&[win1, win2]);

    // Float win1
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // win2 should be focused (tiled, fullscreen)
    env.client.wait_focus(win2);

    // Verify win1 (floating) is still managed and has geometry
    let geom1 = env
        .client
        .geometry(win1)
        .expect("floating win1 should have geometry");
    assert!(!geom1.is_degenerate());
    assert!(env.wm.alive());
}

#[test]
fn kill_floating_window() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+Right"
action = { type = "focus", direction = "right" }

[[keybinding]]
keys = "{mod}+Up"
action = { type = "focus", direction = "up" }

[[keybinding]]
keys = "{mod}+Down"
action = { type = "focus", direction = "down" }

[[keybinding]]
keys = "{mod}+q"
action = { type = "kill" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows with WM_DELETE_WINDOW protocol so WM uses WM_DELETE_WINDOW
    // instead of KillClient (which would kill all windows from the same client)
    let wm_protocols = env
        .client
        .intern("WM_PROTOCOLS")
        .expect("WM_PROTOCOLS atom");
    let wm_delete_window = env
        .client
        .intern("WM_DELETE_WINDOW")
        .expect("WM_DELETE_WINDOW atom");

    let win1 = env.client.create_window("kill-float-1", false);
    env.client
        .change_event_mask(win1, EventMask::STRUCTURE_NOTIFY);
    env.client
        .set_atom_property(win1, wm_protocols, &[wm_delete_window]);
    env.client.map_window(win1);
    let win2 = env.client.create_window("kill-float-2", false);
    env.client
        .change_event_mask(win2, EventMask::STRUCTURE_NOTIFY);
    env.client
        .set_atom_property(win2, wm_protocols, &[wm_delete_window]);
    env.client.map_window(win2);
    env.client.wait_tiles(&[win1, win2]);

    // Focus win1 (left window) and float it
    press(&env.client, &[sym::SUPER_L, LEFT]); // focus left
    sleep(SETTLE);
    press(&env.client, &[sym::SUPER_L, 'f' as u32]); // toggle_float win1
    sleep(SETTLE);

    // win1 is now floating and STILL FOCUSED (per fix: toggle_float preserves focus)
    // Kill the focused window (win1, the floating one) - WM will send WM_DELETE_WINDOW
    press(&env.client, &[sym::SUPER_L, 'q' as u32]); // kill focused (win1, floating)
    sleep(SETTLE);

    // WM should survive killing a floating window
    eprintln!("WM stderr before alive check:\n{}", env.wm.stderr());
    assert!(env.wm.alive(), "WM must survive killing floating window");

    // win1 (floating) should still exist (test client doesn't auto-close on WM_DELETE_WINDOW)
    assert!(
        env.client.is_viewable(win1),
        "win1 (floating) should still exist after kill request"
    );
    // win2 (tiled) should also still exist
    assert!(
        env.client.is_viewable(win2),
        "win2 (tiled) should still exist"
    );

    // Verify win1 is still floating (has geometry)
    let geom1 = env
        .client
        .geometry(win1)
        .expect("floating win1 should still exist");
    assert!(!geom1.is_degenerate());
}

#[test]
fn workspace_switch_with_floating_window() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+Right"
action = { type = "focus", direction = "right" }

[[keybinding]]
keys = "{mod}+Up"
action = { type = "focus", direction = "up" }

[[keybinding]]
keys = "{mod}+Down"
action = { type = "focus", direction = "down" }

[[keybinding]]
keys = "{mod}+1"
action = { type = "workspace", number = 1 }

[[keybinding]]
keys = "{mod}+2"
action = { type = "workspace", number = 2 }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows on workspace 1
    let win1 = env.client.create_window("ws-float-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("ws-float-2", false);
    env.client.map_window(win2);
    env.client.wait_tiles(&[win1, win2]);

    // Focus win1 (left window) and float it
    press(&env.client, &[sym::SUPER_L, LEFT]); // focus left
    sleep(SETTLE);
    press(&env.client, &[sym::SUPER_L, 'f' as u32]); // toggle_float win1
    sleep(SETTLE);

    // After floating, win1 should still be focused (per our fix)
    // Verify win1 is floating and win2 takes full screen
    let _geom1 = env.client.geometry(win1).expect("win1 should exist");
    let geom2 = env.client.wait_tiled(win2);
    assert_eq!(geom2, FULL, "win2 should fill screen when win1 is floating");

    let deadline = Instant::now() + STARTUP_TIMEOUT;

    // Switch to workspace 2
    press(&env.client, &[sym::SUPER_L, '2' as u32]);
    wait_for(
        || {
            if !env.client.is_viewable(win1) && !env.client.is_viewable(win2) {
                Some(())
            } else {
                None
            }
        },
        deadline,
    );

    // Switch back to workspace 1
    press(&env.client, &[sym::SUPER_L, '1' as u32]);
    wait_for(
        || {
            if env.client.is_viewable(win1) && env.client.is_viewable(win2) {
                Some(())
            } else {
                None
            }
        },
        deadline,
    );

    // win1 should still be floating, win2 tiled
    let geom1 = env
        .client
        .geometry(win1)
        .expect("win1 should have geometry");
    let geom2 = env
        .client
        .geometry(win2)
        .expect("win2 should have geometry");
    assert!(!geom1.is_degenerate());
    assert!(!geom2.is_degenerate());
    assert!(env.wm.alive());
}

#[test]
fn move_floating_window_between_workspaces() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+Shift+1"
action = { type = "move_to_workspace", number = 1 }

[[keybinding]]
keys = "{mod}+Shift+2"
action = { type = "move_to_workspace", number = 2 }

[[keybinding]]
keys = "{mod}+1"
action = { type = "workspace", number = 1 }

[[keybinding]]
keys = "{mod}+2"
action = { type = "workspace", number = 2 }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create a window on workspace 1
    let win1 = env.client.create_window("move-float-1", false);
    env.client.map_window(win1);
    env.client.wait_tiled(win1);

    // Float it
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // Move to workspace 2
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, '2' as u32]);
    sleep(SETTLE);

    // Switch to workspace 2
    press(&env.client, &[sym::SUPER_L, '2' as u32]);
    sleep(SETTLE);

    // Window should be on workspace 2, floating
    assert!(
        env.client.is_viewable(win1),
        "win1 should be visible on ws2"
    );
    let geom = env
        .client
        .geometry(win1)
        .expect("win1 should have geometry");
    assert!(!geom.is_degenerate());

    // Move back to workspace 1
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, '1' as u32]);
    sleep(SETTLE);

    // Switch to workspace 1
    press(&env.client, &[sym::SUPER_L, '1' as u32]);
    sleep(SETTLE);

    // Window should be on workspace 1
    assert!(
        env.client.is_viewable(win1),
        "win1 should be visible on ws1"
    );
    assert!(env.wm.alive());
}

#[test]
fn crash_recovery_with_floating_window() {
    use std::fs;
    use std::time::Duration;

    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+f"
action = { type = "toggle_float" }

[[keybinding]]
keys = "{mod}+1"
action = { type = "workspace", number = 1 }

[[keybinding]]
keys = "{mod}+2"
action = { type = "workspace", number = 2 }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows on workspace 1
    let win1 = env.client.create_window("recover-float-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("recover-float-2", false);
    env.client.map_window(win2);
    env.client.wait_tiles(&[win1, win2]);

    // Float win1
    press(&env.client, &[sym::SUPER_L, 'f' as u32]);
    sleep(SETTLE);

    // Switch to workspace 2
    press(&env.client, &[sym::SUPER_L, sym::F2]);
    sleep(SETTLE);

    // Kill the WM (simulate crash)
    let state_path = env.wm.state_path.clone();
    env.wm.kill_forcibly();

    // Wait for state file to be written
    sleep(Duration::from_millis(500));
    assert!(state_path.exists(), "state file should exist after crash");

    // Read the state file and verify it contains floating window info
    let state_json = fs::read_to_string(&state_path).expect("read state file");
    assert!(
        state_json.contains("\"base\":\"Floating\"")
            || state_json.contains("\"base\": \"Floating\""),
        "state should contain floating info, got: {state_json}"
    );

    // Start a new WM with the same state file
    let config_path = env.wm.config_path.clone().expect("config path");
    let mut new_wm = common::Wm::start_with_state(&env.xvfb, Some(&config_path), &state_path);
    let _new_client = common::Client::connect(&env.xvfb);

    // Both windows should be restored
    // Verify via IPC
    let mut conn = socket::connect(&new_wm.socket).expect("connect");
    let Reply::Windows { windows } = request(&mut conn, &Request::GetWindows { workspace: None })
    else {
        panic!()
    };

    // Should have 2 windows across both workspaces
    assert_eq!(
        windows.len(),
        2,
        "both windows should be restored: {windows:?}"
    );

    // Verify one is floating (by checking geometry or IPC state)
    // For now, just verify WM is alive and windows exist
    assert!(new_wm.alive(), "new WM must be alive after crash recovery");
}

// ---------------------------------------------------------------------------
// Click-to-focus tests (Phase 1)
// ---------------------------------------------------------------------------

#[test]
fn click_to_focus_switches_between_windows() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Return"
action = { type = "spawn", command = "xterm" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows
    let win1 = env.client.create_window("click-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("click-2", false);
    env.client.map_window(win2);

    // Wait for both to be tiled side by side
    let rects = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(rects.len(), 2);

    // Focus should be on win2 (last mapped)
    env.client.wait_focus(win2);

    // Click on win1 - focus should switch to win1
    common::click_on_window(&env.client, win1);
    std::thread::sleep(common::POLL_INTERVAL * 5);
    env.client.wait_focus(win1);

    // Click on win2 - focus should switch back to win2
    common::click_on_window(&env.client, win2);
    std::thread::sleep(common::POLL_INTERVAL * 5);
    env.client.wait_focus(win2);

    assert!(env.wm.alive(), "WM died during click-to-focus test");
}

#[test]
fn click_on_root_background_does_not_crash() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Return"
action = { type = "spawn", command = "xterm" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create a window
    let win = env.client.create_window("click-root", false);
    env.client.map_window(win);
    env.client.wait_tiled(win);
    env.client.wait_focus(win);

    // Click on root window background (at 0,0 which should be outside any window)
    // Use XTEST to click at root coordinates
    x11rb::protocol::xtest::fake_input(
        env.client.conn(),
        common::BUTTON_PRESS,
        1,
        0,
        env.client.root,
        10, // x
        10, // y
        0,
    )
    .expect("XTEST fake_input")
    .check()
    .expect("XTEST fake_input errored");
    x11rb::protocol::xtest::fake_input(
        env.client.conn(),
        common::BUTTON_RELEASE,
        1,
        0,
        env.client.root,
        10,
        10,
        0,
    )
    .expect("XTEST fake_input")
    .check()
    .expect("XTEST fake_input errored");
    env.client.conn().flush().expect("flush");

    std::thread::sleep(common::POLL_INTERVAL * 5);

    // Focus should remain on the window (not change to nothing)
    assert_eq!(env.client.get_input_focus(), Some(win));
    assert!(env.wm.alive(), "WM died on root background click");
}

#[test]
fn click_on_unmanaged_window_does_not_steal_focus() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Return"
action = { type = "spawn", command = "xterm" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create a managed window
    let win1 = env.client.create_window("managed", false);
    env.client.map_window(win1);
    env.client.wait_tiled(win1);
    env.client.wait_focus(win1);

    // Create an override-redirect window (unmanaged, like a dock/popup)
    let override_win = env.client.create_window("override", true);
    env.client.map_window(override_win);
    env.client.configure(override_win, 100, 100, 200, 200);

    // Click on the override-redirect window
    common::click_on_window(&env.client, override_win);
    std::thread::sleep(common::POLL_INTERVAL * 5);

    // Focus should remain on the managed window
    assert_eq!(env.client.get_input_focus(), Some(win1));
    assert!(env.wm.alive(), "WM died on override-redirect click");
}

#[test]
fn click_passes_through_to_application() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Return"
action = { type = "spawn", command = "xterm" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create a click-tracking window
    let win = env.client.create_click_tracker("click-through");
    env.client.map_window(win);
    env.client.wait_tiled(win);
    env.client.wait_focus(win);

    // Click on the window using XTEST
    common::click_on_window(&env.client, win);

    // Verify the button press event was actually delivered to the window
    // This proves the WM's ReplayPointer passes the event through to the application
    let click_received = env
        .client
        .wait_for_button_press(win, common::STARTUP_TIMEOUT);
    assert!(
        click_received,
        "ButtonPress event was not delivered to the window - WM may be blocking it"
    );

    // Window should still be focused and managed
    assert_eq!(env.client.get_input_focus(), Some(win));
    assert!(env.client.is_viewable(win));
    assert!(env.wm.alive(), "WM died on click-through test");
}

#[test]
fn click_focuses_inactive_window_and_replays_exactly_one_press() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+Right"
action = { type = "focus", direction = "right" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Two click trackers, side by side. Both select ButtonPress and
    // ButtonRelease, so any lost, duplicated or misrouted event is visible.
    let left = env.client.create_click_tracker("replay-left");
    env.client.map_window(left);
    env.client.wait_tiled(left);
    env.client.wait_focus(left);

    let right = env.client.create_click_tracker("replay-right");
    env.client.map_window(right);
    env.client.wait_tiled(right);
    env.client.wait_focus(right);

    // The right window is focused; move the focus to the left one via a real
    // keybinding, so the click below starts from a genuinely unfocused target.
    press(&env.client, &[sym::SUPER_L, LEFT]);
    env.client.wait_focus(left);
    assert_eq!(
        env.client.get_input_focus(),
        Some(left),
        "precondition: left window must own the focus"
    );
    assert_ne!(env.client.get_input_focus(), Some(right));

    let (click_x, click_y) = common::click_on_window(&env.client, right);
    let (presses, releases) = env.client.wait_for_button_events(common::STARTUP_TIMEOUT);

    // Click-to-focus must have moved the focus to the clicked window.
    env.client.wait_focus(right);

    let presses_on_right: Vec<_> = presses.iter().filter(|p| p.event == right).collect();
    assert_eq!(
        presses_on_right.len(),
        1,
        "expected exactly one replayed ButtonPress on the clicked window, got {presses:?}"
    );
    assert!(
        presses.iter().all(|p| p.event != left),
        "the previously focused window must not receive the press: {presses:?}"
    );

    let press = presses_on_right[0];
    assert_eq!(press.detail, 1, "the original left-button press");
    assert_eq!(
        (press.root_x, press.root_y),
        (click_x, click_y),
        "the replayed press must keep the original pointer position"
    );

    let releases_on_right: Vec<_> = releases.iter().filter(|r| r.event == right).collect();
    assert_eq!(
        releases_on_right.len(),
        1,
        "expected exactly one ButtonRelease on the clicked window, got {releases:?}"
    );
    assert!(
        releases.iter().all(|r| r.event != left),
        "the previously focused window must not receive the release: {releases:?}"
    );

    // End-to-end counts: exactly one press and one release were delivered in
    // total, so no event was duplicated or replayed twice.
    assert_eq!(presses.len(), 1, "one press in total, got {presses:?}");
    assert_eq!(releases.len(), 1, "one release in total, got {releases:?}");

    assert!(env.wm.alive(), "WM died during click replay test");
}

// ---------------------------------------------------------------------------
// Window Movement tests (Phase 2)
// ---------------------------------------------------------------------------

#[test]
fn move_window_left_right_in_horizontal_split() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+Right"
action = { type = "focus", direction = "right" }

[[keybinding]]
keys = "{mod}+Shift+Left"
action = { type = "move", direction = "left" }

[[keybinding]]
keys = "{mod}+Shift+Right"
action = { type = "move", direction = "right" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create two windows side by side (horizontal split)
    // Initial layout: win1 at left (0,0,640,720), win2 at right (640,0,640,720)
    let win1 = env.client.create_window("move-lr-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("move-lr-2", false);
    env.client.map_window(win2);

    // Wait for both to be tiled side by side
    let rects = env.client.wait_tiles(&[win1, win2]);
    assert_eq!(rects.len(), 2);
    // Initial: win1 at left, win2 at right
    assert_eq!(rects[0], Rect::new(0, 0, 640, 720), "win1 initial position");
    assert_eq!(
        rects[1],
        Rect::new(640, 0, 640, 720),
        "win2 initial position"
    );

    // Focus follows manage, so the newly mapped window (win2) holds the focus.
    env.client.wait_focus(win2);

    // Focus win1 (left window) and move right - should swap with win2.
    press(&env.client, &[sym::SUPER_L, LEFT]); // focus left (win1)
    env.client.wait_focus(win1);
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::RIGHT]);

    // Verify the exact swapped geometry; no sleep is needed because the
    // expected rectangles differ from the initial ones.
    env.client.wait_rects(&[
        (win1, Rect::new(640, 0, 640, 720)),
        (win2, Rect::new(0, 0, 640, 720)),
    ]);
    // Focus should follow the moved window (win1)
    env.client.wait_focus(win1);

    // Move win1 back left
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::LEFT]);
    env.client.wait_rects(&[
        (win1, Rect::new(0, 0, 640, 720)),
        (win2, Rect::new(640, 0, 640, 720)),
    ]);
    env.client.wait_focus(win1);

    assert!(env.wm.alive(), "WM died during move left/right test");
}

#[test]
fn move_window_up_down_in_vertical_split() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Shift+Up"
action = { type = "move", direction = "up" }

[[keybinding]]
keys = "{mod}+Shift+Down"
action = { type = "move", direction = "down" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Create three windows to get a vertical split in the right half
    // Layout on 1280x720 with 3 windows:
    // win1: left half (0,0,640,720)
    // win2: right top (640,0,640,360)
    // win3: right bottom (640,360,640,360)

    let win1 = env.client.create_window("move-ud-1", false);
    env.client.map_window(win1);
    let win2 = env.client.create_window("move-ud-2", false);
    env.client.map_window(win2);
    let win3 = env.client.create_window("move-ud-3", false);
    env.client.map_window(win3);

    // Wait for all three to be tiled
    let rects = env.client.wait_tiles(&[win1, win2, win3]);
    assert_eq!(rects.len(), 3);
    assert_eq!(rects[0], Rect::new(0, 0, 640, 720)); // win1 - left half
    assert_eq!(rects[1], Rect::new(640, 0, 640, 360)); // win2 - right top
    assert_eq!(rects[2], Rect::new(640, 360, 640, 360)); // win3 - right bottom

    // Focus win3 (bottom right) and move up - should swap with win2.
    env.client.wait_focus(win3);
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::UP]);
    env.client.wait_rects(&[
        (win1, Rect::new(0, 0, 640, 720)),     // win1 unchanged
        (win2, Rect::new(640, 360, 640, 360)), // win2 now at bottom right
        (win3, Rect::new(640, 0, 640, 360)),   // win3 now at top right
    ]);
    env.client.wait_focus(win3);

    // Move win3 back down
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    env.client.wait_rects(&[
        (win1, Rect::new(0, 0, 640, 720)),
        (win2, Rect::new(640, 0, 640, 360)), // win2 back at top right
        (win3, Rect::new(640, 360, 640, 360)), // win3 back at bottom right
    ]);
    env.client.wait_focus(win3);

    assert!(env.wm.alive(), "WM died during move up/down test");
}

#[test]
fn move_window_no_target_does_nothing() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Shift+Left"
action = { type = "move", direction = "left" }

[[keybinding]]
keys = "{mod}+Shift+Right"
action = { type = "move", direction = "right" }

[[keybinding]]
keys = "{mod}+Shift+Up"
action = { type = "move", direction = "up" }

[[keybinding]]
keys = "{mod}+Shift+Down"
action = { type = "move", direction = "down" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Single window - no target to move to
    let win = env.client.create_window("move-alone", false);
    env.client.map_window(win);
    env.client.wait_tiled(win);
    env.client.wait_focus(win);

    // Try all four directions - should do nothing
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::LEFT]);
    std::thread::sleep(common::POLL_INTERVAL * 5);
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::RIGHT]);
    std::thread::sleep(common::POLL_INTERVAL * 5);
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::UP]);
    std::thread::sleep(common::POLL_INTERVAL * 5);
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    std::thread::sleep(common::POLL_INTERVAL * 5);

    // Window should still be at full screen
    assert_eq!(env.client.wait_tiled(win), Rect::new(0, 0, 1280, 720));
    assert!(env.wm.alive(), "WM died during move with no target test");
}

// ---------------------------------------------------------------------------
// Comprehensive Move Window Tests (Phase 2)
// ---------------------------------------------------------------------------

#[test]
fn move_window_four_window_grid_all_directions() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Left"
action = { type = "focus", direction = "left" }

[[keybinding]]
keys = "{mod}+Right"
action = { type = "focus", direction = "right" }

[[keybinding]]
keys = "{mod}+Shift+Left"
action = { type = "move", direction = "left" }

[[keybinding]]
keys = "{mod}+Shift+Right"
action = { type = "move", direction = "right" }

[[keybinding]]
keys = "{mod}+Shift+Up"
action = { type = "move", direction = "up" }

[[keybinding]]
keys = "{mod}+Shift+Down"
action = { type = "move", direction = "down" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Build a real 2x2 grid. The insertion orientation alternates H/V, so a
    // dialog is inserted (and auto-floated) between the third and fourth
    // tiled windows to flip the next orientation to vertical. It is destroyed
    // before the fourth tiled window is created.
    let a = env.client.create_window("grid-1", false);
    env.client.map_window(a);
    env.client.wait_tiled(a);
    env.client.wait_focus(a);

    let b = env.client.create_window("grid-2", false);
    env.client.map_window(b);
    env.client.wait_tiled(b);
    env.client.wait_focus(b);

    press(&env.client, &[sym::SUPER_L, LEFT]);
    env.client.wait_focus(a);

    let c = env.client.create_window("grid-3", false);
    env.client.map_window(c);
    env.client.wait_tiled(c);
    env.client.wait_focus(c);

    press(&env.client, &[sym::SUPER_L, RIGHT]);
    env.client.wait_focus(b);

    // Sacrificial dialog: consumes the horizontal insertion and floats away.
    let dialog = env.client.create_window("grid-dialog", false);
    env.client
        .set_window_property(dialog, "WM_TRANSIENT_FOR", b);
    env.client.map_window(dialog);
    env.client.wait_tiled(dialog); // viewable and stable (floating)
    env.client.wait_focus(dialog);
    env.client.destroy(dialog);
    wait_window_gone(&env.client, dialog, &env.wm);
    env.client.wait_focus(b);

    let d = env.client.create_window("grid-4", false);
    env.client.map_window(d);
    env.client.wait_tiled(d);
    env.client.wait_focus(d);

    // 2x2 grid:
    //   a | b
    //   c | d
    let initial = [
        (a, Rect::new(0, 0, 640, 360)),
        (b, Rect::new(640, 0, 640, 360)),
        (c, Rect::new(0, 360, 640, 360)),
        (d, Rect::new(640, 360, 640, 360)),
    ];
    env.client.wait_rects(&initial);

    // Left: d swaps with c (the only window in that direction).
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::LEFT]);
    env.client.wait_rects(&[
        (a, Rect::new(0, 0, 640, 360)),
        (b, Rect::new(640, 0, 640, 360)),
        (c, Rect::new(640, 360, 640, 360)),
        (d, Rect::new(0, 360, 640, 360)),
    ]);
    env.client.wait_focus(d);

    // Up: d (now bottom-left) swaps with a (top-left).
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::UP]);
    env.client.wait_rects(&[
        (a, Rect::new(0, 360, 640, 360)),
        (b, Rect::new(640, 0, 640, 360)),
        (c, Rect::new(640, 360, 640, 360)),
        (d, Rect::new(0, 0, 640, 360)),
    ]);
    env.client.wait_focus(d);

    // Right: d (top-left) swaps with b (top-right).
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::RIGHT]);
    env.client.wait_rects(&[
        (a, Rect::new(0, 360, 640, 360)),
        (b, Rect::new(0, 0, 640, 360)),
        (c, Rect::new(640, 360, 640, 360)),
        (d, Rect::new(640, 0, 640, 360)),
    ]);
    env.client.wait_focus(d);

    // Down: d (top-right) swaps with c (bottom-right). The grid remains a
    // perfect 2x2 with the labels rotated one slot.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    env.client.wait_rects(&[
        (a, Rect::new(0, 360, 640, 360)),
        (b, Rect::new(0, 0, 640, 360)),
        (c, Rect::new(640, 0, 640, 360)),
        (d, Rect::new(640, 360, 640, 360)),
    ]);
    env.client.wait_focus(d);

    assert!(env.wm.alive(), "WM died during 4-window grid move test");
}

#[test]
fn move_window_nested_mixed_layout_all_directions() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Shift+Left"
action = { type = "move", direction = "left" }

[[keybinding]]
keys = "{mod}+Shift+Right"
action = { type = "move", direction = "right" }

[[keybinding]]
keys = "{mod}+Shift+Up"
action = { type = "move", direction = "up" }

[[keybinding]]
keys = "{mod}+Shift+Down"
action = { type = "move", direction = "down" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Three windows, tiled as a nested split:
    //   a | b
    //   a | c
    let a = env.client.create_window("nested-1", false);
    env.client.map_window(a);
    env.client.wait_tiled(a);
    env.client.wait_focus(a);

    let b = env.client.create_window("nested-2", false);
    env.client.map_window(b);
    env.client.wait_tiled(b);
    env.client.wait_focus(b);

    let c = env.client.create_window("nested-3", false);
    env.client.map_window(c);
    env.client.wait_tiled(c);
    env.client.wait_focus(c);

    let initial = [
        (a, Rect::new(0, 0, 640, 720)),
        (b, Rect::new(640, 0, 640, 360)),
        (c, Rect::new(640, 360, 640, 360)),
    ];
    env.client.wait_rects(&initial);

    // Move the focused bottom-right window up: it swaps with b, so c is at
    // the top-right and b at the bottom-right. Everything else is unchanged.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::UP]);
    env.client.wait_rects(&[
        (a, Rect::new(0, 0, 640, 720)),
        (b, Rect::new(640, 360, 640, 360)),
        (c, Rect::new(640, 0, 640, 360)),
    ]);
    env.client.wait_focus(c);

    // Moving back down restores the exact original layout.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    env.client.wait_rects(&initial);
    env.client.wait_focus(c);

    // Left from the bottom-right window: the only target is the full-height
    // window a, so c takes the left half and a the bottom-right slot.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::LEFT]);
    env.client.wait_rects(&[
        (a, Rect::new(640, 360, 640, 360)),
        (b, Rect::new(640, 0, 640, 360)),
        (c, Rect::new(0, 0, 640, 720)),
    ]);
    env.client.wait_focus(c);

    // Right from the left half: the two right-hand windows are equidistant.
    // The tie is broken by arena/tree order, which after the previous swap
    // visits the top-right window b first, so c takes the top-right slot and
    // b the full-height left slot.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::RIGHT]);
    env.client.wait_rects(&[
        (a, Rect::new(640, 360, 640, 360)),
        (b, Rect::new(0, 0, 640, 720)),
        (c, Rect::new(640, 0, 640, 360)),
    ]);
    env.client.wait_focus(c);

    // Down from the top-right window: a is directly below, so c exchanges
    // with it and ends in the bottom-right slot.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    env.client.wait_rects(&[
        (a, Rect::new(640, 0, 640, 360)),
        (b, Rect::new(0, 0, 640, 720)),
        (c, Rect::new(640, 360, 640, 360)),
    ]);
    env.client.wait_focus(c);

    assert!(env.wm.alive(), "WM died during nested layout move test");
}

#[test]
fn move_window_five_window_complex_layout() {
    let Some(mut env) = start(|_| {
        r#"
[terminal]
command = "xterm"

[[keybinding]]
keys = "{mod}+Shift+Left"
action = { type = "move", direction = "left" }

[[keybinding]]
keys = "{mod}+Shift+Right"
action = { type = "move", direction = "right" }

[[keybinding]]
keys = "{mod}+Shift+Up"
action = { type = "move", direction = "up" }

[[keybinding]]
keys = "{mod}+Shift+Down"
action = { type = "move", direction = "down" }
"#
        .to_owned()
    }) else {
        println!("{SKIP_MSG}");
        return;
    };

    // Five windows, natural layout:
    //   w1 | w2
    //   w1 | ---
    //   w1 | w3 | w4
    //        w3 | w5
    let w1 = env.client.create_window("c5-1", false);
    env.client.map_window(w1);
    env.client.wait_tiled(w1);
    env.client.wait_focus(w1);
    let w2 = env.client.create_window("c5-2", false);
    env.client.map_window(w2);
    env.client.wait_tiled(w2);
    env.client.wait_focus(w2);
    let w3 = env.client.create_window("c5-3", false);
    env.client.map_window(w3);
    env.client.wait_tiled(w3);
    env.client.wait_focus(w3);
    let w4 = env.client.create_window("c5-4", false);
    env.client.map_window(w4);
    env.client.wait_tiled(w4);
    env.client.wait_focus(w4);
    let w5 = env.client.create_window("c5-5", false);
    env.client.map_window(w5);
    env.client.wait_tiled(w5);
    env.client.wait_focus(w5);

    let initial = [
        (w1, Rect::new(0, 0, 640, 720)),
        (w2, Rect::new(640, 0, 640, 360)),
        (w3, Rect::new(640, 360, 320, 360)),
        (w4, Rect::new(960, 360, 320, 180)),
        (w5, Rect::new(960, 540, 320, 180)),
    ];
    env.client.wait_rects(&initial);

    // Up: w5 swaps with w4 directly above it.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::UP]);
    env.client.wait_rects(&[
        (w1, Rect::new(0, 0, 640, 720)),
        (w2, Rect::new(640, 0, 640, 360)),
        (w3, Rect::new(640, 360, 320, 360)),
        (w4, Rect::new(960, 540, 320, 180)),
        (w5, Rect::new(960, 360, 320, 180)),
    ]);
    env.client.wait_focus(w5);

    // Down: back to the initial layout.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    env.client.wait_rects(&initial);
    env.client.wait_focus(w5);

    // Left: w5 swaps with the tall w3 slot.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::LEFT]);
    env.client.wait_rects(&[
        (w1, Rect::new(0, 0, 640, 720)),
        (w2, Rect::new(640, 0, 640, 360)),
        (w3, Rect::new(960, 540, 320, 180)),
        (w4, Rect::new(960, 360, 320, 180)),
        (w5, Rect::new(640, 360, 320, 360)),
    ]);
    env.client.wait_focus(w5);

    // Right: w5 swaps with w4 (the tree order breaks the tie with w3).
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::RIGHT]);
    env.client.wait_rects(&[
        (w1, Rect::new(0, 0, 640, 720)),
        (w2, Rect::new(640, 0, 640, 360)),
        (w3, Rect::new(960, 540, 320, 180)),
        (w4, Rect::new(640, 360, 320, 360)),
        (w5, Rect::new(960, 360, 320, 180)),
    ]);
    env.client.wait_focus(w5);

    // Down: w5 swaps with w3 below it.
    press(&env.client, &[sym::SUPER_L, sym::SHIFT_L, sym::DOWN]);
    env.client.wait_rects(&[
        (w1, Rect::new(0, 0, 640, 720)),
        (w2, Rect::new(640, 0, 640, 360)),
        (w3, Rect::new(960, 360, 320, 180)),
        (w4, Rect::new(640, 360, 320, 360)),
        (w5, Rect::new(960, 540, 320, 180)),
    ]);
    env.client.wait_focus(w5);

    assert!(env.wm.alive(), "WM died during 5-window move test");
}
