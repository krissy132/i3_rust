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
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{
    Client, POLL_INTERVAL, SCREEN_H, SCREEN_W, SKIP_MSG, STARTUP_TIMEOUT, Wm, Xterm, Xvfb,
    keycode_for_keysym, sym, tap_keys, unique,
};
use i3neu_wm_core::Rect;
use x11rb::protocol::xproto::Window;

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
    let config = build(&xvfb).replace("{mod}", common::super_modifier(&client));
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
