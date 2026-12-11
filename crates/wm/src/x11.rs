//! X11 backend: connects to the display server, watches the root window for
//! map/unmap/property events, and drives [`crate::session::Session`].
//!
//! This module is the *only* place in the workspace that touches `x11rb`.
//! Robustness rules (see `AGENTS.md`):
//!
//! - the loop never panics — every event is processed inside `catch_unwind`,
//!   so a panicking event handler aborts that one event, not the loop,
//! - X11 `BadWindow` errors are tolerated (normal when a window dies while we
//!   still hold its id); other errors are logged, not fatal,
//! - transport-level connection loss ends the loop with a clear error — the
//!   supervisor in `main.rs` decides what happens next.
//!
//! The crate must compile on Windows, so the module builds everywhere;
//! [`X11Backend::connect`] fails there with a clear message instead of
//! pretending to work.

use std::panic;
use std::sync::{Arc, Mutex, MutexGuard};

use i3neu_wm_core::Rect;
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ReplyError};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureRequestEvent,
    ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, MapRequestEvent, PropMode, Property,
    PropertyNotifyEvent, StackMode, Window,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::X11Error;

use crate::session::Session;

/// `WM_DELETE_WINDOW` protocol atom name (close request from a client).
const WM_DELETE_WINDOW_NAME: &str = "WM_DELETE_WINDOW";

/// Root-window property holding the PID of the running `i3neu` instance.
///
/// A second WM start reads it to detect an already-running instance and exits
/// with a clean error instead of fighting over the layout. If the recorded PID
/// is no longer alive (crash, kill -9), the property is considered stale and
/// the display is claimed by the new instance.
const WM_PID_ATOM_NAME: &str = "_I3NEU_WM_PID";

/// Test hook: setting `I3NEU_TEST_PANIC_AFTER_EVENTS=<n>` makes the event loop
/// panic — inside its own panic supervisor — right after processing event *n*.
/// Integration tests use this to prove the loop keeps processing subsequent
/// events after a handler panic.
///
/// This is compiled **only** with the `test-hooks` cargo feature (enabled via
/// the package's dev-dependency on itself, i.e. for test builds only) — it is
/// absent from every production and release build.
#[cfg(feature = "test-hooks")]
const PANIC_HOOK_ENV_VAR: &str = "I3NEU_TEST_PANIC_AFTER_EVENTS";

/// Is the process with this PID still running?
///
/// On Linux, `/proc/<pid>` is the source of truth: it disappears the moment
/// the process dies, which covers both crashes and `kill -9`. On other Unix
/// systems there is no portable, dependency-free liveness probe, so a recorded
/// PID is conservatively assumed *alive*: refusing a second WM is recoverable
/// (the user can remove the stale property by hand), while two WMs tiling one
/// screen is not.
#[cfg(target_os = "linux")]
fn pid_alive(pid: u32) -> bool {
    std::path::Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(target_os = "linux"))]
fn pid_alive(_pid: u32) -> bool {
    true
}

/// Atoms resolved once at startup; `0` means "not available", which degrades
/// features (no UTF-8 titles, no close detection) instead of failing.
#[derive(Debug, Clone, Copy)]
struct Atoms {
    wm_name: u32,
    net_wm_name: u32,
    wm_protocols: u32,
    delete_window: u32,
}

/// Why the backend could not run.
#[derive(Debug, thiserror::Error)]
pub enum X11BackendError {
    /// Connecting to the display server failed.
    #[error("failed to connect to the X server: {0}")]
    Connect(#[source] ConnectError),
    /// The server handshake reported a screen index it has no data for.
    #[error("X server reported screen {screen} but has {root_count} screens")]
    InvalidScreen { screen: usize, root_count: usize },
    /// The event stream failed at the transport level.
    #[error("X11 event stream failed: {0}")]
    Stream(#[source] x11rb::errors::ConnectionError),
    /// Another WM instance is already running on this display.
    #[error("another i3neu window manager (PID {pid}) is already running on this display")]
    AlreadyRunning { pid: u32 },
    /// The single-instance bookkeeping on the root window failed. Without it
    /// we cannot guarantee that only one WM tiles the screen, so startup stops.
    #[error("failed to manage the single-instance property on the root window: {0}")]
    SingleInstanceProperty(String),
}

/// The X11 side of the window manager: connection, session, and atom cache.
///
/// The session lives in an [`Arc<Mutex<Session>>`] so the IPC server thread can
/// read it while the event loop mutates it (see [`Self::session_handle`]).
pub struct X11Backend {
    conn: RustConnection,
    session: Arc<Mutex<Session>>,
    root: Window,
    atoms: Atoms,
    default_colormap: x11rb::protocol::xproto::Colormap,
}

impl X11Backend {
    /// Connect to the X server and prepare the root window.
    ///
    /// Reads `$DISPLAY` when `dpy_name` is `None`.
    pub fn connect(dpy_name: Option<&str>) -> Result<Self, X11BackendError> {
        let (conn, screen) = RustConnection::connect(dpy_name).map_err(X11BackendError::Connect)?;

        let setup = conn.setup();
        let screen_info = setup
            .roots
            .get(screen)
            .ok_or(X11BackendError::InvalidScreen {
                screen,
                root_count: setup.roots.len(),
            })?;
        let screen_rect = Rect::new(
            0,
            0,
            u32::from(screen_info.width_in_pixels),
            u32::from(screen_info.height_in_pixels),
        );
        let root = screen_info.root;

        let default_colormap = screen_info.default_colormap;
        let mut backend = Self {
            conn,
            session: Arc::new(Mutex::new(Session::new(screen_rect))),
            root,
            atoms: Atoms {
                // Core atoms need no interning; these two do.
                wm_name: AtomEnum::WM_NAME.into(),
                net_wm_name: 0,
                wm_protocols: 0,
                delete_window: 0,
            },
            default_colormap,
        };
        backend.resolve_atoms();

        // Set a solid dark background on the root window so the screen isn't
        // the default X11 stipple pattern. #1e1e2e (RGB 30,30,46) — a dark
        // blue-grey that looks clean and modern.
        backend.set_root_background();

        tracing::debug!(?screen_rect, root, "connected to X server");
        Ok(backend)
    }

    /// Set a solid background color on the root window.
    ///
    /// Uses the default colormap to allocate #1e1e2e (dark blue-grey).
    /// If allocation fails, falls back to black (pixel 0).
    fn set_root_background(&mut self) {
        const BG_COLOR_NAME: &str = "#1e1e2e";

        let pixel = self
            .conn
            .alloc_named_color(self.default_colormap, BG_COLOR_NAME.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.pixel)
            .unwrap_or(0); // Fallback to black (pixel 0)

        let aux = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().background_pixel(pixel);
        let _ = self.conn.change_window_attributes(self.root, &aux);
        // Ignore errors — background is cosmetic, not critical.
    }

    /// Handle to the shared session, for the IPC server to report on.
    pub fn session_handle(&self) -> Arc<Mutex<Session>> {
        Arc::clone(&self.session)
    }

    /// Lock the shared session, recovering from a poisoned lock.
    ///
    /// A panic elsewhere must never wedge the event loop; the session data is
    /// plain and stays usable after a panic (no partially applied invariant is
    /// assumed — the next full layout pass re-derives everything).
    fn sess(&self) -> MutexGuard<'_, Session> {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Claim this display as the single running WM instance.
    ///
    /// Records our PID in the root-window property [`WM_PID_ATOM_NAME`]. If
    /// that property already names a *live* process, another WM is running and
    /// we return [`X11BackendError::AlreadyRunning`] instead of fighting over
    /// the layout; a stale PID (previous instance crashed or was killed) is
    /// replaced.
    ///
    /// Call this before starting the IPC server so a second instance fails
    /// before it can touch the first one's socket.
    ///
    /// Limitation: reading and writing are two round-trips, so two
    /// *simultaneous* starts could both claim the display. Sequential starts
    /// (the normal case, and the one the test suite exercises) are always
    /// detected.
    pub fn claim_instance(&self) -> Result<(), X11BackendError> {
        let atom = self
            .conn
            .intern_atom(false, WM_PID_ATOM_NAME.as_bytes())
            .map_err(|err| X11BackendError::SingleInstanceProperty(err.to_string()))?
            .reply()
            .map_err(|err| X11BackendError::SingleInstanceProperty(err.to_string()))?
            .atom;

        if let Some(pid) = self.read_recorded_pid(atom) {
            if pid == std::process::id() {
                // Already ours (e.g. a retry within one process).
                return Ok(());
            }
            if pid_alive(pid) {
                return Err(X11BackendError::AlreadyRunning { pid });
            }
            tracing::debug!(pid, "taking over from a dead WM instance");
        }

        let pid = std::process::id().to_string();
        self.conn
            .change_property(
                PropMode::REPLACE,
                self.root,
                atom,
                AtomEnum::STRING,
                8,
                pid.len() as u32,
                pid.as_bytes(),
            )
            .map_err(|err| X11BackendError::SingleInstanceProperty(err.to_string()))?
            .check()
            .map_err(|err| X11BackendError::SingleInstanceProperty(err.to_string()))?;
        tracing::debug!(pid = std::process::id(), "claimed the display");
        Ok(())
    }

    /// Read the PID recorded by a previous WM instance, if any and parseable.
    fn read_recorded_pid(&self, atom: u32) -> Option<u32> {
        let reply = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::STRING, 0, 32)
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 8 || reply.value.len() > 32 {
            return None;
        }
        std::str::from_utf8(&reply.value).ok()?.trim().parse().ok()
    }

    /// Resolve the atoms that are not part of core X11. A failure here only
    /// degrades features; it is never fatal.
    fn resolve_atoms(&mut self) {
        self.atoms.net_wm_name = self.intern_atom("_NET_WM_NAME", true);
        self.atoms.wm_protocols = self.intern_atom("WM_PROTOCOLS", true);
        self.atoms.delete_window = self.intern_atom(WM_DELETE_WINDOW_NAME, false);
    }

    fn intern_atom(&self, name: &str, only_if_exists: bool) -> u32 {
        self.conn
            .intern_atom(only_if_exists, name.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom)
            .unwrap_or(0)
    }

    /// Subscribe to events on the root window.
    ///
    /// `SUBSTRUCTURE_REDIRECT` is mandatory: without it the server never sends
    /// `MapRequest` or `ConfigureRequest` to us, and we cannot manage anything.
    /// It also acts as the "a window manager is running on this screen"
    /// declaration the server enforces — a second WM start therefore fails at
    /// the server level, on top of our own [`Self::claim_instance`] check.
    ///
    /// The request is sent with `.check()` rather than dropped: `VoidCookie`
    /// discards protocol errors (e.g. `BadAccess` when another WM already
    /// redirects this screen), and `.check()` turns them into a visible
    /// [`ReplyError`] instead of a silently unsubscribed WM.
    pub fn subscribe(&self) -> Result<(), ReplyError> {
        let mask = EventMask::STRUCTURE_NOTIFY
            | EventMask::SUBSTRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE
            | EventMask::SUBSTRUCTURE_REDIRECT;
        self.conn
            .change_window_attributes(
                self.root,
                &ChangeWindowAttributesAux::default().event_mask(mask),
            )?
            .check()
    }

    /// Run the event loop until the connection dies or the process is killed.
    pub fn run(&mut self) -> Result<(), X11BackendError> {
        loop {
            match self.conn.wait_for_event() {
                Ok(event) => self.handle_event_safely(&event),
                Err(err) => {
                    // Transport-level failure (connection closed, I/O error):
                    // nothing sensible is left to do — report and stop.
                    tracing::error!(%err, "X11 event stream ended");
                    return Err(X11BackendError::Stream(err));
                }
            }
        }
    }

    /// Process one event, isolating panics so a single bad event cannot kill
    /// the loop. The test-hook panic (if due) fires inside the same guard, so
    /// the loop demonstrably survives it.
    ///
    /// Ends with an explicit `flush()`: x11rb buffers requests in its write
    /// buffer, and `wait_for_event()` does **not** flush it before blocking
    /// (only reply-awaiting calls do). Without this flush, every layout
    /// request the handler just issued (`configure_window`, `map_window`,
    /// `set_input_focus`) would sit in the buffer until some later call
    /// happens to wait for a reply - windows would stay unmapped or stuck at
    /// their 1x1 creation size.
    fn handle_event_safely(&mut self, event: &Event) {
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            self.handle_event(event);
            self.panic_hook_after_event();
        }));
        if result.is_err() {
            tracing::error!("event handler panicked; continuing with the next event");
        }
        // A flush failure is a transport-level problem; the next
        // `wait_for_event()` will report it and end the loop. Until then we
        // keep serving events, so just log.
        if let Err(err) = self.conn.flush() {
            tracing::error!(%err, "failed to flush X11 requests to the server");
        }
    }

    /// Test hook: panic after the *n*-th successfully processed event, when
    /// `I3NEU_TEST_PANIC_AFTER_EVENTS=n` is set (test builds only — see
    /// [`PANIC_HOOK_ENV_VAR`]).
    #[cfg(feature = "test-hooks")]
    fn panic_hook_after_event(&self) {
        static EVENTS_PROCESSED: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let Ok(after) = std::env::var(PANIC_HOOK_ENV_VAR) else {
            return;
        };
        let Ok(after) = after.trim().parse::<u64>() else {
            return;
        };
        let processed = EVENTS_PROCESSED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if processed + 1 == after {
            panic!("{PANIC_HOOK_ENV_VAR}: injected panic after event {after}");
        }
    }

    /// Production builds: no hook, no environment lookup, no overhead.
    #[cfg(not(feature = "test-hooks"))]
    fn panic_hook_after_event(&self) {}

    fn handle_event(&mut self, event: &Event) {
        match event {
            Event::MapRequest(req) => self.on_map_request(req),
            Event::UnmapNotify(notify) => self.on_unmap_notify(notify.window),
            Event::DestroyNotify(notify) => self.on_destroy(notify.window),
            Event::PropertyNotify(notify) => self.on_property_notify(notify),
            Event::ClientMessage(msg) => self.on_client_message(msg),
            Event::ConfigureRequest(req) => self.on_configure_request(req),
            Event::Error(err) => self.on_x11_error(err),
            // Exposures, focus changes, key presses (later phases) and
            // anything else are deliberately ignored for now.
            _ => {}
        }
    }

    /// A new window wants to be mapped: adopt it, read its title, tile it and
    /// map it.
    fn on_map_request(&mut self, req: &MapRequestEvent) {
        // Only top-level windows (children of the root) are managed;
        // override-redirect windows never send MapRequest anyway.
        if req.parent != self.root {
            return;
        }
        let title = self.window_title(req.window).unwrap_or_default();
        let managed = {
            let mut session = self.sess();
            session.manage(req.window, title)
        };
        match managed {
            Ok(()) => {
                self.apply_layout();
                let _ = self.conn.map_window(req.window);
                tracing::debug!(window = req.window, "window managed");
            }
            Err(err) => {
                // Duplicate MapRequest or similar: log and keep running.
                tracing::warn!(window = req.window, %err, "could not manage window");
            }
        }
    }

    /// A window was unmapped: drop it from the session and re-tile.
    fn on_unmap_notify(&mut self, window: Window) {
        self.unmanage(window);
    }

    /// A window was destroyed. A destroy always unmaps first, but never rely
    /// on seeing that event — cleanup is idempotent, so just run it.
    fn on_destroy(&mut self, window: Window) {
        self.unmanage(window);
    }

    /// A title changed: refresh the cached title for the session.
    fn on_property_notify(&mut self, notify: &PropertyNotifyEvent) {
        if notify.state != Property::NEW_VALUE {
            return;
        }
        if notify.atom != self.atoms.wm_name && notify.atom != self.atoms.net_wm_name {
            return;
        }
        if !self.sess().is_managed(notify.window) {
            return;
        }
        if let Some(title) = self.window_title(notify.window) {
            self.sess().set_title(notify.window, title);
        }
    }

    /// Client messages: for now only `WM_DELETE_WINDOW` matters — the user
    /// wants to close the window, so we unmanage it.
    fn on_client_message(&mut self, msg: &ClientMessageEvent) {
        if msg.format != 32 || msg.type_ != self.atoms.wm_protocols {
            return;
        }
        if msg.data.as_data32()[0] == self.atoms.delete_window {
            self.unmanage(msg.window);
        }
    }

    /// A client asks the WM to configure one of its windows.
    ///
    /// ICCCM rule: the WM must satisfy *every* ConfigureRequest — ignoring one
    /// leaves the requesting client hanging (it waits for the ConfigureNotify).
    /// For managed windows the tiling layout is authoritative, so the request
    /// is satisfied with the window's current tile rect; for unmanaged windows
    /// it is satisfied exactly as requested.
    fn on_configure_request(&mut self, req: &ConfigureRequestEvent) {
        let window = req.window;

        // Managed windows: the tiling layout is authoritative, so satisfy the
        // request with the window's current tile rect. (`rect` returns `None`
        // for unmanaged windows, so one lookup covers both cases.)
        if let Some(rect) = self.sess().rect(window) {
            let aux = ConfigureWindowAux::new()
                .x(rect.x)
                .y(rect.y)
                .width(rect.width)
                .height(rect.height);
            let _ = self.conn.configure_window(window, &aux);
            return;
        }

        // Unmanaged (or already gone): satisfy the request exactly as asked.
        // The library helper honours only the fields the client set in the
        // value mask and performs the correct protocol conversions for each.
        let aux = ConfigureWindowAux::from_configure_request(req);
        let _ = self.conn.configure_window(window, &aux);
    }

    /// X11 errors (e.g. `BadWindow` for a window destroyed mid-request) are
    /// expected noise; log them and keep going.
    fn on_x11_error(&mut self, err: &X11Error) {
        if err.error_kind == ErrorKind::Window {
            tracing::debug!(?err, "tolerated X11 window error");
        } else {
            tracing::warn!(?err, "unexpected X11 error");
        }
    }

    fn unmanage(&mut self, window: Window) {
        // Copy the result out of the lock before re-tiling: `apply_layout` needs
        // `&mut self`, which the guard would otherwise still borrow.
        let result = self.sess().unmanage(window);
        match result {
            Ok(()) => self.apply_layout(),
            Err(err) => {
                // Unknown window: already gone from our view. Nothing to do.
                tracing::debug!(window, %err, "unmanage for unknown window");
            }
        }
    }

    /// Read a window title: prefer `_NET_WM_NAME` (UTF-8), fall back to
    /// `WM_NAME` (Latin-1).
    fn window_title(&self, window: Window) -> Option<String> {
        self.title_atom(self.atoms.net_wm_name, window)
            .or_else(|| self.title_atom(self.atoms.wm_name, window))
    }

    fn title_atom(&self, atom: u32, window: Window) -> Option<String> {
        if atom == 0 {
            return None;
        }
        self.conn
            .get_property(false, window, atom, AtomEnum::STRING, 0, 4096)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| String::from_utf8(reply.value).ok())
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    /// Push the session layout to the X server and focus the focused window.
    fn apply_layout(&mut self) {
        // Copy the data out under a single lock, then apply it without holding
        // the lock: the configure_window calls are X11 round-trips and must not
        // block the IPC reader.
        let (focused, layout) = {
            let session = self.sess();
            (session.focused(), session.layout())
        };
        for (window, rect) in layout {
            let focused_here = Some(window) == focused;
            let aux = ConfigureWindowAux::new()
                .x(rect.x)
                .y(rect.y)
                .width(rect.width)
                .height(rect.height);
            let aux = if focused_here {
                aux.stack_mode(StackMode::ABOVE)
            } else {
                aux
            };
            // VoidCookies drop their errors silently; BadWindow races show up
            // later in the event stream and are tolerated there.
            let _ = self.conn.configure_window(window, &aux);
        }
        if let Some(focused) = focused {
            let _ = self
                .conn
                .set_input_focus(InputFocus::POINTER_ROOT, focused, CURRENT_TIME);
        }
    }
}
