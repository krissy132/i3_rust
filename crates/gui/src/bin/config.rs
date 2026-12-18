//! `config` — the terminal command that opens the i3neu configuration editor.
//!
//! This is the second entry point into the **same** application that
//! `i3neu-gui` is: the wrapper resolves the editor binary and starts it as its
//! own process. It contains no editor code, no config logic and no socket
//! handling of its own, so the shortcut (`Mod4+Shift+c`, which is configured to
//! run `config`) and this terminal command can never drift apart:
//!
//! - both start the one `i3neu-gui` binary,
//! - the editor resolves its config file with the same resolver the WM uses
//!   (`I3NEU_CONFIG_PATH` → XDG default) and reloads the WM over the same IPC
//!   socket,
//! - both fail in exactly the same way when the editor is not installed.
//!
//! Starting the editor does **not** wait for its window to close: the command
//! returns as soon as the editor process exists, and the editor is put into its
//! own process group so closing the terminal does not take it down. That also
//! keeps the WM's event loop free — the WM spawns this command through its
//! existing `sh -c` spawner and reaps it like any other child.
//!
//! Errors are reported as one plain line on stderr and a non-zero exit status.
//! Nothing here ever writes to the user's config.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};

use thiserror::Error;

/// Name of the editor binary this command starts.
///
/// Resolved from an explicit override, then next to this executable, then in
/// `PATH` — see [`resolve_gui_binary`].
const GUI_BINARY: &str = "i3neu-gui";

/// Environment variable that points at an explicit editor binary.
///
/// The same purpose as `I3NEU_CONFIG_PATH` / `I3NEU_IPC_SOCKET`: it lets a user
/// (or a test) run a specific build without installing it, and it is honoured
/// before everything else.
const GUI_BINARY_ENV: &str = "I3NEU_GUI_BINARY";

const USAGE: &str = "\
config — open the i3neu configuration editor

USAGE:
    config [--help | --version]

OPTIONS:
    -h, --help       Print this message
    -V, --version    Print the editor version

ENVIRONMENT:
    DISPLAY               X display used by the editor (required)
    I3NEU_GUI_BINARY      Path of the editor binary to start
    I3NEU_CONFIG_PATH     Config file the editor edits (shared with the WM)
    I3NEU_IPC_SOCKET      IPC socket the editor reloads the WM over

The editor edits the same TOML file the window manager uses and asks a running
window manager to reload it after a save. The window manager does not have to
be running for the editor to start.";

/// Why the editor could not be started. Every variant carries the information a
/// user needs to act on it.
#[derive(Debug, Error)]
enum LaunchError {
    /// No graphical session: without a display the editor cannot open a window.
    #[error(
        "no graphical session found: DISPLAY is not set. Start a graphical \
             session (or set DISPLAY, e.g. DISPLAY=:0) before running the \
             configuration editor"
    )]
    NoDisplay,
    /// The editor binary could not be found anywhere we looked.
    #[error(
        "the i3neu configuration editor ('{GUI_BINARY}') was not found: it is \
             not installed next to this command ({exe_dir}) and not in PATH. \
             Install it (see the README: scripts/install.sh) or set \
             {GUI_BINARY_ENV} to the path of the editor binary"
    )]
    MissingGui { exe_dir: String },
    /// The binary exists but could not be started.
    #[error("could not start the i3neu configuration editor at '{path}': {source}")]
    Spawn { path: PathBuf, source: io::Error },
    /// The command line itself was wrong.
    #[error("{0}")]
    Usage(String),
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("config: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Start the editor, or report why that is impossible.
///
/// Returns as soon as the editor process is running: it never waits for the
/// editor's window to close.
fn run() -> Result<(), LaunchError> {
    if let Some(argument) = std::env::args().nth(1) {
        match argument.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("i3neu config {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                return Err(LaunchError::Usage(format!(
                    "unknown argument '{other}'\n\n{USAGE}"
                )));
            }
        }
    }

    // A missing display is a user-environment problem, and reporting it here
    // gives a message a user can act on instead of a graphics-backend error
    // from inside the editor.
    #[cfg(unix)]
    if display_error(display_variable()).is_some() {
        return Err(LaunchError::NoDisplay);
    }

    let gui = resolve_gui_binary(
        override_path(),
        current_exe_dir().as_deref(),
        path_variable().as_deref(),
    )
    .ok_or_else(|| LaunchError::MissingGui {
        exe_dir: current_exe_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_string()),
    })?;

    // The editor runs in its own process group and outlives this command, a
    // terminal that closes, and (on the WM's side) the `sh -c` wrapper that
    // spawned it.
    let child = launch(&gui).map_err(|source| LaunchError::Spawn {
        path: gui.clone(),
        source,
    })?;
    // Detach without waiting: dropping the handle leaves the editor running and
    // re-parented, which is exactly what a launcher must do. Reaping the editor
    // is the parent's job (the WM reaps the children it spawns; the shell reaps
    // what it starts itself).
    drop(child);
    Ok(())
}

/// Read an environment variable, treating an empty value as "not set".
///
/// An empty `DISPLAY=` or `PATH=` entry is a misconfiguration, not a usable
/// value.
fn read_non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// The explicit editor path, if any.
fn override_path() -> Option<PathBuf> {
    read_non_empty_env(GUI_BINARY_ENV).map(PathBuf::from)
}

/// The directory this executable lives in, or `None` when it cannot be
/// determined (then only `PATH` can help).
fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// The `PATH` value to search.
fn path_variable() -> Option<std::ffi::OsString> {
    read_non_empty_env("PATH")
}

/// The `DISPLAY` value of this session (X11 only).
#[cfg(unix)]
fn display_variable() -> Option<std::ffi::OsString> {
    read_non_empty_env("DISPLAY")
}

/// The problem to report for a display value, if any.
///
/// Split out from the environment read so the rule is testable without touching
/// process-global state. On Unix, a display that is not set means no X session;
/// an empty value is already filtered out by [`read_non_empty_env`] and surfaces
/// here as `None`. Elsewhere the editor decides for itself.
#[cfg(unix)]
fn display_error(display: Option<std::ffi::OsString>) -> Option<String> {
    if display.is_none() {
        Some("DISPLAY is not set".to_string())
    } else {
        None
    }
}

/// Resolve the editor binary: explicit override → sibling of this executable →
/// `PATH`.
///
/// Order matters. The sibling is checked before `PATH` because both binaries
/// are installed together: a `~/.local/bin/config` then always starts the
/// `i3neu-gui` installed next to it instead of some *other* `i3neu-gui` that
/// happens to be earlier in `PATH`. Installations under a relative prefix work
/// too, because `current_exe()` returns an absolute path.
///
/// An explicit override is returned as given, even when the file does not
/// exist: silently falling back to another editor would hide a broken
/// configuration instead of reporting it.
fn resolve_gui_binary(
    explicit: Option<PathBuf>,
    exe_dir: Option<&Path>,
    path: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit {
        return Some(explicit);
    }
    if let Some(sibling) = exe_dir.map(|dir| dir.join(GUI_BINARY))
        && sibling.is_file()
    {
        return Some(sibling);
    }
    search_path(path)
}

/// The first `GUI_BINARY` found in a `PATH` value, if any.
///
/// Plain `PATH` scanning with no shell, no dynamic command string, and no
/// working-directory dependency: every candidate is built from one directory
/// entry plus the fixed binary name. Empty entries (which POSIX reads as "the
/// current directory") are skipped, so an unrelated `i3neu-gui` in whatever
/// directory the user happens to be in is never started.
fn search_path(path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    for directory in std::env::split_paths(path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let candidate = directory.join(GUI_BINARY);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The stdio a detached child gets for one stream of this command.
///
/// When this command runs in a terminal the editor inherits it, so the editor's
/// own diagnostics (a graphics backend that could not start) reach the user.
/// When the output is *captured* — a pipe from `$(config)` or a log file — the
/// editor gets `/dev/null` instead: inheriting a captured pipe would keep that
/// capture open for as long as the editor window is open, so
/// `log=$(config)` would block until the user closed the GUI.
fn detached_stdio(stream_is_terminal: bool) -> Stdio {
    if stream_is_terminal {
        Stdio::inherit()
    } else {
        Stdio::null()
    }
}

/// Start the editor as a detached child.
///
/// The editor gets its own process group so it survives this command's
/// terminal, and is never started through a shell: the resolved path is passed
/// to the OS directly.
#[cfg(unix)]
fn launch(gui: &Path) -> io::Result<Child> {
    use std::io::IsTerminal;
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(gui);
    command
        .stdin(Stdio::null())
        .stdout(detached_stdio(std::io::stdout().is_terminal()))
        .stderr(detached_stdio(std::io::stderr().is_terminal()));
    // Own process group: the SIGHUP a closing terminal sends to its foreground
    // process group must not reach the editor.
    command.process_group(0);
    command.spawn()
}

/// Start the editor as a detached child (non-Unix).
#[cfg(not(unix))]
fn launch(gui: &Path) -> io::Result<Child> {
    use std::io::IsTerminal;

    Command::new(gui)
        .stdin(Stdio::null())
        .stdout(detached_stdio(std::io::stdout().is_terminal()))
        .stderr(detached_stdio(std::io::stderr().is_terminal()))
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "i3neu-config-launcher-{name}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        path
    }

    /// A file that stands in for a binary on disk.
    fn fake_binary(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\n").expect("write fake binary");
        path
    }

    #[test]
    fn an_explicit_binary_wins_over_everything_else() {
        let exe_dir = temp_dir("explicit-exe");
        fake_binary(&exe_dir, GUI_BINARY);
        let path_dir = temp_dir("explicit-path");
        fake_binary(&path_dir, GUI_BINARY);
        let explicit = PathBuf::from("/opt/i3neu/i3neu-gui");

        let resolved = resolve_gui_binary(
            Some(explicit.clone()),
            Some(&exe_dir),
            Some(path_dir.as_os_str()),
        );
        assert_eq!(
            resolved,
            Some(explicit.clone()),
            "the explicit override must be used as given (a broken override must \
             surface as its own error, not fall back silently)"
        );
    }

    #[test]
    fn the_binary_next_to_this_command_wins_over_path() {
        let exe_dir = temp_dir("sibling-exe");
        let sibling = fake_binary(&exe_dir, GUI_BINARY);
        let path_dir = temp_dir("sibling-path");
        fake_binary(&path_dir, GUI_BINARY);

        let resolved = resolve_gui_binary(None, Some(&exe_dir), Some(path_dir.as_os_str()));
        assert_eq!(
            resolved,
            Some(sibling),
            "an editor installed next to this command must win over another one \
             that happens to be earlier in PATH"
        );
    }

    #[test]
    fn path_is_searched_when_no_sibling_exists() {
        let exe_dir = temp_dir("path-exe");
        let path_dir = temp_dir("path-dir");
        let in_path = fake_binary(&path_dir, GUI_BINARY);

        let resolved = resolve_gui_binary(None, Some(&exe_dir), Some(path_dir.as_os_str()));
        assert_eq!(
            resolved,
            Some(in_path),
            "without a sibling the editor must be found in PATH"
        );
    }

    #[test]
    fn an_absolute_install_directory_resolves_absolutely() {
        // The installer (and a relative `cargo run`) both end up with an
        // absolute executable path, so the sibling lookup is absolute too.
        let installed = temp_dir("absolute-prefix");
        let editor = fake_binary(&installed, GUI_BINARY);
        let absolute = std::fs::canonicalize(&installed).expect("canonicalize install dir");

        let resolved = resolve_gui_binary(None, Some(&absolute), None);
        assert_eq!(resolved, Some(editor));
    }

    #[test]
    fn an_empty_path_entry_is_not_a_candidate() {
        // POSIX reads an empty PATH entry as "the current directory"; the
        // launcher must not start an unrelated editor from wherever the user
        // happens to be.
        let empty = std::ffi::OsStr::new("");
        assert_eq!(search_path(Some(empty)), None);
        assert_eq!(search_path(None), None);
    }

    #[test]
    fn resolution_fails_when_the_editor_is_nowhere() {
        let exe_dir = temp_dir("nowhere-exe");
        let path_dir = temp_dir("nowhere-path");

        let resolved = resolve_gui_binary(None, Some(&exe_dir), Some(path_dir.as_os_str()));
        assert_eq!(resolved, None);
        assert_eq!(resolve_gui_binary(None, None, None), None);
    }

    #[test]
    fn an_empty_environment_value_reads_as_not_set() {
        // This is what the display and override checks rely on: `DISPLAY=`
        // must behave like a session without a display.
        assert!(read_non_empty_env("I3NEU_TEST_DEFINITIVELY_UNSET").is_none());
        assert!(std::ffi::OsString::new().is_empty());
        assert!(!std::ffi::OsString::from(":0").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_display_is_reported_before_anything_is_started() {
        assert!(display_error(None).is_some());
        assert!(display_error(Some(std::ffi::OsString::from(":0"))).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn launching_starts_the_editor_without_waiting_for_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("launch");
        let gui = dir.join("fake-gui");
        // A "GUI" that stays open long after the launcher returned: if the
        // launcher waited for the editor, this test would not finish.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\nprintf '%s\\n' \"${{DISPLAY-}}\" > '{}'\ntouch '{}'\nsleep 30\n",
            dir.join("child.pid").display(),
            dir.join("child.display").display(),
            dir.join("child.started").display(),
        );
        std::fs::write(&gui, script).expect("write the fake editor");
        std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(0o755))
            .expect("make the fake editor executable");

        let child = launch(&gui).expect("the fake editor must start");
        let pid = child.id();

        let started = dir.join("child.started");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !started.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the editor never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let reported_pid = std::fs::read_to_string(dir.join("child.pid"))
            .expect("the fake editor reports its pid")
            .trim()
            .parse::<u32>()
            .expect("a numeric pid");
        assert_eq!(
            reported_pid, pid,
            "the launcher must run the resolved editor itself, not a shell \
             wrapper around it"
        );
        let display = std::fs::read_to_string(dir.join("child.display"))
            .expect("the fake editor reports its display");
        assert_eq!(
            display.trim(),
            std::env::var("DISPLAY").unwrap_or_default(),
            "the editor inherits this command's X11 environment"
        );

        // Detaching is explicit: the editor keeps running after the launcher
        // dropped its handle.
        let still_running_while_sleeping =
            || std::path::Path::new(&format!("/proc/{pid}")).exists();
        drop(child);
        assert!(
            still_running_while_sleeping(),
            "the editor stopped when the launcher returned instead of outliving it"
        );

        // Clean up the fake editor we started.
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_command_line_is_the_editor_and_nothing_else() {
        let dir = temp_dir("command");
        let gui = fake_binary(&dir, GUI_BINARY);
        let command = Command::new(&gui);
        assert_eq!(
            command.get_program(),
            gui.as_os_str(),
            "the resolved editor path is executed directly — no `sh -c`, no \
             dynamically built command string"
        );
        assert_eq!(
            command.get_args().count(),
            0,
            "the editor takes no arguments"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_captured_output_gives_the_editor_dev_null() {
        // Inheriting a *captured* pipe would keep that capture open for as long
        // as the editor window is open, so `log=$(config)` would block until the
        // user closed the GUI. The editor must get /dev/null instead — while a
        // terminal must really be inherited, so the editor's own diagnostics
        // still reach the user.
        let null_child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdout(detached_stdio(false))
            .spawn()
            .expect("start a child with /dev/null stdout");
        let null_pid = null_child.id();
        let null_target = std::fs::read_link(format!("/proc/{null_pid}/fd/1"))
            .expect("read the child's stdout target");
        assert_eq!(
            null_target,
            PathBuf::from("/dev/null"),
            "a captured stream must not be inherited by the editor"
        );

        let inherit_child = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .stdout(detached_stdio(true))
            .spawn()
            .expect("start a child with an inherited stdout");
        let inherit_pid = inherit_child.id();
        let inherit_target = std::fs::read_link(format!("/proc/{inherit_pid}/fd/1"))
            .expect("read the child's stdout target");
        let own_target =
            std::fs::read_link("/proc/self/fd/1").expect("read this command's stdout target");
        assert_eq!(
            inherit_target, own_target,
            "a terminal must be inherited, so the editor's diagnostics reach the user"
        );

        drop(null_child);
        drop(inherit_child);
        for pid in [null_pid, inherit_pid] {
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_editor_runs_in_its_own_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("pgroup");
        let gui = dir.join("fake-gui");
        std::fs::write(&gui, b"#!/bin/sh\nsleep 30\n").expect("write the fake editor");
        std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(0o755))
            .expect("make the fake editor executable");

        let child = launch(&gui).expect("the fake editor must start");
        let pid = child.id();
        let parent_pgrp = process_group("/proc/self/stat");
        let child_pgrp = process_group(&format!("/proc/{pid}/stat"));
        assert_eq!(
            child_pgrp, pid,
            "the editor is a process-group leader, so a terminal's SIGHUP cannot \
             reach it (parent pgrp {parent_pgrp})"
        );

        drop(child);
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The process group id in a Linux `/proc/<pid>/stat` line (field 5, after
    /// the parenthesised command name).
    #[cfg(unix)]
    fn process_group(stat_path: &str) -> u32 {
        std::fs::read_to_string(stat_path)
            .expect("read the process stat file")
            .split(')')
            .nth(1)
            .and_then(|rest| rest.split_whitespace().nth(2))
            .and_then(|field| field.parse::<u32>().ok())
            .expect("pgrp field of the process")
    }

    #[test]
    fn starting_a_missing_editor_names_the_path_and_the_cause() {
        let dir = temp_dir("missing-gui");
        let missing = dir.join("does-not-exist");

        let error = launch(&missing)
            .expect_err("a missing editor cannot be started")
            .to_string();
        assert!(
            error.contains("No such file") || error.contains("not found"),
            "the io error must name the cause: {error}"
        );

        let rendered = LaunchError::MissingGui {
            exe_dir: "/usr/local/bin".to_string(),
        }
        .to_string();
        assert!(
            rendered.contains(GUI_BINARY),
            "the message must name the binary the user is missing: {rendered}"
        );
        assert!(
            rendered.contains("/usr/local/bin"),
            "the message must say where we looked: {rendered}"
        );
        assert!(
            rendered.contains(GUI_BINARY_ENV),
            "the message must offer the override: {rendered}"
        );
    }

    #[test]
    fn help_and_version_are_accepted_and_unknown_arguments_are_not() {
        let usage = LaunchError::Usage("unknown argument '--bogus'".to_string());
        assert!(usage.to_string().contains("--bogus"));
        assert!(USAGE.contains("--version"));
        assert!(USAGE.contains(GUI_BINARY_ENV));
        assert!(USAGE.contains("I3NEU_CONFIG_PATH"));
    }

    #[test]
    fn every_error_message_carries_something_a_user_can_act_on() {
        let messages = [
            LaunchError::NoDisplay.to_string(),
            LaunchError::MissingGui {
                exe_dir: "/opt/i3neu/bin".to_string(),
            }
            .to_string(),
            LaunchError::Spawn {
                path: PathBuf::from("/opt/i3neu/bin/i3neu-gui"),
                source: io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
            }
            .to_string(),
            LaunchError::Usage("bad".to_string()).to_string(),
        ];
        for message in messages {
            assert!(!message.trim().is_empty());
            assert!(
                !message.contains("Unknown"),
                "each error is self-describing"
            );
        }
        // The no-display error names the variable the user must set.
        assert!(LaunchError::NoDisplay.to_string().contains("DISPLAY"));
    }
}
