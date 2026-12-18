//! Integration tests for the `config` terminal command.
//!
//! These run the **real built binary** (`CARGO_BIN_EXE_config`) against a
//! stand-in editor (`I3NEU_GUI_BINARY`), so the command line, the process
//! handling and the error paths are exactly what a user gets. The editor itself
//! is an egui window and is deliberately *not* started here: with a fake editor
//! the tests can prove the launcher's contract (starts the editor, does not wait
//! for it, inherits the session) without needing a display or a GUI.
//!
//! What the real GUI side covers lives in the unit tests of the same crate
//! (`src/bin/config.rs`, `src/single_instance.rs`) and in the WM's X11 keybinding
//! tests (`crates/wm/tests/config_gui.rs`), which press the real
//! `Super + Shift + C` combination.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// The terminal command under test, as cargo built it.
const CONFIG_BIN: &str = env!("CARGO_BIN_EXE_config");

/// A directory the test owns, with a fake editor that proves it was started.
struct FakeEditor {
    dir: PathBuf,
    child: Option<u32>,
    stopped: bool,
}

impl FakeEditor {
    /// Create a fake editor in `dir`: it records its pid, its display and that
    /// it started, then stays open long after the launcher returned.
    fn install(dir: &Path) -> Self {
        let script = dir.join("fake-i3neu-gui");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$$\" > '{dir}/pid'\n\
                 printf '%s\\n' \"${{DISPLAY-UNSET}}\" > '{dir}/display'\n\
                 touch '{dir}/started'\n\
                 sleep 30\n",
                dir = dir.display()
            ),
        )
        .expect("write the fake editor script");
        let mut permissions = fs::metadata(&script)
            .expect("stat the fake editor script")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        fs::set_permissions(&script, permissions).expect("make the fake editor executable");
        Self {
            dir: dir.to_path_buf(),
            child: None,
            stopped: false,
        }
    }

    /// The path of the fake editor binary, for `I3NEU_GUI_BINARY`.
    fn binary(&self) -> PathBuf {
        self.dir.join("fake-i3neu-gui")
    }

    fn started_marker(&self) -> PathBuf {
        self.dir.join("started")
    }

    fn display_marker(&self) -> PathBuf {
        self.dir.join("display")
    }

    /// The pid the fake editor wrote about itself.
    fn pid(&self) -> Option<u32> {
        fs::read_to_string(self.dir.join("pid"))
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    }

    /// Keep the fake editor's pid for cleanup (it outlives the launcher).
    fn remember_pid(&mut self) -> Option<u32> {
        self.child = self.pid();
        self.child
    }

    /// Stop the fake editor started by a test.
    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        if let Some(pid) = self.child.take().or_else(|| self.pid()) {
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        }
        self.stopped = true;
    }
}

impl Drop for FakeEditor {
    fn drop(&mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A unique temporary directory for one test.
fn temp_dir(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "i3neu-config-itest-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos()
    ));
    fs::create_dir_all(&path).expect("create temporary directory");
    path
}

/// Wait until `path` exists, or run out of patience.
fn wait_for(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    path.exists()
}

/// Run the real `config` binary with `envs` set, from `cwd`.
fn config_command(cwd: &Path, envs: &[(&str, &Path)]) -> Output {
    Command::new(CONFIG_BIN)
        .current_dir(cwd)
        .envs(
            envs.iter()
                .map(|(key, value)| (*key, value.as_os_str().to_os_string())),
        )
        .output()
        .expect("run the config binary")
}

#[test]
fn config_starts_the_editor_and_does_not_wait_for_it() {
    let dir = temp_dir("starts-editor");
    let mut editor = FakeEditor::install(&dir);
    let workdir = temp_dir("starts-editor-cwd");

    let output = config_command(
        &workdir,
        &[
            ("I3NEU_GUI_BINARY", &editor.binary()),
            ("DISPLAY", Path::new(":99")),
        ],
    );

    assert!(
        output.status.success(),
        "config must exit 0 after starting the editor: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The editor is running, from whatever directory the command was run in.
    assert!(
        wait_for(&editor.started_marker(), Duration::from_secs(10)),
        "the configured editor was never started (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
    // The launcher returned while the editor is still open: it never waits for
    // the editor's window to close.
    let pid = editor
        .remember_pid()
        .expect("the fake editor reports its pid");
    assert!(
        Path::new(&format!("/proc/{pid}")).exists(),
        "the editor did not outlive the launcher"
    );
    // The editor inherited this command's X11 session.
    let display = fs::read_to_string(editor.display_marker()).expect("read the display marker");
    assert_eq!(display.trim(), ":99");
}

#[test]
fn config_starts_the_editor_without_a_running_window_manager() {
    // A missing or unreachable WM socket must never prevent the editor from
    // starting: the editor is what the user needs in order to *create* a config.
    let dir = temp_dir("no-wm");
    let mut editor = FakeEditor::install(&dir);
    let workdir = temp_dir("no-wm-cwd");
    let bogus_socket = dir.join("there-is-no-wm.sock");

    let output = config_command(
        &workdir,
        &[
            ("I3NEU_GUI_BINARY", &editor.binary()),
            ("I3NEU_IPC_SOCKET", &bogus_socket),
            ("DISPLAY", Path::new(":99")),
        ],
    );

    assert!(
        output.status.success(),
        "config must start the editor even without a reachable WM: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wait_for(&editor.started_marker(), Duration::from_secs(10)));
    editor.remember_pid();
}

#[test]
fn config_reports_an_editor_that_cannot_be_started() {
    let dir = temp_dir("broken-editor");
    let missing = dir.join("not-installed-gui");
    let workdir = temp_dir("broken-editor-cwd");

    let output = config_command(
        &workdir,
        &[
            ("I3NEU_GUI_BINARY", &missing),
            ("DISPLAY", Path::new(":99")),
        ],
    );

    assert!(
        !output.status.success(),
        "a missing editor binary must be a failure"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not start the i3neu configuration editor"),
        "the error must name what failed: {stderr}"
    );
    assert!(
        stderr.contains("not-installed-gui"),
        "the error must name the path that failed: {stderr}"
    );
}

#[test]
fn config_refuses_to_start_without_a_graphical_session() {
    let dir = temp_dir("no-display");
    let editor = FakeEditor::install(&dir);
    let workdir = temp_dir("no-display-cwd");

    // A terminal outside a graphical session: DISPLAY unset entirely.
    let output = Command::new(CONFIG_BIN)
        .current_dir(&workdir)
        .env("I3NEU_GUI_BINARY", editor.binary())
        .env_remove("DISPLAY")
        .output()
        .expect("run the config binary");

    assert!(
        !output.status.success(),
        "starting the editor without a display must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("DISPLAY") && stderr.contains("graphical session"),
        "the error must tell the user what is missing: {stderr}"
    );
    assert!(
        !editor.started_marker().exists(),
        "the editor must not be started without a display"
    );
}

#[test]
fn config_is_available_as_a_command_from_any_directory() {
    // The command must not depend on the working directory: the same editor is
    // started from the project directory's parent, from a deeply nested
    // directory and from / itself.
    let outer = temp_dir("any-cwd-outer");
    let nested = outer.join("a").join("b").join("c");
    fs::create_dir_all(&nested).expect("create a nested working directory");

    for workdir in [&outer, &nested, Path::new("/")] {
        let dir = temp_dir("any-cwd");
        let mut editor = FakeEditor::install(&dir);
        let output = config_command(
            workdir,
            &[
                ("I3NEU_GUI_BINARY", &editor.binary()),
                ("DISPLAY", Path::new(":42")),
            ],
        );
        assert!(
            output.status.success(),
            "config must work from {}: {}",
            workdir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            wait_for(&editor.started_marker(), Duration::from_secs(10)),
            "the editor did not start from {}",
            workdir.display()
        );
        editor.stop();
    }
}

#[test]
fn the_default_keybinding_and_the_terminal_command_start_the_same_program() {
    use i3neu_config::{Action, fallback::default_config};

    // What the window manager's built-in default config binds: the shortcut must
    // run the very command this binary is installed as, and that command must
    // start the very editor binary the GUI package builds. No second editor, no
    // second config path, no second IPC socket.
    let config = default_config();
    let binding = config
        .keybindings
        .iter()
        .find(|binding| binding.keys == "Mod4+Shift+c")
        .expect("the default config binds Mod4+Shift+c");
    let Action::Spawn { command } = &binding.action else {
        panic!("the GUI shortcut must start a program");
    };
    assert_eq!(command, "config");

    // The command name is this binary, and the editor it starts is the GUI's
    // own binary — installed next to it (the launcher checks the sibling before
    // PATH, which is what an install of all binaries into one bin dir gives).
    let config_bin = Path::new(CONFIG_BIN);
    let gui_bin = Path::new(env!("CARGO_BIN_EXE_i3neu-gui"));
    assert_eq!(
        config_bin.parent(),
        gui_bin.parent(),
        "the terminal command and the editor are installed together"
    );
    assert_eq!(gui_bin.file_name(), Some(std::ffi::OsStr::new("i3neu-gui")));
    assert_eq!(config_bin.file_name(), Some(std::ffi::OsStr::new("config")));
}

#[test]
fn config_help_and_version_are_actionable() {
    for flag in ["--help", "-h"] {
        let output = Command::new(CONFIG_BIN)
            .arg(flag)
            .output()
            .expect("run --help");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{flag} must succeed");
        assert!(stdout.contains("configuration editor"), "{flag}: {stdout}");
        assert!(stdout.contains("I3NEU_GUI_BINARY"), "{flag}: {stdout}");
    }

    let output = Command::new(CONFIG_BIN)
        .arg("--version")
        .output()
        .expect("run --version");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(stdout.contains("i3neu config"), "{stdout}");

    let output = Command::new(CONFIG_BIN)
        .arg("--not-an-option")
        .output()
        .expect("run with an unknown option");
    assert!(
        !output.status.success(),
        "an unknown option must be refused, not ignored"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--not-an-option"), "{stderr}");
}
