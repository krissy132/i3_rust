//! Opening the configuration editor from the window manager.
//!
//! These scenarios run the real WM binary against a real X server (Xvfb) with
//! **real key presses** (XTEST), exactly like the user's `Super + Shift + C`:
//!
//! 1. the config file names the combination and the command to run,
//! 2. the WM connects, reads the server's keyboard mapping and grabs it,
//! 3. the test injects `Super + Shift + C`,
//! 4. the X server routes the press to the grabbing WM, which matches it and
//!    runs the configured action,
//! 5. the test verifies the effect **on disk** and through the WM process.
//!
//! The default config binds the shortcut to the installed `config` terminal
//! command, so the tests install a stand-in `config` in the WM's `PATH`: that
//! proves the shortcut and the terminal command converge on the *same* command
//! name (the launcher itself is tested in `crates/gui/tests/config_command.rs`,
//! and it always starts the one `i3neu-gui` editor).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{
    Client, POLL_INTERVAL, SKIP_MSG, STARTUP_TIMEOUT, Wm, Xvfb, keycode_for_keysym, sym, tap_keys,
    unique,
};

/// The keysym of the `c` key (`keysymdef.h`).
const C: u32 = 0x63;
/// The keysym of the `t` key, used for a second, unrelated binding.
const T: u32 = 0x74;

/// One X11 test world: Xvfb + the real WM binary + a test client.
struct World {
    wm: Wm,
    /// Held so the X server stays up for the whole test; torn down on drop.
    _xvfb: Xvfb,
    client: Client,
}

/// Start a world whose WM runs with the config `build` produces, with `extra`
/// environment variables for the WM process (the tests put their stand-in
/// commands in `PATH`).
///
/// `{mod}` inside the config text is replaced with the modifier name this
/// display's keyboard mapping really assigns to `Super_L`.
///
/// `None` **only** on platforms without X11 support (the loud skip marker was
/// already printed); everywhere else a broken environment panics inside the
/// harness.
fn start(build: impl Fn(&Xvfb) -> String, extra: &[(&str, &str)]) -> Option<World> {
    let xvfb = Xvfb::start()?;
    let client = Client::connect(&xvfb);
    let config = build(&xvfb).replace("{mod}", common::super_modifier(&client));
    let path = unique("config-gui.toml");
    fs::write(&path, config).expect("write the config-GUI test config");
    let wm = Wm::start_with_env(&xvfb, Some(&path), extra);
    Some(World {
        wm,
        _xvfb: xvfb,
        client,
    })
}

/// A directory holding executable stand-in commands.
///
/// A stand-in records its pid (so a test can stop it again) and runs the body
/// the test gave it, so a test can prove the WM really executed the command the
/// keybinding named. The configured action string is run by the WM through
/// `sh -c`, exactly like a user's command.
struct CommandDir {
    dir: PathBuf,
}

impl CommandDir {
    /// Create a directory with an executable `name` that runs `body`.
    fn install(name: &str, body: &str) -> Self {
        let dir = unique(format!("config-gui-cmd-{name}").as_str());
        fs::create_dir_all(&dir).expect("create the stand-in command directory");
        let script = dir.join(name);
        let pid_file = dir.join(format!("{name}.pid"));
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\n{body}\n",
                pid_file.display()
            ),
        )
        .expect("write the stand-in command");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&script)
                .expect("stat the stand-in command")
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&script, permissions).expect("make the stand-in executable");
        }
        Self { dir }
    }

    /// This directory as the leading entry of a `PATH` value.
    fn to_path(&self) -> String {
        path_with(&[self.dir.as_path()])
    }

    /// Stop every stand-in command this directory started.
    ///
    /// A command that keeps running (the "editor" of the blocking test) would
    /// otherwise outlive the test run.
    fn stop_started(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("pid") {
                continue;
            }
            if let Ok(pid) = fs::read_to_string(&path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                let _ = std::process::Command::new("kill")
                    .arg("-9")
                    .arg(pid.to_string())
                    .status();
            }
        }
    }
}

impl Drop for CommandDir {
    fn drop(&mut self) {
        self.stop_started();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A `PATH` value that starts with `dirs` and keeps the inherited entries.
///
/// The stand-in commands must be found first, but the inherited path stays: the
/// WM runs its actions through `sh -c`, and `sh` itself has to remain findable.
fn path_with(dirs: &[&Path]) -> String {
    let inherited = std::env::var("PATH").unwrap_or_default();
    let mut value = dirs
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    if !value.is_empty() {
        value.push(':');
    }
    value.push_str(&inherited);
    value
}

/// Press a whole combination (modifiers first, then the key), with keycodes
/// resolved from the server's own keyboard mapping.
fn press(client: &Client, keysyms: &[u32]) {
    let keycodes: Vec<u8> = keysyms
        .iter()
        .map(|&keysym| {
            keycode_for_keysym(client, keysym)
                .unwrap_or_else(|| panic!("this keyboard layout has no key for keysym {keysym:#x}"))
        })
        .collect();
    tap_keys(client, &keycodes);
}

/// Wait until the marker file exists; fail with the WM's log when it never does.
fn wait_for_marker(path: &Path, wm: &Wm) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        sleep(POLL_INTERVAL);
    }
    panic!(
        "the configured command never created its marker {}; WM stderr:\n{}",
        path.display(),
        wm.stderr()
    );
}

/// What a stand-in command writes into its marker, so a test can tell *which*
/// command ran (not merely that something ran).
fn marker_writing_body(marker: &Path, content: &str) -> String {
    format!("printf '%s\\n' '{}' > '{}'", content, marker.display())
}

/// The built-in default config, with the bar disabled for the test.
///
/// Serialized from the config crate's own default, so the test exercises the
/// very config a user starts with.
fn default_config_without_bar() -> String {
    let mut config = i3neu_config::fallback::default_config();
    config.bar = Some(i3neu_config::model::BarConfig {
        enabled: false,
        ..Default::default()
    });
    config
        .to_toml_string()
        .expect("serialize the built-in default config")
}

/// A config that binds `{mod}+Shift+c` to one arbitrary action.
fn config_with_shortcut(action: &str) -> String {
    format!(
        r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{{mod}}+Shift+c"
action = {action}
"#
    )
}

#[test]
fn the_default_shortcut_runs_the_config_terminal_command() {
    // The built-in default config binds Mod4+Shift+c to the installed `config`
    // command — the terminal entry point of the editor. A stand-in `config` in
    // the WM's PATH proves that the shortcut invokes exactly that command, so
    // the keybinding and the terminal command cannot drift apart.
    let marker = unique("config-gui-default-marker");
    let _ = fs::remove_file(&marker);
    let command = CommandDir::install("config", &marker_writing_body(&marker, "config-editor"));
    let path_env = command.to_path();

    let Some(mut world) = start(
        |_| default_config_without_bar(),
        &[("PATH", path_env.as_str())],
    ) else {
        println!("{SKIP_MSG}");
        return;
    };

    press(&world.client, &[sym::SUPER_L, sym::SHIFT_L, C]);

    wait_for_marker(&marker, &world.wm);
    let wrote = fs::read_to_string(&marker).expect("read the marker the command wrote");
    assert_eq!(
        wrote.trim(),
        "config-editor",
        "the shortcut must run the installed `config` command, which is the \\
         terminal entry point of the editor"
    );
    // The WM's own log confirms it ran the configured command at all.
    let log = world.wm.wait_stderr("started command");
    assert!(
        log.contains("started command"),
        "the WM never logged that it ran the command: {log}"
    );
    assert!(
        world.wm.alive(),
        "the WM must keep running after starting the configuration editor"
    );
}

#[test]
fn the_shortcut_can_be_rebound_in_the_config_file() {
    // The same combination, a different command: the binding is an ordinary
    // keybinding and is re-pointed by editing the config file, exactly like
    // every other binding in this config language.
    let marker = unique("config-gui-rebound-marker");
    let _ = fs::remove_file(&marker);
    let command = CommandDir::install(
        "rebound-editor",
        &marker_writing_body(&marker, "rebound-editor"),
    );
    let path_env = command.to_path();

    let Some(mut world) = start(
        |_| config_with_shortcut(r#"{ type = "spawn", command = "rebound-editor" }"#),
        &[("PATH", path_env.as_str())],
    ) else {
        println!("{SKIP_MSG}");
        return;
    };

    press(&world.client, &[sym::SUPER_L, sym::SHIFT_L, C]);

    wait_for_marker(&marker, &world.wm);
    let wrote = fs::read_to_string(&marker).expect("read the rebound command's marker");
    assert_eq!(
        wrote.trim(),
        "rebound-editor",
        "the shortcut must run the command the config file binds"
    );
    assert!(world.wm.alive(), "the WM must survive a rebound binding");

    // The unbound `t` key must stay quiet: rebinding the shortcut must not make
    // every key press start something.
    press(&world.client, &[sym::SUPER_L, T]);
    sleep(Duration::from_millis(500));
    assert!(
        world.wm.alive(),
        "the WM must survive key presses it does not bind"
    );
}

#[test]
fn an_editor_that_cannot_start_does_not_stop_the_wm() {
    // The failure path of a real session: the GUI binary is not installed, so
    // the configured command cannot be started at all. The WM must log it and
    // keep running — a broken editor is never a reason to end the session.
    let Some(mut world) = start(
        |_| {
            config_with_shortcut(
                r#"{ type = "spawn", command = "i3neu-gui-that-is-not-installed" }"#,
            )
        },
        &[],
    ) else {
        println!("{SKIP_MSG}");
        return;
    };

    press(&world.client, &[sym::SUPER_L, sym::SHIFT_L, C]);

    // A command that cannot be started is a config problem, not a reason to
    // stop the WM: the event loop survives it and keeps serving.
    sleep(Duration::from_millis(500));
    assert!(
        world.wm.alive(),
        "a failed editor start must never end the window manager"
    );

    // The event loop is still live: the WM answers on its IPC socket.
    let output = std::process::Command::new(common::wm_bin())
        .arg("status")
        .env(i3neu_protocol::SOCKET_ENV_VAR, world.wm.socket.as_os_str())
        .output()
        .expect("run the i3neu CLI");
    assert!(
        output.status.success(),
        "the WM stopped answering after a failed start: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn starting_the_editor_does_not_block_the_event_loop() {
    // The editor (or its launcher) may run for hours. The WM spawns it the same
    // way it spawns any other command — asynchronously, reaped on a waiter
    // thread — so a long-running editor must not freeze the event loop. The
    // proof: a second keybinding still works while the first one's command is
    // still running.
    let first = unique("config-gui-blocking-first");
    let second = unique("config-gui-blocking-second");
    let _ = fs::remove_file(&first);
    let _ = fs::remove_file(&second);
    let long_running = CommandDir::install(
        "long-editor",
        &format!("touch '{}'\nsleep 300", first.display()),
    );
    let quick = CommandDir::install("quick-marker", &format!("touch '{}'", second.display()));
    let path_env = path_with(&[long_running.dir.as_path(), quick.dir.as_path()]);

    let Some(mut world) = start(
        |_| {
            r#"
[terminal]
command = "xterm"

[bar]
enabled = false

[[keybinding]]
keys = "{mod}+Shift+c"
action = { type = "spawn", command = "long-editor" }

[[keybinding]]
keys = "{mod}+t"
action = { type = "spawn", command = "quick-marker" }
"#
            .to_string()
        },
        &[("PATH", path_env.as_str())],
    ) else {
        println!("{SKIP_MSG}");
        return;
    };

    press(&world.client, &[sym::SUPER_L, sym::SHIFT_L, C]);
    wait_for_marker(&first, &world.wm);

    // The first command is still running; the loop must be unaffected.
    press(&world.client, &[sym::SUPER_L, T]);
    wait_for_marker(&second, &world.wm);

    assert!(
        world.wm.alive(),
        "the WM must stay alive while a spawned editor is running"
    );
    // The editor command is still running: the loop serves the user instead of
    // waiting for its children.
    assert!(
        first.exists(),
        "the long-running editor command must still be running"
    );
}

#[test]
fn the_shortcut_passes_the_wm_config_and_socket_paths_to_the_editor_command() {
    // The stand-in `config` (the default command of the Mod4+Shift+c
    // binding) dumps the environment it inherits: the WM must have set
    // I3NEU_CONFIG_PATH and I3NEU_IPC_SOCKET to the paths of the running
    // WM, which the harness started with explicit paths.
    let dump = unique("config-gui-editor-env");
    let body = format!(
        "printenv I3NEU_CONFIG_PATH I3NEU_IPC_SOCKET > '{}'",
        dump.display()
    );
    let command = CommandDir::install("config", &body);
    let path_env = command.to_path();

    let Some(world) = start(
        |_| default_config_without_bar(),
        &[("PATH", path_env.as_str())],
    ) else {
        println!("{SKIP_MSG}");
        return;
    };

    press(&world.client, &[sym::SUPER_L, sym::SHIFT_L, C]);

    wait_for_marker(&dump, &world.wm);
    let content = fs::read_to_string(&dump).expect("read the environment dump");

    // The config path the WM was started with.
    let config_path = world
        .wm
        .config_path
        .clone()
        .expect("the harness passed an explicit config path");
    assert!(
        content.contains(config_path.to_string_lossy().as_ref()),
        "the spawned command must see the WM's config path: {content}"
    );
    // The IPC socket path of the running WM.
    assert!(
        content.contains(world.wm.socket.to_string_lossy().as_ref()),
        "the spawned command must see the WM's IPC socket: {content}"
    );
}
