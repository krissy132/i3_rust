//! Shared integration-test harness for the X11 scenarios.
//!
//! Every test that needs a display funnels through [`setup`]:
//!
//! - [`setup`] starts Xvfb + the WM and hands back an [`Env`] (Xvfb, WM, test
//!   client). It is **mandatory** on every platform that supports X11: if
//!   Xvfb cannot be found, started, or reached, the test *fails loudly*
//!   instead of silently passing. Only on platforms where X11 testing is
//!   explicitly unsupported (the Windows dev box) does the harness print
//!   [`SKIP_MSG`] — a loud, grep-able marker that quality-gate tooling and CI
//!   treat as an incomplete run, so a skipped X11 test can never look green.
//! - [`Xvfb`], [`Wm`] and [`Xterm`] kill their child processes (and remove
//!   their temporary files) on drop, so even a panicking test leaves no
//!   orphans behind.
//! - [`Client`] wraps an x11rb connection with the helpers the scenarios need:
//!   create/map windows, wait until the WM has tiled one, read geometry.
//!
//! Xvfb is started with `-displayfd`, which prints the chosen display number
//! to its stderr — no port/display guessing, no collisions with a running X.
//! Its stderr is drained by a watchdog thread, so a *hanging* Xvfb (no output,
//! no socket, no exit) still fails with a timeout instead of blocking the test
//! forever.

#![allow(dead_code)]

use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::{
    Event,
    xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, MapState,
        PropMode, Window, WindowClass,
    },
};
use x11rb::rust_connection::RustConnection;

use i3neu_wm_core::Rect;

/// Printed by every X11 test that had to skip because this platform cannot
/// run X11 at all. Deliberately unique and grep-able: quality-gate tooling and
/// CI fail the run when they see it, because a skipped X11 test is not a
/// passed integration test.
pub const SKIP_MSG: &str = "X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)";

/// The virtual screen every test runs against. 1280x720 matches the scenario
/// the acceptance criteria describe (three windows in the default side-by-side
/// layout: one left half followed by two nested quarter-width panes).
pub const SCREEN_W: u32 = 1280;
pub const SCREEN_H: u32 = 720;

/// How long to wait for Xvfb / WM startup and for tiling to settle.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const POLL_INTERVAL: Duration = Duration::from_millis(25);

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for this test run (pid + counter), so parallel tests
/// never share sockets, configs or stderr files.
pub fn unique(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("i3neu-itest-{tag}-{}-{n}", std::process::id()))
}

/// The WM binary under test, as cargo hands it to integration tests.
///
/// The variable is named after the *binary target* (`i3neu-wm`, dashes kept),
/// not the package name with underscores.
pub fn wm_bin() -> &'static str {
    env!("CARGO_BIN_EXE_i3neu-wm")
}

/// Write a minimal valid config to a unique temp file and return its path.
///
/// Keeps tests hermetic: they never read or modify the developer's real
/// `~/.config/i3neu/config.toml`.
pub fn hermetic_config() -> PathBuf {
    let path = unique("config.toml");
    std::fs::write(
        &path,
        "[terminal]\ncommand = \"xterm\"\n\n[bar]\nenabled = false\n",
    )
    .expect("write hermetic test config");
    path
}

// ---------------------------------------------------------------------------
// Errors and the platform policy
// ---------------------------------------------------------------------------

/// Why the X11 test environment could not be prepared.
///
/// Every case is a *distinct, diagnosable* failure — never a blanket
/// "something went wrong" — so a red run says exactly what to fix.
#[derive(Debug)]
pub enum SetupError {
    /// The Xvfb binary is not installed / not in `PATH`.
    XvfbMissing,
    /// Spawning Xvfb failed for a reason other than "not installed".
    XvfbSpawn(io::Error),
    /// Xvfb closed its stderr without ever printing a display number.
    XvfbNoDisplay { diagnostics: String },
    /// Xvfb exited during startup (with its stderr).
    XvfbExited {
        status: ExitStatus,
        diagnostics: String,
    },
    /// Xvfb started, printed a display number, but never bound its socket in
    /// time (display initialization failure, unwritable `/tmp/.X11-unix`, …).
    XvfbSocketUnreachable { diagnostics: String },
    /// Xvfb produced no output at all within the timeout (hung process).
    XvfbHung,
    /// The xterm binary is not installed / not in `PATH`.
    XtermMissing,
    /// Spawning xterm failed for a reason other than "not installed".
    XtermSpawn(io::Error),
    /// The test client could not connect to the display.
    ClientConnect(x11rb::errors::ConnectError),
    /// The WM binary exited during startup (with its stderr).
    WmExited { status: ExitStatus, stderr: String },
    /// The WM never created its IPC socket in time.
    WmSocketTimeout { stderr: String },
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::XvfbMissing => write!(
                f,
                "the Xvfb binary was not found in PATH — install it \
                 (e.g. 'apt-get install xvfb'); the X11 integration tests \
                 cannot run without a real X server"
            ),
            SetupError::XvfbSpawn(err) => {
                write!(f, "Xvfb could not be started: {err}")
            }
            SetupError::XvfbNoDisplay { diagnostics } => write!(
                f,
                "Xvfb closed its output without reporting a display number \
                 (display initialization failed); stderr: {diagnostics:?}"
            ),
            SetupError::XvfbExited {
                status,
                diagnostics,
            } => write!(
                f,
                "Xvfb exited during startup with {status}; stderr: {diagnostics:?}"
            ),
            SetupError::XvfbSocketUnreachable { diagnostics } => write!(
                f,
                "Xvfb reported a display but never bound its socket \
                 (not an unreachable display, a broken one); stderr: {diagnostics:?}"
            ),
            SetupError::XvfbHung => write!(
                f,
                "Xvfb produced no output within the startup timeout (a hung \
                 X server process)"
            ),
            SetupError::XtermMissing => write!(
                f,
                "the xterm binary was not found in PATH — install it \
                 (e.g. 'apt-get install xterm'); the real-client integration \
                 test needs a real terminal emulator"
            ),
            SetupError::XtermSpawn(err) => {
                write!(f, "xterm could not be started: {err}")
            }
            SetupError::ClientConnect(err) => {
                write!(
                    f,
                    "the test client could not connect to the X server: {err}"
                )
            }
            SetupError::WmExited { status, stderr } => write!(
                f,
                "the WM exited during startup with {status}; stderr: {stderr}"
            ),
            SetupError::WmSocketTimeout { stderr } => write!(
                f,
                "the WM did not create its IPC socket in time; stderr: {stderr}"
            ),
        }
    }
}

/// Platforms where the X11 integration tests are explicitly unsupported.
///
/// The project documentation names the Windows dev box: no X server, no Xvfb,
/// no xterm. Everywhere else (Linux, *BSD, …) X11 testing is a first-class,
/// **mandatory** requirement, and a broken X environment fails the tests.
fn x11_unsupported_platform() -> bool {
    cfg!(windows)
}

/// Apply the platform policy to a [`Result`] and hand back an `Option` the
/// test bodies can `let ... else` on.
///
/// - `Ok` → `Some`.
/// - `Err` on a platform where X11 is unsupported → loud, grep-able skip
///   marker and `None`.
/// - `Err` anywhere else → the test fails with the exact cause: a broken X11
///   environment is a failure, never a silent pass.
pub fn apply_policy(result: Result<Env, SetupError>) -> Option<Env> {
    match result {
        Ok(env) => Some(env),
        Err(err) => {
            if x11_unsupported_platform() {
                // Loud, grep-able skip: only ever printed on unsupported
                // platforms (Windows); CI never sees it.
                println!("{SKIP_MSG}: {err}");
                None
            } else {
                panic!(
                    "the X11 integration test cannot run — this is a broken \
                     test environment, not something to skip over: {err}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Xvfb
// ---------------------------------------------------------------------------

/// A running Xvfb on its own display number.
pub struct Xvfb {
    child: Child,
    /// Detached reader thread draining Xvfb's stderr until it exits; its
    /// `JoinHandle` is kept only so the thread is not silently forgotten in
    /// debuggers — it terminates on its own when the pipe closes.
    _drain: Option<std::thread::JoinHandle<()>>,
    pub display: u32,
}

impl Xvfb {
    /// Start Xvfb on a free display and wait until it binds its socket.
    ///
    /// Returns a classified [`SetupError`] on every failure mode — binary
    /// missing, spawn error, no display number, early exit, socket never
    /// bound, or a hung process with no output. The spawned child is always
    /// killed and reaped on error paths, so no Xvfb leaks behind a failed
    /// test setup.
    pub fn try_start() -> Result<Xvfb, SetupError> {
        let mut child = match Command::new("Xvfb")
            .args(["-displayfd", "2"])
            .args(["-screen", "0", &format!("{SCREEN_W}x{SCREEN_H}x24")])
            .arg("-nolisten")
            .arg("tcp")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SetupError::XvfbMissing);
            }
            Err(err) => return Err(SetupError::XvfbSpawn(err)),
        };

        let stderr = match child.stderr.take() {
            Some(stderr) => stderr,
            None => {
                // Cannot happen with `.stderr(Stdio::piped())`, but handle it
                // instead of leaking the child.
                let _ = child.kill();
                let _ = child.wait();
                return Err(SetupError::XvfbNoDisplay {
                    diagnostics: "stderr pipe was not captured".to_owned(),
                });
            }
        };

        // Drain stderr on a watchdog thread: it forwards every line until the
        // pipe closes, so a completely hung Xvfb still fails with a timeout
        // instead of blocking the setup forever.
        let (lines_tx, lines_rx) = mpsc::channel::<String>();
        let drain = std::thread::spawn(move || {
            let mut reader = io::BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if lines_tx.send(line.clone()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        // `-displayfd` writes the chosen display number as a line on stderr.
        // Some environments (WSL with an X server already on :0) prepend
        // socket-listener warnings, so scan for the first line that parses as
        // the number instead of assuming it comes first.
        let mut diagnostics = String::new();
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let display: u32 = loop {
            let now = Instant::now();
            if now >= deadline {
                reap(&mut child);
                return Err(SetupError::XvfbHung);
            }
            match lines_rx.recv_timeout(deadline - now) {
                Ok(line) => {
                    diagnostics.push_str(&line);
                    if let Ok(number) = line.trim().parse() {
                        break number;
                    }
                    // Xvfb died during startup: stop waiting early.
                    if let Ok(Some(status)) = child.try_wait() {
                        reap(&mut child);
                        return Err(SetupError::XvfbExited {
                            status,
                            diagnostics,
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    reap(&mut child);
                    return Err(SetupError::XvfbHung);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // EOF without a display number.
                    let status = child.try_wait().ok().flatten();
                    reap(&mut child);
                    return Err(match status {
                        Some(status) => SetupError::XvfbExited {
                            status,
                            diagnostics,
                        },
                        None => SetupError::XvfbNoDisplay { diagnostics },
                    });
                }
            }
        };

        // The server binds /tmp/.X11-unix/X<display>. Poll for the socket;
        // a bind failure (permissions, sticky bit) never produces it.
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if socket.exists() {
                return Ok(Xvfb {
                    child,
                    _drain: Some(drain),
                    display,
                });
            }
            // Xvfb died during startup (e.g. the bind failed) — stop waiting.
            if let Ok(Some(status)) = child.try_wait() {
                reap(&mut child);
                return Err(SetupError::XvfbExited {
                    status,
                    diagnostics,
                });
            }
            if Instant::now() >= deadline {
                reap(&mut child);
                return Err(SetupError::XvfbSocketUnreachable { diagnostics });
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// [`Xvfb::try_start`] under the platform policy: `None` only on platforms
    /// where X11 is unsupported, a panicking test failure everywhere else.
    pub fn start() -> Option<Xvfb> {
        match Xvfb::try_start() {
            Ok(xvfb) => Some(xvfb),
            Err(err) => {
                if x11_unsupported_platform() {
                    println!("{SKIP_MSG}: {err}");
                    None
                } else {
                    panic!(
                        "the X11 integration test cannot run — this is a broken \
                         test environment, not something to skip over: {err}"
                    );
                }
            }
        }
    }

    /// The display as `":N"`, for `--display` and for client connections.
    pub fn display_str(&self) -> String {
        format!(":{}", self.display)
    }

    /// The Xvfb PID (so tests can verify the process is really gone).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        reap(&mut self.child);
        // A Unix-socket file outlives the server that created it, so a
        // killed Xvfb leaves its display socket behind. The display number
        // was allocated to this process by `-displayfd`, so the leftover is
        // ours to remove — no socket rest may stay behind (the same stale
        // socket would otherwise occupy the display number).
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{}", self.display));
        let _ = std::fs::remove_file(socket);
    }
}

/// Kill a child and reap it, so no zombie (or live server) survives the test
/// that started it. `kill()` already sends SIGKILL, which no X server can
/// ignore, so this cannot hang on a live child.
fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// The window manager
// ---------------------------------------------------------------------------

/// A running `i3neu` WM process against a specific Xvfb.
pub struct Wm {
    child: Child,
    pub socket: PathBuf,
    /// The config file the WM was started with (robustness tests break this
    /// file to exercise the reload path).
    pub config_path: Option<PathBuf>,
    /// The crash-recovery state file. Always a unique temp path unless a test
    /// explicitly reuses one (restart scenarios), so no test ever reads or
    /// writes the developer's real `~/.local/state/i3neu/state.json`.
    pub state_path: PathBuf,
    /// Temporary files the harness owns and removes on drop.
    owned_files: Vec<PathBuf>,
    /// Temporary directories the harness owns and removes on drop.
    owned_dirs: Vec<PathBuf>,
    stderr_path: PathBuf,
}

impl Wm {
    /// Start the WM with a hermetic minimal config and wait until ready.
    ///
    /// The config is written to a unique temp file so tests never depend on
    /// the developer's real `~/.config/i3neu/config.toml`. Tests that need a
    /// specific config call [`Wm::start_with`] with their own path.
    pub fn start(xvfb: &Xvfb) -> Wm {
        Wm::start_with(xvfb, Some(&hermetic_config()))
    }

    /// Start the WM against a specific config file and wait until ready.
    ///
    /// Panics with a stderr excerpt if startup fails — a WM that cannot start
    /// is a real bug, not something to skip over.
    ///
    /// The config file is harness-owned (the whole suite writes its configs
    /// to unique temp paths): it is removed on drop together with the IPC
    /// socket and the stderr capture.
    pub fn start_with(xvfb: &Xvfb, config: Option<&Path>) -> Wm {
        Wm::start_with_env(xvfb, config, &[])
    }

    /// Like [`Wm::start_with`], but with extra environment variables set on
    /// the WM process — used for test hooks such as the injected-panic hook.
    pub fn start_with_env(xvfb: &Xvfb, config: Option<&Path>, extra_env: &[(&str, &str)]) -> Wm {
        let state_dir = unique("state");
        let state_path = state_dir.join("state.json");
        Wm::start_with_state_and_env(xvfb, config, &state_path, extra_env, true)
    }

    /// Start the WM with a caller-provided state file (restart scenarios reuse
    /// the same path for the crashed and the new instance).
    ///
    /// The caller owns the state path; the harness does not remove it here so
    /// it survives the first WM instance.
    pub fn start_with_state(xvfb: &Xvfb, config: Option<&Path>, state_path: &Path) -> Wm {
        Wm::start_with_state_and_env(xvfb, config, state_path, &[], false)
    }

    /// Shared implementation of all start helpers.
    fn start_with_state_and_env(
        xvfb: &Xvfb,
        config: Option<&Path>,
        state_path: &Path,
        extra_env: &[(&str, &str)],
        own_state_dir: bool,
    ) -> Wm {
        let socket = unique("ipc");
        let stderr_path = unique("wm-stderr");
        let mut cmd = wm_command(xvfb, &socket, config, state_path);
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        let child = match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                std::fs::File::create(&stderr_path).expect("create stderr capture file"),
            ))
            .spawn()
        {
            Ok(child) => child,
            Err(err) => panic!("failed to spawn the WM binary: {err}"),
        };
        let mut owned_dirs = Vec::new();
        if own_state_dir && let Some(parent) = state_path.parent() {
            owned_dirs.push(parent.to_path_buf());
        }
        let mut wm = Wm {
            child,
            socket,
            config_path: config.map(Path::to_path_buf),
            state_path: state_path.to_path_buf(),
            stderr_path,
            // The config was created by the harness (unique temp path), so it
            // is ours to clean up.
            owned_files: config.into_iter().map(Path::to_path_buf).collect(),
            owned_dirs,
        };
        wm.wait_ready();
        wm
    }

    /// The WM's PID (for `kill -9` robustness tests).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Whether the WM process is still running.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// `kill -9` the WM without letting it clean up (robustness test: the
    /// display must survive, and a new WM must be able to take over).
    pub fn kill_forcibly(&mut self) {
        // On Unix, Child::kill() sends SIGKILL — exactly kill -9.
        reap(&mut self.child);
    }

    /// Wait until the IPC socket exists (= the WM completed startup) or fail
    /// with the WM's stderr.
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if self.socket.exists() {
                return;
            }
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    panic!("WM exited during startup with {status}: {}", self.stderr())
                }
                Ok(None) => {}
                Err(err) => panic!("failed to poll the WM process: {err}"),
            }
            if Instant::now() >= deadline {
                panic!(
                    "WM did not create its IPC socket in time: {}",
                    self.stderr()
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Wait until the WM process exits and return its status (`None` on
    /// timeout). A clean controlled shutdown must end with a success status.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        wait_exit(&mut self.child, timeout)
    }

    /// Everything the WM has written to stderr so far (startup diagnostics,
    /// fallback warnings, injected-panic messages).
    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    /// Wait until the WM's stderr contains `needle`; panics with the full log
    /// on timeout. Used to prove that a non-fatal problem was actually
    /// reported instead of silently swallowed.
    pub fn wait_stderr(&self, needle: &str) -> String {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let stderr = self.stderr();
            if stderr.contains(needle) {
                return stderr;
            }
            if Instant::now() >= deadline {
                panic!("WM stderr never contained {needle:?}; stderr: {stderr}");
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for Wm {
    fn drop(&mut self) {
        reap(&mut self.child);
        // No leftovers: the IPC socket and the harness-owned temp files are
        // removed even when the test failed or panicked.
        let _ = std::fs::remove_file(&self.socket);
        for file in &self.owned_files {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_file(&self.state_path);
        let mut corrupt = self.state_path.clone().into_os_string();
        corrupt.push(".corrupt");
        let _ = std::fs::remove_file(PathBuf::from(corrupt));
        for dir in &self.owned_dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
        let _ = std::fs::remove_file(&self.stderr_path);
    }
}

/// The `i3neu run` command line for the WM. Shared by [`Wm::start_with`] and
/// by tests that expect startup itself to fail (single-instance check).
pub fn wm_command(xvfb: &Xvfb, socket: &Path, config: Option<&Path>, state: &Path) -> Command {
    let mut cmd = Command::new(wm_bin());
    cmd.arg("run")
        .arg("--display")
        .arg(xvfb.display_str())
        .arg("--socket")
        .arg(socket)
        .arg("--state")
        .arg(state);
    if let Some(config) = config {
        cmd.arg("--config").arg(config);
    }
    cmd
}

/// Wait until `child` exits; return its status. `None` on timeout — the
/// caller then decides whether that is a failure (and kills the child).
pub fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    None
}

// ---------------------------------------------------------------------------
// A real terminal client
// ---------------------------------------------------------------------------

/// A real `xterm` process on the harness display, with a unique window title
/// used to identify its window over X11.
pub struct Xterm {
    child: Child,
    stderr_path: PathBuf,
    /// Window title (`-T`), matching the window's `WM_NAME`.
    pub title: String,
}

impl Xterm {
    /// Start an xterm displaying on `xvfb` with the given title.
    ///
    /// `-e sleep 300` keeps the window open until the client is terminated;
    /// the child command exits through the pty hangup when xterm dies, so
    /// terminating the client terminates its process tree too.
    ///
    /// We use `exec sleep 300` to make the sleep process a direct child of
    /// xterm (no intermediate shell), which allows xterm to forward SIGHUP
    /// on normal exit.
    pub fn start(xvfb: &Xvfb, title: &str) -> Result<Xterm, SetupError> {
        let stderr_path = unique("xterm-stderr");
        let child = match Command::new("xterm")
            .arg("-display")
            .arg(xvfb.display_str())
            .arg("-T")
            .arg(title)
            .arg("-e")
            .arg("sh")
            .arg("-c")
            .arg("exec sleep 300")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                std::fs::File::create(&stderr_path).expect("create xterm stderr file"),
            ))
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                // Even on the failure path no temp resource stays behind.
                let _ = std::fs::remove_file(&stderr_path);
                if err.kind() == io::ErrorKind::NotFound {
                    return Err(SetupError::XtermMissing);
                }
                return Err(SetupError::XtermSpawn(err));
            }
        };
        Ok(Xterm {
            child,
            stderr_path,
            title: title.to_owned(),
        })
    }

    /// Everything the xterm has written to stderr so far.
    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    /// The xterm PID, so tests can verify the process is really gone.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Terminate the client and wait for the process to actually exit.
    ///
    /// Uses SIGKILL (via `Child::kill()`); no process can survive it.
    /// Returns the exit status, or `None` if the process survived even SIGKILL
    /// within the timeout (never expected).
    ///
    /// Killing the xterm closes its pty, which hangs up the `sleep` child
    /// process, so the whole client tree goes away — and the X server destroys
    /// the windows the dead client created.
    pub fn terminate(&mut self) -> Option<ExitStatus> {
        wait_exit_after_kill(&mut self.child)
    }
}

impl Drop for Xterm {
    fn drop(&mut self) {
        reap(&mut self.child);
        let _ = std::fs::remove_file(&self.stderr_path);
    }
}

/// Kill a child with SIGKILL, then wait for it to exit. Returns its exit status.
fn wait_exit_after_kill(child: &mut Child) -> Option<ExitStatus> {
    let _ = child.kill(); // SIGKILL
    wait_exit(child, STARTUP_TIMEOUT)
}

// ---------------------------------------------------------------------------
// The test client
// ---------------------------------------------------------------------------

/// An x11rb connection to the harness display, plus the helpers the scenarios
/// need. Tests that need a second connection (e.g. a client that acts before
/// the WM exists) simply call [`Client::try_connect`] again.
pub struct Client {
    conn: RustConnection,
    pub root: Window,
    depth: u8,
    visual: u32,
}

impl Client {
    /// Connect to the display; returns the raw [`SetupError`] on failure.
    pub fn try_connect(xvfb: &Xvfb) -> Result<Client, SetupError> {
        let (conn, screen) = RustConnection::connect(Some(&xvfb.display_str()))
            .map_err(SetupError::ClientConnect)?;
        // Copy the (Copy) screen fields out before moving `conn` into the Client.
        let (root, depth, visual) = {
            let info = &conn.setup().roots[screen];
            (info.root, info.root_depth, info.root_visual)
        };
        // The XKB handshake is what makes `xkb::get_state` (the lock-state
        // probe the keybinding tests use) answer at all: without it the server
        // refuses the request with an `Access` error, and every lock check
        // would then see "no lock" no matter how hard the test tried. It is
        // idempotent and cheap, so every test connection negotiates it once.
        use x11rb::protocol::xkb;
        let _ = xkb::use_extension(&conn, 1, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok());
        Ok(Client {
            conn,
            root,
            depth,
            visual,
        })
    }

    /// [`Client::try_connect`], failing the test when the display cannot be
    /// reached (a broken environment, never a skip).
    pub fn connect(xvfb: &Xvfb) -> Client {
        match Client::try_connect(xvfb) {
            Ok(client) => client,
            Err(err) => panic!("the test client could not connect: {err}"),
        }
    }

    /// The raw x11rb connection, for requests the helpers below do not cover.
    pub fn conn(&self) -> &RustConnection {
        &self.conn
    }

    /// Create an InputOutput window at 1x1 (override-redirect optional) with
    /// the given title. The window is *not* mapped yet — the caller decides
    /// when (and whether) to map it.
    pub fn create_window(&self, title: &str, override_redirect: bool) -> Window {
        let aux = CreateWindowAux::new().override_redirect(u32::from(override_redirect));
        // X11 CreateWindow takes an XID chosen by the *client* (0 is not a
        // valid id); x11rb hands them out from its per-connection allocator.
        // The request itself is a VoidCookie — it returns no id, the id we
        // passed is the window.
        let win = self.conn.generate_id().expect("generate a window id");
        self.conn
            .create_window(
                self.depth,
                win,
                self.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                self.visual,
                &aux,
            )
            .expect("create_window failed")
            .check()
            .expect("create_window errored");
        if !title.is_empty() {
            self.set_title(win, title);
        }
        win
    }

    /// Select an event mask on a window the test client created.
    ///
    /// Used to give a test window an ICCCM client's capabilities: a window that
    /// offers `WM_DELETE_WINDOW` has to be able to see the close request.
    pub fn change_event_mask(&self, win: Window, mask: EventMask) {
        self.conn
            .change_window_attributes(win, &ChangeWindowAttributesAux::new().event_mask(mask))
            .expect("change_window_attributes failed")
            .check()
            .expect("selecting events errored");
    }

    /// Set an ATOM property (e.g. `WM_PROTOCOLS`) to the given atoms.
    pub fn set_atom_property(&self, win: Window, property: u32, atoms: &[u32]) {
        let bytes: Vec<u8> = atoms.iter().flat_map(|atom| atom.to_ne_bytes()).collect();
        self.conn
            .change_property(
                PropMode::REPLACE,
                win,
                property,
                AtomEnum::ATOM,
                32,
                atoms.len() as u32,
                &bytes,
            )
            .expect("change_property failed")
            .check()
            .expect("setting the atom property errored");
    }

    /// Set a 32-bit CARDINAL property (e.g. `_NET_WM_STRUT`) on a window.
    pub fn set_cardinal_property(&self, win: Window, name: &str, values: &[u32]) {
        let atom = self
            .intern_atom(name)
            .unwrap_or_else(|| panic!("could not intern {name}"));
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_ne_bytes()).collect();
        self.conn
            .change_property(
                PropMode::REPLACE,
                win,
                atom,
                AtomEnum::CARDINAL,
                32,
                values.len() as u32,
                &bytes,
            )
            .expect("change_property failed")
            .check()
            .expect("setting the cardinal property errored");
        self.conn.flush().expect("flush failed");
    }

    /// Delete a property; used to prove that a deleted strut is released.
    pub fn delete_property(&self, win: Window, name: &str) {
        let atom = self
            .intern_atom(name)
            .unwrap_or_else(|| panic!("could not intern {name}"));
        self.conn
            .delete_property(win, atom)
            .expect("delete_property failed")
            .check()
            .expect("deleting the property errored");
        self.conn.flush().expect("flush failed");
    }

    /// Set a WINDOW-typed property (e.g. `WM_TRANSIENT_FOR`).
    pub fn set_window_property(&self, win: Window, name: &str, value: Window) {
        let atom = self
            .intern_atom(name)
            .unwrap_or_else(|| panic!("could not intern {name}"));
        let bytes = value.to_ne_bytes();
        self.conn
            .change_property(
                PropMode::REPLACE,
                win,
                atom,
                AtomEnum::WINDOW,
                32,
                1,
                &bytes,
            )
            .expect("change_property failed")
            .check()
            .expect("setting the window property errored");
        self.conn.flush().expect("flush failed");
    }

    /// Set the window title (WM_NAME, Latin-1 — titles in tests are ASCII).
    pub fn set_title(&self, win: Window, title: &str) {
        let bytes: Vec<u8> = title.as_bytes().to_vec();
        self.conn
            .change_property(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                8,
                bytes.len() as u32,
                &bytes,
            )
            .expect("set_title failed")
            .check()
            .expect("set_title errored");
    }

    /// Map the window. With a WM running and the window not override-redirect,
    /// this triggers a MapRequest that the WM must answer.
    pub fn map_window(&self, win: Window) {
        self.conn
            .map_window(win)
            .expect("map_window failed")
            .check()
            .expect("map_window errored");
        self.conn.flush().expect("flush failed");
    }

    /// Unmap the window (e.g. to hide a dock/panel).
    pub fn unmap_window(&self, win: Window) {
        self.conn
            .unmap_window(win)
            .expect("unmap_window failed")
            .check()
            .expect("unmap_window errored");
        self.conn.flush().expect("flush failed");
    }

    /// Wait until the WM has mapped and tiled `win`; return its on-screen
    /// rect. Panics (with the last observed state) if the window never
    /// becomes viewable with a stable, non-degenerate geometry — i.e. if the
    /// WM dropped or broke it.
    pub fn wait_tiled(&self, win: Window) -> Rect {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut last: Option<Rect> = None;
        while Instant::now() < deadline {
            if let Some(rect) = self.viewable_geometry(win) {
                if last == Some(rect) {
                    return rect; // stable across two polls
                }
                last = Some(rect);
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        panic!(
            "window was never tiled: last observed {last:?} \
             (mapped: {}, geometry: {:?})",
            self.is_mapped(win),
            self.geometry(win)
        );
    }

    /// Wait until every window in `wins` is tiled and the rects tile the
    /// screen exactly (see [`tiles_screen_ok`]) and stay stable across
    /// consecutive polls; return the rects. Panics with the last observed
    /// state on timeout.
    pub fn wait_tiles(&self, wins: &[Window]) -> Vec<Rect> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut last: Option<Vec<Rect>> = None;
        while Instant::now() < deadline {
            let rects = self.geometries(wins);
            if rects.len() == wins.len()
                && rects.iter().all(|r| !r.is_degenerate())
                && last.as_deref() == Some(rects.as_slice())
                && tiles_screen_ok(&rects)
            {
                return rects;
            }
            if rects.len() == wins.len() && tiles_screen_ok(&rects) {
                last = Some(rects);
            } else {
                last = None; // geometry not settled (or not tiling) — restart
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        panic!(
            "windows never settled into an exact tiling: last observed {:?}",
            self.geometries(wins)
        );
    }

    /// Geometry of a window, but only if it is currently viewable.
    fn viewable_geometry(&self, win: Window) -> Option<Rect> {
        self.conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|attrs| attrs.map_state == MapState::VIEWABLE)
            .and_then(|_| self.geometry(win))
    }

    /// Geometries of several windows (only the viewable ones, in order).
    fn geometries(&self, wins: &[Window]) -> Vec<Rect> {
        wins.iter()
            .filter_map(|&win| self.viewable_geometry(win))
            .collect()
    }

    /// The window's current on-screen geometry.
    pub fn geometry(&self, win: Window) -> Option<Rect> {
        self.conn
            .get_geometry(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|geo| {
                Rect::new(
                    i32::from(geo.x),
                    i32::from(geo.y),
                    u32::from(geo.width),
                    u32::from(geo.height),
                )
            })
    }

    /// Whether the window is currently mapped on screen.
    pub fn is_mapped(&self, win: Window) -> bool {
        self.conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|attrs| attrs.map_state == MapState::VIEWABLE)
            .unwrap_or(false)
    }

    /// Whether the window is currently mapped on screen (same as
    /// [`Client::is_mapped`]; named for the "viewable children" queries).
    pub fn is_viewable(&self, win: Window) -> bool {
        self.is_mapped(win)
    }

    /// Direct children of the root window, as the server reports them.
    pub fn root_children(&self) -> Vec<Window> {
        self.conn
            .query_tree(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.children)
            .unwrap_or_default()
    }

    /// Viewable direct children of the root window (excluding override-redirect).
    pub fn viewable_children(&self) -> Vec<Window> {
        self.root_children()
            .into_iter()
            .filter(|&win| self.is_viewable(win) && !self.is_override_redirect(win))
            .collect()
    }

    /// Check if a window has override_redirect set.
    pub fn is_override_redirect(&self, win: Window) -> bool {
        self.conn
            .get_window_attributes(win)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|attr| attr.override_redirect)
            .unwrap_or(false)
    }

    /// Wait until at least `count` viewable children of the root window exist,
    /// and return them (sorted for stable comparisons).
    pub fn wait_viewable_children(&self, count: usize) -> Vec<Window> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let mut found = self.viewable_children();
            if found.len() >= count {
                found.sort_unstable();
                return found;
            }
            if Instant::now() >= deadline {
                panic!(
                    "expected at least {count} viewable root children, \
                     observed {}: {found:?}",
                    found.len()
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// The window's title: `WM_NAME` (type STRING), falling back to
    /// `_NET_WM_NAME` (UTF-8, fetched with the "any type" request).
    pub fn title(&self, win: Window) -> Option<String> {
        self.property_string(
            win,
            u32::from(AtomEnum::WM_NAME),
            u32::from(AtomEnum::STRING),
        )
        .or_else(|| {
            self.intern_atom("_NET_WM_NAME")
                .and_then(|atom| self.property_string(win, atom, 0))
        })
    }

    fn intern_atom(&self, name: &str) -> Option<u32> {
        self.conn
            .intern_atom(false, name.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom)
    }

    /// Intern an atom and panic with a clear message if the server refuses.
    pub fn intern(&self, name: &str) -> Option<u32> {
        self.intern_atom(name)
    }

    /// Read a string property; `type_` 0 means "any property type".
    fn property_string(&self, win: Window, property: u32, type_: u32) -> Option<String> {
        self.conn
            .get_property(false, win, property, type_, 0, 4096)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| String::from_utf8(reply.value).ok())
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }

    /// Read a property as a list of atoms (ATOM type, format 32).
    pub fn property_atom_list(&self, win: Window, property: u32) -> Vec<u32> {
        self.conn
            .get_property(false, win, property, AtomEnum::ATOM, 0, 1024)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| {
                if reply.format != 32 {
                    return Vec::new();
                }
                reply
                    .value
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|chunk| u32::from_ne_bytes(*chunk))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Read a property as a single window id (WINDOW type, format 32).
    pub fn property_window(&self, win: Window, property: u32) -> Option<u32> {
        self.conn
            .get_property(false, win, property, AtomEnum::WINDOW, 0, 4)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .filter(|reply| reply.format == 32 && reply.value.len() >= 4)
            .map(|reply| u32::from_ne_bytes(reply.value[0..4].try_into().unwrap()))
    }

    /// Read a property as a cardinal (CARDINAL type, format 32).
    pub fn property_cardinal(&self, win: Window, property: u32) -> Option<u32> {
        self.conn
            .get_property(false, win, property, AtomEnum::CARDINAL, 0, 4)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .filter(|reply| reply.format == 32 && reply.value.len() >= 4)
            .map(|reply| u32::from_ne_bytes(reply.value[0..4].try_into().unwrap()))
    }

    /// Read a UTF8_STRING property as a list of null-terminated strings.
    pub fn property_utf8_string_list(&self, win: Window, property: u32) -> Option<Vec<String>> {
        // First get the UTF8_STRING atom
        let utf8_string = self.intern("UTF8_STRING")?;
        self.conn
            .get_property(false, win, property, utf8_string, 0, 4096)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .filter(|reply| reply.format == 8)
            .map(|reply| {
                String::from_utf8_lossy(&reply.value)
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_owned())
                    .collect()
            })
    }
}
/// The modifier bit of the modifier slot that holds `keysym`.
///
/// `None` when no slot holds it, so a caller can tell "this key does not
/// exist on this layout" apart from "it exists but is not a modifier".
pub fn slot_bit_for_keysym(client: &Client, keysym: u32) -> Option<u16> {
    let keycode = keycode_for_keysym(client, keysym)?;
    let reply = match client.conn().get_modifier_mapping() {
        Ok(cookie) => cookie.reply().ok()?,
        Err(_) => return None,
    };
    let keycodes = reply.keycodes.as_slice();
    if keycodes.is_empty() {
        return None;
    }
    let per = (keycodes.len() / 8).max(1);
    let index = keycodes
        .chunks(per)
        .position(|slot| slot.contains(&keycode))?;
    Some(1u16 << index)
}

/// The X11 keysyms the keybinding tests bind (see `keysymdef.h`).
///
/// Written out instead of imported so the harness stays independent of the
/// WM's own name table: the test resolves these names through the server's
/// keyboard mapping, which is exactly what the WM is supposed to do.
pub mod sym {
    pub const SUPER_L: u32 = 0xffeb;
    pub const NUM_LOCK: u32 = 0xff7f;
    pub const CAPS_LOCK: u32 = 0xffe5;
    pub const F1: u32 = 0xffbe;
    pub const F2: u32 = 0xffbf;
    pub const RETURN: u32 = 0xff0d;
    pub const SPACE: u32 = 0x20;
    pub const SHIFT_L: u32 = 0xffe1;
    // Arrow keys (keysymdef.h)
    pub const LEFT: u32 = 0xff51;
    pub const RIGHT: u32 = 0xff53;
    pub const UP: u32 = 0xff52;
    pub const DOWN: u32 = 0xff54;
    // Latin-1 characters (keysymdef.h maps them 1:1)
    pub const Q: u32 = 0x71;
}

/// XTEST event types for a synthetic key press / key release.
pub const KEY_PRESS: u8 = x11rb::protocol::xproto::KEY_PRESS_EVENT;
pub const KEY_RELEASE: u8 = x11rb::protocol::xproto::KEY_RELEASE_EVENT;

/// XTEST event types for a synthetic button press / button release.
pub const BUTTON_PRESS: u8 = x11rb::protocol::xproto::BUTTON_PRESS_EVENT;
pub const BUTTON_RELEASE: u8 = x11rb::protocol::xproto::BUTTON_RELEASE_EVENT;

/// Move the pointer to absolute root coordinates with XTEST.
pub fn pointer_move(client: &Client, x: i16, y: i16) {
    x11rb::protocol::xtest::fake_input(
        client.conn(),
        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
        0,
        0,
        client.root,
        x,
        y,
        0,
    )
    .expect("XTEST fake_input motion")
    .check()
    .expect("XTEST fake_input motion errored");
    client.conn().flush().expect("flush after pointer motion");
}

/// Press or release a mouse button with XTEST at absolute root coordinates.
pub fn pointer_button(client: &Client, event_type: u8, button: u8, x: i16, y: i16) {
    x11rb::protocol::xtest::fake_input(client.conn(), event_type, button, 0, client.root, x, y, 0)
        .expect("XTEST fake_input button")
        .check()
        .expect("XTEST fake_input button errored");
    client.conn().flush().expect("flush after pointer button");
}

/// Move the pointer to root coordinates and click button 1.
pub fn click_at(client: &Client, x: i16, y: i16) {
    pointer_move(client, x, y);
    pointer_button(client, BUTTON_PRESS, 1, x, y);
    pointer_button(client, BUTTON_RELEASE, 1, x, y);
}

/// The modifier slot of this display that carries `Super_L`, as the config's
/// modifier name.
///
/// The tests do not assume that Super is Mod4 — Xvfb happens to map it there,
/// but the harness reads the server's modifier mapping and names whatever slot
/// really holds the key.
pub fn super_modifier(client: &Client) -> &'static str {
    let super_keycode = match keycode_for_keysym(client, sym::SUPER_L) {
        Some(keycode) => keycode,
        None => panic!("this keyboard layout has no Super_L key to bind"),
    };
    let reply = client
        .conn()
        .get_modifier_mapping()
        .expect("GetModifierMapping")
        .reply()
        .expect("GetModifierMapping reply");
    let keycodes = reply.keycodes.as_slice();
    let per = (keycodes.len() / 8).max(1);
    let slot = keycodes
        .chunks(per)
        .position(|slot| slot.contains(&super_keycode))
        .expect("Super_L is not in any modifier slot");
    match slot {
        0 => "Shift",
        1 => "Lock",
        2 => "Control",
        3 => "Mod1",
        4 => "Mod2",
        5 => "Mod3",
        6 => "Mod4",
        7 => "Mod5",
        _ => panic!("modifier slot {slot} is out of range"),
    }
}

/// The key code that produces `keysym`, per the server's own mapping.
///
/// `None` when this keyboard layout has no such key — the caller then knows the
/// scenario cannot be exercised and must fail with that reason, not with a
/// confusing side effect.
pub fn keycode_for_keysym(client: &Client, keysym: u32) -> Option<u8> {
    let setup = client.conn().setup();
    let mapping = client
        .conn()
        .get_keyboard_mapping(
            setup.min_keycode,
            u8::try_from(u16::from(setup.max_keycode) - u16::from(setup.min_keycode) + 1)
                .unwrap_or(0),
        )
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(mapping.keysyms_per_keycode.max(1));
    mapping
        .keysyms
        .chunks(per)
        .enumerate()
        .find(|(_, chunk)| chunk.contains(&keysym))
        .map(|(index, _)| setup.min_keycode.saturating_add(index as u8))
}

/// Push and release one key code, so the server generates a full key press.
pub fn tap_key(client: &Client, keycode: u8) {
    fake_input(client, KEY_PRESS, keycode);
    fake_input(client, KEY_RELEASE, keycode);
    client.conn().flush().expect("flush after key press");
}

/// Push a whole key combination: modifiers first, then the key, then release in
/// reverse order — the order a real hand produces them in.
pub fn tap_keys(client: &Client, keycodes: &[u8]) {
    for keycode in keycodes {
        fake_input(client, KEY_PRESS, *keycode);
    }
    for keycode in keycodes.iter().rev() {
        fake_input(client, KEY_RELEASE, *keycode);
    }
    client.conn().flush().expect("flush after key combination");
}

/// Simulate a mouse click (button press + release) on a specific window.
/// Uses XTEST to move the pointer to the window's center and click button 1
/// (left). Returns the root coordinates that were clicked, so a test can
/// verify the event the application receives is the original one.
pub fn click_on_window(client: &Client, win: Window) -> (i16, i16) {
    // Get window geometry to find center
    let geom = client
        .conn()
        .get_geometry(win)
        .expect("get_geometry failed")
        .reply()
        .expect("get_geometry reply failed");
    let center_x = geom.x + (geom.width as i16) / 2;
    let center_y = geom.y + (geom.height as i16) / 2;

    // Move pointer to window center (relative to root)
    x11rb::protocol::xtest::fake_input(
        client.conn(),
        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
        0,
        0,
        client.root,
        center_x,
        center_y,
        0,
    )
    .expect("XTEST fake_input motion")
    .check()
    .expect("XTEST fake_input motion errored");

    // Button press (button 1 = left click)
    x11rb::protocol::xtest::fake_input(
        client.conn(),
        BUTTON_PRESS,
        1, // button 1
        0,
        client.root,
        center_x,
        center_y,
        0,
    )
    .expect("XTEST fake_input button press")
    .check()
    .expect("XTEST fake_input button press errored");

    // Button release
    x11rb::protocol::xtest::fake_input(
        client.conn(),
        BUTTON_RELEASE,
        1, // button 1
        0,
        client.root,
        center_x,
        center_y,
        0,
    )
    .expect("XTEST fake_input button release")
    .check()
    .expect("XTEST fake_input button release errored");

    client.conn().flush().expect("flush after click");
    (center_x, center_y)
}

fn fake_input(client: &Client, event_type: u8, keycode: u8) {
    x11rb::protocol::xtest::fake_input(
        client.conn(),
        event_type,
        keycode,
        0, // CurrentTime: as soon as possible
        0, // root window: not used for key events
        0,
        0,
        0,
    )
    .expect("XTEST fake_input")
    .check()
    .expect("XTEST fake_input errored");
}

impl Client {
    /// Current pointer position in root coordinates, straight from the server.
    pub fn pointer_position(&self) -> Option<(i16, i16)> {
        self.conn
            .query_pointer(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| (reply.root_x, reply.root_y))
    }

    /// The window that currently holds the input focus, as the server reports
    /// it (`None` when the focus is on the root window / `PointerRoot`).
    pub fn get_input_focus(&self) -> Option<Window> {
        self.conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus)
            .filter(|window| *window != 0 && *window != self.root)
    }

    /// The XKB locked modifier state of the core keyboard.
    ///
    /// This is how a test proves that Num Lock / Caps Lock really is on before
    /// it asserts that a keybinding still works with them: a test that merely
    /// toggles a lock key and never checks would pass even if the lock never
    /// engaged.
    pub fn locked_modifiers(&self) -> u16 {
        match x11rb::protocol::xkb::get_state(
            self.conn(),
            u16::from(x11rb::protocol::xkb::ID::USE_CORE_KBD),
        ) {
            Ok(cookie) => cookie
                .reply()
                .map(|reply| u16::from(reply.locked_mods))
                .unwrap_or(0),
            Err(_) => 0,
        }
    }

    /// The modifier bit Num Lock occupies on this display (0 when it has none).
    pub fn num_lock_bit(&self) -> u16 {
        slot_bit_for_keysym(self, sym::NUM_LOCK).unwrap_or(0)
    }

    /// The modifier bit Caps Lock occupies on this display (0 when it has none).
    pub fn caps_lock_bit(&self) -> u16 {
        slot_bit_for_keysym(self, sym::CAPS_LOCK).unwrap_or(2)
    }

    /// Turn Num Lock on or off (it *toggles*, so this only acts when needed).
    ///
    /// Returns the modifier bits the server confirms as locked afterwards.
    pub fn set_num_lock(&self, on: bool) -> u16 {
        let keycode = keycode_for_keysym(self, sym::NUM_LOCK)
            .expect("this keyboard layout has no Num_Lock key");
        self.toggle_lock_until(keycode, self.num_lock_bit(), on)
    }

    /// Turn Caps Lock on or off. Same contract as [`Self::set_num_lock`].
    pub fn set_caps_lock(&self, on: bool) -> u16 {
        let keycode = keycode_for_keysym(self, sym::CAPS_LOCK)
            .expect("this keyboard layout has no Caps_Lock key");
        self.toggle_lock_until(keycode, self.caps_lock_bit(), on)
    }

    /// Press the lock key until `bit` reaches the wanted state.
    fn toggle_lock_until(&self, keycode: u8, bit: u16, on: bool) -> u16 {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let locked = self.locked_modifiers();
            if (locked & bit == bit) == on {
                return locked;
            }
            assert!(
                Instant::now() < deadline,
                "lock key {keycode} never reached the wanted state"
            );
            tap_key(self, keycode);
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Destroy the window (the WM must clean it up without dying).
    pub fn destroy(&self, win: Window) {
        self.conn
            .destroy_window(win)
            .expect("destroy_window failed");
        self.conn.flush().expect("flush failed");
    }

    /// Ask the server to configure the window. With a WM running, this
    /// produces a ConfigureRequest that the WM must fulfil (the WM's
    /// unmanaged-window branch satisfies it exactly as requested).
    pub fn configure(&self, win: Window, x: i32, y: i32, width: u32, height: u32) {
        use x11rb::protocol::xproto::ConfigureWindowAux;
        let aux = ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(width)
            .height(height);
        self.conn
            .configure_window(win, &aux)
            .expect("configure_window failed");
        self.conn.flush().expect("flush failed");
    }

    /// Wait until `win`'s geometry matches the expected rect (polling, since
    /// the WM answers ConfigureRequests asynchronously).
    pub fn wait_geometry(&self, win: Window, expected: Rect) -> bool {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if self.geometry(win) == Some(expected) {
                return true;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        false
    }

    /// Wait until the geometry of every `(window, rect)` pair is exactly the
    /// expected one. Panics with the last observed geometry on timeout.
    pub fn wait_rects(&self, expected: &[(Window, Rect)]) {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let actual: Vec<Option<Rect>> = expected
                .iter()
                .map(|(window, _)| self.geometry(*window))
                .collect();
            if actual
                .iter()
                .zip(expected)
                .all(|(actual, (_, expected))| actual == &Some(*expected))
            {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "windows never reached the expected geometry: expected {expected:?}, observed {actual:?}"
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Wait until the server reports `expected` as the input focus.
    pub fn wait_focus(&self, expected: Window) {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if self.get_input_focus() == Some(expected) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "input focus never reached window {expected}; it is on {:?}",
                    self.get_input_focus()
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Create a window that tracks button press events.
    /// Returns the window ID. The caller must select BUTTON_PRESS event mask
    /// and map the window. After a click, call `wait_for_button_press`
    /// to verify the event was delivered.
    pub fn create_click_tracker(&self, title: &str) -> Window {
        let win = self.create_window(title, false);
        // Select ButtonPress and ButtonRelease events
        self.change_event_mask(win, EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE);
        win
    }

    /// Wait for a ButtonPress event on the given window.
    /// Returns true if received within timeout.
    /// Only a ButtonPress counts as success - ButtonRelease is not sufficient.
    pub fn wait_for_button_press(&self, win: Window, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            // Try to read the next event without blocking
            if let Ok(Some(event)) = self.conn.poll_for_event() {
                match event {
                    Event::ButtonPress(press) if press.event == win => {
                        return true;
                    }
                    _ => {
                        // Ignore other events (including ButtonRelease)
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        false
    }

    /// Collect all ButtonPress/ButtonRelease events on this connection until
    /// the queue stays quiet for two polls after the first complete click.
    ///
    /// Returns events for *every* window (the caller filters by `event`), so a
    /// test can prove that a focused window received no press, that the click
    /// target received exactly one press and one release, and that no event was
    /// duplicated or lost. A release alone is never treated as a click.
    pub fn wait_for_button_events(
        &self,
        timeout: Duration,
    ) -> (
        Vec<x11rb::protocol::xproto::ButtonPressEvent>,
        Vec<x11rb::protocol::xproto::ButtonReleaseEvent>,
    ) {
        let deadline = Instant::now() + timeout;
        let mut presses = Vec::new();
        let mut releases = Vec::new();
        let mut quiet_polls = 0u8;
        while Instant::now() < deadline {
            let mut received = false;
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                match event {
                    Event::ButtonPress(press) => {
                        presses.push(press);
                        received = true;
                    }
                    Event::ButtonRelease(release) => {
                        releases.push(release);
                        received = true;
                    }
                    _ => {}
                }
            }
            if !presses.is_empty() && !releases.is_empty() {
                if received {
                    quiet_polls = 0;
                } else {
                    quiet_polls += 1;
                    if quiet_polls >= 2 {
                        break;
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        (presses, releases)
    }
}

/// Parse the persisted state file, if it exists and is valid JSON.
pub fn read_state_json(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Wait until the state file satisfies `predicate`; returns the matching JSON.
///
/// Uses the same deadline/poll policy as every other wait in the harness, so
/// a test never depends on a fixed sleep after an asynchronous write.
pub fn wait_state(
    path: &Path,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(value) = read_state_json(path)
            && predicate(&value)
        {
            return value;
        }
        if Instant::now() >= deadline {
            panic!(
                "state file {} did not reach the expected content in time; last content: {:?}",
                path.display(),
                std::fs::read_to_string(path).ok()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

// ---------------------------------------------------------------------------
// Tiling assertions shared by the scenarios
// ---------------------------------------------------------------------------

/// Whether a set of rects tiles the screen exactly: pairwise disjoint, fully
/// inside the screen, no degenerate rects, and total area equal to the screen
/// area. (Disjoint + inside + full area ⟹ exact tiling.)
pub fn tiles_screen_ok(rects: &[Rect]) -> bool {
    let screen = Rect::new(0, 0, SCREEN_W, SCREEN_H);
    let total: u64 = rects.iter().map(Rect::area).sum();
    total == screen.area() && rects.iter().all(|r| rect_inside(r, &screen)) && no_overlaps(rects)
}

/// Assert with detailed messages that `rects` tile the screen exactly.
pub fn assert_tiles_screen(rects: &[Rect]) {
    assert!(
        tiles_screen_ok(rects),
        "rects do not tile the screen exactly: {rects:?}"
    );
}

fn rect_inside(r: &Rect, screen: &Rect) -> bool {
    !r.is_degenerate()
        && r.x >= screen.x
        && r.y >= screen.y
        && r.right_edge() <= screen.right_edge()
        && r.bottom_edge() <= screen.bottom_edge()
}

fn no_overlaps(rects: &[Rect]) -> bool {
    rects
        .iter()
        .enumerate()
        .all(|(i, a)| rects[i + 1..].iter().all(|b| !intersects(a, b)))
}

/// Pairwise rectangle overlap test (exclusive edges).
pub fn intersects(a: &Rect, b: &Rect) -> bool {
    a.x < b.x + b.width as i32
        && b.x < a.x + a.width as i32
        && a.y < b.y + b.height as i32
        && b.y < a.y + a.height as i32
}

// ---------------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------------

/// Everything a scenario needs: Xvfb, the WM, and a test client.
///
/// Field order matters for teardown: the WM dies before Xvfb.
pub struct Env {
    pub wm: Wm,
    pub xvfb: Xvfb,
    pub client: Client,
}

/// Start Xvfb + WM + client under the platform policy: `None` **only** on
/// platforms where X11 is unsupported; everywhere else a broken environment
/// panics with the exact cause (binary missing, spawn failure, hung Xvfb,
/// unreachable display, client connection refused, …).
pub fn setup() -> Option<Env> {
    apply_policy(setup_env())
}

/// Start Xvfb + WM + client, reporting the exact failure.
pub fn setup_env() -> Result<Env, SetupError> {
    let xvfb = Xvfb::try_start()?;
    let wm = Wm::start(&xvfb);
    let client = Client::try_connect(&xvfb)?;
    Ok(Env { wm, xvfb, client })
}
