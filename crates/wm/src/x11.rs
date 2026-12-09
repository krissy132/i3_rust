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

use i3neu_wm_core::Rect;
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ReplyError};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
    EventMask, InputFocus, MapRequestEvent, Property, PropertyNotifyEvent, StackMode, Window,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::X11Error;

use crate::session::Session;

/// `WM_DELETE_WINDOW` protocol atom name (close request from a client).
const WM_DELETE_WINDOW_NAME: &str = "WM_DELETE_WINDOW";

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
}

/// The X11 side of the window manager: connection, session, and atom cache.
pub struct X11Backend {
    conn: RustConnection,
    session: Session,
    root: Window,
    atoms: Atoms,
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

        let mut backend = Self {
            conn,
            session: Session::new(screen_rect),
            root,
            atoms: Atoms {
                // Core atoms need no interning; these two do.
                wm_name: AtomEnum::WM_NAME.into(),
                net_wm_name: 0,
                wm_protocols: 0,
                delete_window: 0,
            },
        };
        backend.resolve_atoms();
        tracing::debug!(?screen_rect, root, "connected to X server");
        Ok(backend)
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
    pub fn subscribe(&self) -> Result<(), ReplyError> {
        let mask = EventMask::STRUCTURE_NOTIFY
            | EventMask::SUBSTRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE;
        self.conn.change_window_attributes(
            self.root,
            &ChangeWindowAttributesAux::default().event_mask(mask),
        )?;
        Ok(())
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
    /// the loop.
    fn handle_event_safely(&mut self, event: &Event) {
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| self.handle_event(event)));
        if result.is_err() {
            tracing::error!("event handler panicked; continuing with the next event");
        }
    }

    fn handle_event(&mut self, event: &Event) {
        match event {
            Event::MapRequest(req) => self.on_map_request(req),
            Event::UnmapNotify(notify) => self.on_unmap_notify(notify.window),
            Event::DestroyNotify(notify) => self.on_destroy(notify.window),
            Event::PropertyNotify(notify) => self.on_property_notify(notify),
            Event::ClientMessage(msg) => self.on_client_message(msg),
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
        match self.session.manage(req.window, title) {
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
        if !self.session.is_managed(notify.window) {
            return;
        }
        if let Some(title) = self.window_title(notify.window) {
            self.session.set_title(notify.window, title);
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
        match self.session.unmanage(window) {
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
        let focused = self.session.focused();
        for (window, rect) in self.session.layout() {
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
