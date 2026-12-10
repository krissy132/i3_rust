//! Shared integration-test harness for the X11 scenarios.
//!
//! Every test that needs a display funnels through [`setup`]:
//!
//! - [`setup`] starts Xvfb + the WM and hands back an [`Env`] (Xvfb, WM, test
//!   client). If Xvfb is not available — the Windows dev box has no X server —
//!   it returns `None`; callers print [`SKIP_MSG`] and return (tolerant skip,
//!   per the project testing rules).
//! - [`Xvfb`] and [`Wm`] kill their child processes on drop, so even a
//!   panicking test leaves no orphans behind.
//! - [`Client`] wraps an x11rb connection with the helpers the scenarios need:
//!   create/map windows, wait until the WM has tiled one, read geometry.
//!
//! Xvfb is started with `-displayfd`, which prints the chosen display number
//! to its stderr — no port/display guessing, no collisions with a running X.

#![allow(dead_code)]

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, MapState, PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use i3neu_wm_core::Rect;

/// Printed by every X11 test that had to skip because Xvfb is unavailable.
pub const SKIP_MSG: &str = "übersprungen: Xvfb fehlt";

/// The virtual screen every test runs against. 1280x720 matches the scenario
/// the acceptance criteria describe (three windows: left half, right half
/// split into top/bottom).
pub const SCREEN_W: u32 = 1280;
pub const SCREEN_H: u32 = 720;

/// How long to wait for Xvfb / WM startup and for tiling to settle.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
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
    std::fs::write(&path, "[terminal]\ncommand = \"xterm\"\n").expect("write hermetic test config");
    path
}

// ---------------------------------------------------------------------------
// Xvfb
// ---------------------------------------------------------------------------

/// A running Xvfb on its own display number.
pub struct Xvfb {
    child: Child,
    pub display: u32,
}

impl Xvfb {
    /// Start Xvfb on a free display and wait until it binds its socket.
    ///
    /// Returns `None` — instead of panicking — when Xvfb is not installed or
    /// refuses to bind a socket (e.g. a WSL `/tmp/.X11-unix` without the
    /// sticky bit). Callers treat `None` as "skip this test".
    pub fn start() -> Option<Xvfb> {
        let mut child = Command::new("Xvfb")
            .args(["-displayfd", "2"])
            .args(["-screen", "0", &format!("{SCREEN_W}x{SCREEN_H}x24")])
            .arg("-nolisten")
            .arg("tcp")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?; // Xvfb not installed → skip.

        // `-displayfd` writes the chosen display number as a line on stderr.
        // Some environments (WSL with an X server already on :0) prepend
        // socket-listener warnings, so scan for the first line that parses
        // as the number instead of assuming it comes first.
        // (`ChildStderr` is not `BufRead` itself, so read through a wrapper.)
        let stderr = child.stderr.take()?;
        let mut stderr = std::io::BufReader::new(stderr);
        let mut line = String::new();
        let display: u32 = loop {
            line.clear();
            if stderr.read_line(&mut line).ok()? == 0 {
                return None; // EOF without a display number
            }
            if let Ok(number) = line.trim().parse() {
                break number;
            }
            // Xvfb died during startup: stop waiting early.
            if child.try_wait().ok().flatten().is_some() {
                return None;
            }
        };

        // The server binds /tmp/.X11-unix/X<display>. Poll for the socket;
        // a bind failure (permissions, sticky bit) never produces it, so we
        // give up after STARTUP_TIMEOUT and let the caller skip.
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if socket.exists() {
                return Some(Xvfb { child, display });
            }
            // Xvfb died during startup (bind failure) — stop waiting early.
            if child.try_wait().ok().flatten().is_some() {
                return None;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        None
    }

    /// The display as `":N"`, for `--display` and for client connections.
    pub fn display_str(&self) -> String {
        format!(":{}", self.display)
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
    pub fn start_with(xvfb: &Xvfb, config: Option<&Path>) -> Wm {
        Wm::start_with_env(xvfb, config, &[])
    }

    /// Like [`Wm::start_with`], but with extra environment variables set on
    /// the WM process — used for test hooks such as the injected-panic hook.
    pub fn start_with_env(xvfb: &Xvfb, config: Option<&Path>, extra_env: &[(&str, &str)]) -> Wm {
        let socket = unique("ipc");
        let stderr_path = unique("wm-stderr");
        let mut cmd = wm_command(xvfb, &socket, config);
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                std::fs::File::create(&stderr_path).expect("create stderr capture file"),
            ))
            .spawn()
            .expect("failed to spawn the WM binary");
        let mut wm = Wm {
            child,
            socket,
            config_path: config.map(Path::to_path_buf),
            stderr_path,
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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

    /// Everything the WM has written to stderr so far (startup diagnostics,
    /// fallback warnings, injected-panic messages).
    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for Wm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The `i3neu run` command line for the WM. Shared by [`Wm::start_with`] and
/// by tests that expect startup itself to fail (single-instance check).
pub fn wm_command(xvfb: &Xvfb, socket: &Path, config: Option<&Path>) -> Command {
    let mut cmd = Command::new(wm_bin());
    cmd.arg("run")
        .arg("--display")
        .arg(xvfb.display_str())
        .arg("--socket")
        .arg(socket);
    if let Some(config) = config {
        cmd.arg("--config").arg(config);
    }
    cmd
}

/// Wait until `child` exits; return its status. `None` on timeout — the
/// caller then decides whether that is a failure (and kills the child).
pub fn wait_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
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
// The test client
// ---------------------------------------------------------------------------

/// An x11rb connection to the harness display, plus the helpers the scenarios
/// need. Tests that need a second connection (e.g. a client that acts before
/// the WM exists) simply call [`Client::connect`] again.
pub struct Client {
    conn: RustConnection,
    pub root: Window,
    depth: u8,
    visual: u32,
}

impl Client {
    pub fn connect(xvfb: &Xvfb) -> Client {
        let (conn, screen) = RustConnection::connect(Some(&xvfb.display_str()))
            .expect("test client could not connect to Xvfb");
        // Copy the (Copy) screen fields out before moving `conn` into the Client.
        let (root, depth, visual) = {
            let info = &conn.setup().roots[screen];
            (info.root, info.root_depth, info.root_visual)
        };
        Client {
            conn,
            root,
            depth,
            visual,
        }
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

/// Start Xvfb + WM + client, or return `None` when Xvfb is unavailable
/// (callers then print [`SKIP_MSG`] and return).
pub fn setup() -> Option<Env> {
    let xvfb = Xvfb::start()?;
    let wm = Wm::start(&xvfb);
    let client = Client::connect(&xvfb);
    Some(Env { wm, xvfb, client })
}
