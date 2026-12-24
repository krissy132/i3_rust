//! Confirmation dialog for the controlled WM exit.
//!
//! The dialog is an ordinary override-redirect X11 window owned by the WM's
//! existing event loop. It never creates a second event loop, never grabs the
//! pointer, and only holds the keyboard temporarily while it is open. Its
//! rendering uses the bar crate's fontdue/font-resolution pipeline through the
//! [`i3neu_bar::canvas::Canvas`] helper.

use i3neu_bar::canvas::Canvas;
use i3neu_wm_core::Rect;
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeGCAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    GrabMode, GrabStatus, InputFocus, Pixmap, PropMode, Rectangle, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

/// Dialog outcome once the user has decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogOutcome {
    None,
    Confirmed,
    Cancelled,
}

impl DialogOutcome {
    pub fn is_decided(self) -> bool {
        self != DialogOutcome::None
    }
}

/// A button rectangle in window-relative coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonRect {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

impl ButtonRect {
    pub fn contains(self, x: i16, y: i16) -> bool {
        x >= self.x
            && x < self.x.saturating_add(self.width as i16)
            && y >= self.y
            && y < self.y.saturating_add(self.height as i16)
    }

    pub fn center(self) -> (i16, i16) {
        (
            self.x + (self.width / 2) as i16,
            self.y + (self.height / 2) as i16,
        )
    }
}

/// Dialog window size.
pub const DIALOG_WIDTH: u16 = 460;
pub const DIALOG_HEIGHT: u16 = 200;
pub const DIALOG_PADDING: i16 = 24;
pub const BUTTON_HEIGHT: u16 = 36;
pub const BUTTON_WIDTH: u16 = 140;
pub const BUTTON_GAP: i16 = 16;

/// Window title, also used by tests and window-list tooling to identify the
/// dialog.
pub const DIALOG_TITLE: &str = "i3neu beenden?";

/// Geometry of the "Abbrechen" (cancel) button.
pub fn cancel_button_rect() -> ButtonRect {
    let total = i32::from(BUTTON_WIDTH) * 2 + i32::from(BUTTON_GAP);
    let x = ((i32::from(DIALOG_WIDTH) - total) / 2) as i16;
    let y =
        (i32::from(DIALOG_HEIGHT) - i32::from(DIALOG_PADDING) - i32::from(BUTTON_HEIGHT)) as i16;
    ButtonRect {
        x,
        y,
        width: BUTTON_WIDTH,
        height: BUTTON_HEIGHT,
    }
}

/// Geometry of the "Beenden" (confirm) button.
pub fn confirm_button_rect() -> ButtonRect {
    let cancel = cancel_button_rect();
    ButtonRect {
        x: cancel.x + cancel.width as i16 + BUTTON_GAP,
        ..cancel
    }
}

/// Center the dialog on the active monitor, clamping it inside that monitor
/// when the monitor is smaller than the dialog itself.
pub fn dialog_position(monitor: Rect) -> (i16, i16) {
    let max_x = monitor
        .x
        .saturating_add(monitor.width as i32 - i32::from(DIALOG_WIDTH));
    let min_x = monitor.x;
    let x = ((monitor.x + (monitor.width as i32 - i32::from(DIALOG_WIDTH)) / 2)
        .clamp(min_x, max_x.max(min_x))) as i16;
    let max_y = monitor
        .y
        .saturating_add(monitor.height as i32 - i32::from(DIALOG_HEIGHT));
    let min_y = monitor.y;
    let y = ((monitor.y + (monitor.height as i32 - i32::from(DIALOG_HEIGHT)) / 2)
        .clamp(min_y, max_y.max(min_y))) as i16;
    (x, y)
}

const KEYSYM_ESCAPE: u32 = 0xff1b;
const KEYSYM_RETURN: u32 = 0xff0d;
const KEYSYM_KP_ENTER: u32 = 0xff8d;

const COLOR_BACKGROUND: u32 = 0x1e1e2e;
const COLOR_BORDER: u32 = 0x78a9ff;
const COLOR_TEXT: u32 = 0xcdd6f4;
const COLOR_BUTTON: u32 = 0x313244;
const COLOR_BUTTON_HOVER: u32 = 0x45475a;

type DialogError = Box<dyn std::error::Error + Send + Sync>;
type DialogResult<T> = Result<T, DialogError>;

/// Modal confirmation dialog for the WM exit.
///
/// The dialog owns only X11 resource IDs; it does not borrow the connection,
/// so the WM event loop can keep the dialog as plain state. All X11 cleanup is
/// explicit through [`ExitDialog::close`] (idempotent); `Drop` never sends a
/// second close for the same resources.
pub struct ExitDialog {
    window: Window,
    x: i16,
    y: i16,
    gc: Option<Gcontext>,
    pixmap: Option<Pixmap>,
    width: u16,
    height: u16,
    depth: u8,
    visual: Visualid,
    black_pixel: u32,
    white_pixel: u32,
    previous_focus: Window,
    confirm_button: ButtonRect,
    cancel_button: ButtonRect,
    outcome: DialogOutcome,
    keyboard_grabbed: bool,
    mapped: bool,
    closed: bool,
    hover: Option<bool>,
}

impl ExitDialog {
    /// Create the dialog window and its drawing resources. It is mapped by
    /// [`Self::show`].
    pub fn new(
        conn: &RustConnection,
        root: Window,
        depth: u8,
        visual: Visualid,
        monitor: Rect,
        previous_focus: Window,
    ) -> DialogResult<Self> {
        let screen_info = conn
            .setup()
            .roots
            .iter()
            .find(|screen| screen.root == root)
            .ok_or("screen for root window not found")?;
        let black_pixel = screen_info.black_pixel;
        let white_pixel = screen_info.white_pixel;

        let window = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let pixmap = conn.generate_id()?;

        let (x, y) = dialog_position(monitor);

        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(black_pixel)
            .border_pixel(white_pixel)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::KEY_PRESS
                    | EventMask::STRUCTURE_NOTIFY,
            );
        conn.create_window(
            depth,
            window,
            root,
            x,
            y,
            DIALOG_WIDTH,
            DIALOG_HEIGHT,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &aux,
        )
        .map_err(|err| Box::new(err) as DialogError)
        .and_then(|cookie| cookie.check().map_err(|err| Box::new(err) as DialogError))?;

        if let Err(err) = conn
            .create_gc(
                gc,
                window,
                &CreateGCAux::new()
                    .foreground(white_pixel)
                    .background(black_pixel)
                    .graphics_exposures(0),
            )
            .map_err(|err| Box::new(err) as DialogError)
            .and_then(|cookie| cookie.check().map_err(|err| Box::new(err) as DialogError))
        {
            let _ = conn.destroy_window(window).map(|cookie| cookie.check());
            return Err(err);
        }

        if let Err(err) = conn
            .create_pixmap(depth, pixmap, window, DIALOG_WIDTH, DIALOG_HEIGHT)
            .map_err(|err| Box::new(err) as DialogError)
            .and_then(|cookie| cookie.check().map_err(|err| Box::new(err) as DialogError))
        {
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(window).map(|cookie| cookie.check());
            return Err(err);
        }

        // Give the window a title so the dialog is identifiable in X11 and by
        // integration tests. Failures here do not prevent the dialog from
        // working, so they are ignored.
        let title_bytes = DIALOG_TITLE.as_bytes();
        let _ = conn
            .change_property(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                8,
                title_bytes.len() as u32,
                title_bytes,
            )
            .map(|cookie| cookie.check());
        let utf8_string = conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom);
        let net_wm_name = conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom);
        if let (Some(utf8_string), Some(net_wm_name)) = (utf8_string, net_wm_name) {
            let _ = conn
                .change_property(
                    PropMode::REPLACE,
                    window,
                    net_wm_name,
                    utf8_string,
                    8,
                    title_bytes.len() as u32,
                    title_bytes,
                )
                .map(|cookie| cookie.check());
        }

        Ok(Self {
            window,
            x,
            y,
            gc: Some(gc),
            pixmap: Some(pixmap),
            width: DIALOG_WIDTH,
            height: DIALOG_HEIGHT,
            depth,
            visual,
            black_pixel,
            white_pixel,
            previous_focus,
            confirm_button: confirm_button_rect(),
            cancel_button: cancel_button_rect(),
            outcome: DialogOutcome::None,
            keyboard_grabbed: false,
            mapped: false,
            closed: false,
            hover: None,
        })
    }

    /// Map the dialog, grab the keyboard temporarily, focus it and draw it.
    pub fn show(&mut self, conn: &RustConnection) -> DialogResult<()> {
        if self.closed {
            return Err("dialog is already closed".into());
        }
        conn.map_window(self.window)?.check()?;
        self.mapped = true;

        // Grab the keyboard momentarily so Enter/Escape reach the dialog no
        // matter where focus would otherwise be. The server reply is checked:
        // GrabKeyboard reports AlreadyGrabbed/Frozen just like GrabPointer,
        // unlike a plain request error. The pointer is deliberately never
        // grabbed or confined.
        match conn
            .grab_keyboard(
                false,
                self.window,
                CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
            .and_then(|cookie| {
                cookie
                    .reply()
                    .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
            }) {
            Ok(reply) if reply.status == GrabStatus::SUCCESS => {
                self.keyboard_grabbed = true;
            }
            Ok(reply) => {
                tracing::warn!(
                    status = ?reply.status,
                    "exit dialog keyboard grab was not granted; continuing with focus only"
                );
            }
            Err(err) => {
                tracing::warn!(%err, "exit dialog keyboard grab failed; continuing with focus only");
            }
        }

        let focus_result = conn
            .set_input_focus(InputFocus::POINTER_ROOT, self.window, CURRENT_TIME)
            .map_err(|err| Box::new(err) as DialogError)
            .and_then(|cookie| cookie.check().map_err(|err| Box::new(err) as DialogError));
        if let Err(err) = focus_result {
            tracing::warn!(%err, "could not focus the exit dialog");
        }

        self.draw(conn)?;
        conn.flush()?;
        Ok(())
    }

    pub fn outcome(&self) -> DialogOutcome {
        self.outcome
    }

    pub fn confirmed(&self) -> bool {
        self.outcome == DialogOutcome::Confirmed
    }

    pub fn cancelled(&self) -> bool {
        self.outcome == DialogOutcome::Cancelled
    }

    pub fn window(&self) -> Window {
        self.window
    }

    /// Resolve a primary-button click expressed in root-window coordinates.
    ///
    /// The WM's temporary modal button grab intercepts clicks before they are
    /// replayed to the dialog's own window; the grab event carries the root
    /// coordinates, so translate them into the dialog's local coordinate space
    /// and run the same hit-test as a normal `ButtonPress` on the dialog.
    pub fn handle_root_click(&mut self, root_x: i16, root_y: i16) -> DialogOutcome {
        let local_x = root_x.saturating_sub(self.x);
        let local_y = root_y.saturating_sub(self.y);
        self.handle_primary_click(local_x, local_y)
    }

    fn handle_primary_click(&mut self, x: i16, y: i16) -> DialogOutcome {
        if self.closed || self.outcome.is_decided() {
            return self.outcome;
        }
        let outcome = if self.confirm_button.contains(x, y) {
            DialogOutcome::Confirmed
        } else if self.cancel_button.contains(x, y) {
            DialogOutcome::Cancelled
        } else {
            DialogOutcome::None
        };
        if outcome != DialogOutcome::None {
            self.outcome = outcome;
        }
        outcome
    }

    pub fn previous_focus(&self) -> Option<Window> {
        // X11 special focus values are 0 (None) and 1 (PointerRoot); real
        // windows always have larger ids.
        (self.previous_focus > 1).then_some(self.previous_focus)
    }

    /// Restore the exact X11 input focus captured before the dialog opened.
    pub fn restore_focus(&self, conn: &RustConnection) {
        let result = conn
            .set_input_focus(InputFocus::POINTER_ROOT, self.previous_focus, CURRENT_TIME)
            .map_err(|err| Box::new(err) as DialogError)
            .and_then(|cookie| cookie.check().map_err(|err| Box::new(err) as DialogError));
        match result {
            Ok(()) => tracing::debug!(
                focus = self.previous_focus,
                "restored input focus after exit dialog"
            ),
            Err(err) => tracing::warn!(
                focus = self.previous_focus,
                %err,
                "could not restore the previous input focus after exit dialog"
            ),
        }
    }

    pub fn keyboard_grabbed(&self) -> bool {
        self.keyboard_grabbed
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_mapped(&self) -> bool {
        self.mapped
    }

    /// Handle one dialog event and update the outcome. The X11 event loop
    /// calls this for events belonging to the dialog; normal WM events are
    /// processed as usual.
    pub fn handle_event(
        &mut self,
        conn: &RustConnection,
        event: &Event,
        keysym: Option<u32>,
    ) -> DialogOutcome {
        if self.closed || self.outcome.is_decided() {
            return self.outcome;
        }
        let outcome = match event {
            Event::Expose(ev) if ev.window == self.window => {
                if let Err(err) = self.draw(conn) {
                    tracing::warn!(%err, "could not redraw the exit dialog");
                }
                DialogOutcome::None
            }
            Event::MotionNotify(ev) if ev.event == self.window => {
                let hover = if self.confirm_button.contains(ev.event_x, ev.event_y) {
                    Some(true)
                } else if self.cancel_button.contains(ev.event_x, ev.event_y) {
                    Some(false)
                } else {
                    None
                };
                if hover != self.hover {
                    self.hover = hover;
                    let _ = self.draw(conn);
                }
                DialogOutcome::None
            }
            Event::ButtonPress(ev) if ev.event == self.window && ev.detail == 1 => {
                self.handle_primary_click(ev.event_x, ev.event_y)
            }
            Event::KeyPress(ev) if ev.event == self.window => match keysym {
                Some(KEYSYM_RETURN) | Some(KEYSYM_KP_ENTER) => DialogOutcome::Confirmed,
                Some(KEYSYM_ESCAPE) => DialogOutcome::Cancelled,
                _ => DialogOutcome::None,
            },
            _ => DialogOutcome::None,
        };
        if outcome != DialogOutcome::None {
            self.outcome = outcome;
        }
        self.outcome
    }

    /// Release the keyboard grab (if held), destroy the window and free the
    /// GC/pixmap. Idempotent: a second call is a no-op and therefore never
    /// sends a second destroy/free for the same XIDs.
    pub fn close(&mut self, conn: &RustConnection) -> DialogResult<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if self.keyboard_grabbed {
            self.keyboard_grabbed = false;
            match conn.ungrab_keyboard(CURRENT_TIME) {
                Ok(cookie) => {
                    if let Err(err) = cookie.check() {
                        tracing::debug!(%err, "could not release the exit dialog keyboard grab");
                    }
                }
                Err(err) => {
                    tracing::debug!(%err, "could not send the exit dialog keyboard un-grab");
                }
            }
        }
        if let Some(pixmap) = self.pixmap.take() {
            match conn.free_pixmap(pixmap) {
                Ok(cookie) => {
                    if let Err(err) = cookie.check() {
                        tracing::debug!(%err, "could not free the exit dialog pixmap");
                    }
                }
                Err(err) => tracing::debug!(%err, "could not send exit dialog pixmap free"),
            }
        }
        if let Some(gc) = self.gc.take() {
            match conn.free_gc(gc) {
                Ok(cookie) => {
                    if let Err(err) = cookie.check() {
                        tracing::debug!(%err, "could not free the exit dialog GC");
                    }
                }
                Err(err) => tracing::debug!(%err, "could not send exit dialog GC free"),
            }
        }
        if self.mapped {
            self.mapped = false;
        }
        match conn.destroy_window(self.window) {
            Ok(cookie) => {
                if let Err(err) = cookie.check() {
                    tracing::debug!(%err, "could not destroy the exit dialog window");
                }
            }
            Err(err) => tracing::debug!(%err, "could not send exit dialog window destroy"),
        }
        let _ = conn.flush();
        Ok(())
    }

    // ──────────────────────────────────────────────────────────────
    // Rendering
    // ──────────────────────────────────────────────────────────────

    fn draw(&self, conn: &RustConnection) -> DialogResult<()> {
        let Some(gc) = self.gc else {
            return Ok(());
        };
        let Some(pixmap) = self.pixmap else {
            return Ok(());
        };
        match self.draw_canvas(conn, gc, pixmap) {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!(%err, "could not render text dialog; drawing plain fallback");
                self.draw_fallback(conn, gc)
            }
        }
    }

    fn draw_canvas(&self, conn: &RustConnection, gc: Gcontext, pixmap: Pixmap) -> DialogResult<()> {
        let mut canvas = Canvas::new(
            self.width,
            self.height,
            COLOR_BACKGROUND,
            "sans-serif",
            15.0,
        )?;
        let width = i32::from(self.width);
        let height = i32::from(self.height);
        canvas.fill_rect(0, 0, width, height, COLOR_BACKGROUND);
        canvas.stroke_rect(0, 0, width, height, 2, COLOR_BORDER);

        // Title and body text.
        canvas.draw_text(DIALOG_TITLE, 28, 42, COLOR_BORDER)?;
        canvas.fill_rect(28, 58, width - 56, 1, 0x45475a);
        canvas.draw_text(
            "Soll der Fenstermanager wirklich beendet werden?",
            28,
            86,
            COLOR_TEXT,
        )?;
        canvas.draw_text("Offene Anwendungen bleiben geöffnet.", 28, 112, COLOR_TEXT)?;

        for (button, label, is_confirm, hovered) in [
            (
                self.cancel_button,
                "Abbrechen",
                false,
                self.hover == Some(false),
            ),
            (
                self.confirm_button,
                "Beenden",
                true,
                self.hover == Some(true),
            ),
        ] {
            let bx = i32::from(button.x);
            let by = i32::from(button.y);
            let bw = i32::from(button.width);
            let bh = i32::from(button.height);
            let fill = if hovered {
                COLOR_BUTTON_HOVER
            } else {
                COLOR_BUTTON
            };
            canvas.fill_rect(bx, by, bw, bh, fill);
            let border = if is_confirm { COLOR_BORDER } else { 0x9399b2 };
            canvas.stroke_rect(bx, by, bw, bh, 1, border);
            let text_width = canvas.measure_text(label)?;
            let baseline = by + bh / 2 + 5;
            canvas.draw_text(
                label,
                bx + (bw - text_width).max(0) / 2,
                baseline,
                COLOR_TEXT,
            )?;
        }

        canvas.present(conn, self.window, gc, pixmap, self.depth, self.visual)?;
        Ok(())
    }

    fn draw_fallback(&self, conn: &RustConnection, gc: Gcontext) -> DialogResult<()> {
        let background = Rectangle {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        conn.change_gc(
            gc,
            &ChangeGCAux::new()
                .foreground(self.black_pixel)
                .background(self.black_pixel),
        )?;
        conn.poly_fill_rectangle(self.window, gc, &[background])?;
        conn.change_gc(
            gc,
            &ChangeGCAux::new()
                .foreground(self.white_pixel)
                .background(self.black_pixel),
        )?;
        let border = Rectangle {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        conn.poly_rectangle(self.window, gc, &[border])?;
        for button in [self.cancel_button, self.confirm_button] {
            let rect = Rectangle {
                x: button.x,
                y: button.y,
                width: button.width,
                height: button.height,
            };
            conn.poly_rectangle(self.window, gc, &[rect])?;
        }
        conn.flush()?;
        Ok(())
    }
}

impl Drop for ExitDialog {
    fn drop(&mut self) {
        // X11 resources need the connection, which this type deliberately does
        // not own. The WM always closes the dialog explicitly before dropping
        // it; never issue duplicate closes here (would double-free XIDs).
        if !self.closed {
            tracing::warn!(
                window = self.window,
                "exit dialog dropped without explicit close; relying on connection cleanup"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_contains_its_interior() {
        let button = ButtonRect {
            x: 10,
            y: 20,
            width: 100,
            height: 30,
        };
        assert!(button.contains(10, 20));
        assert!(button.contains(109, 49));
        assert!(button.contains(50, 30));
        assert!(!button.contains(9, 20));
        assert!(!button.contains(110, 20));
        assert!(!button.contains(10, 19));
        assert!(!button.contains(10, 50));
        assert_eq!(button.center(), (60, 35));
    }

    #[test]
    fn dialog_buttons_are_inside_and_non_overlapping() {
        let cancel = cancel_button_rect();
        let confirm = confirm_button_rect();
        assert!(cancel.x >= 0);
        assert!(confirm.x > cancel.x + cancel.width as i16);
        // The button pair is centered horizontally: equal margins left/right.
        assert_eq!(
            cancel.x,
            DIALOG_WIDTH as i16 - (confirm.x + confirm.width as i16)
        );
        assert!(confirm.x + confirm.width as i16 <= DIALOG_WIDTH as i16);
        assert_eq!(
            cancel.y + cancel.height as i16 + DIALOG_PADDING,
            DIALOG_HEIGHT as i16
        );
        assert!(!cancel.contains(confirm.center().0, confirm.center().1));
    }

    #[test]
    fn dialog_centers_on_the_active_monitor() {
        let primary = Rect::new(0, 0, 1280, 720);
        assert_eq!(dialog_position(primary), (410, 260));

        // A second monitor to the right: the dialog belongs to the active
        // monitor's coordinate space, not the primary screen's origin.
        let secondary = Rect::new(1280, 0, 1920, 1080);
        assert_eq!(dialog_position(secondary), (2010, 440));

        // A monitor smaller than the dialog keeps the dialog's top-left
        // corner inside the monitor rather than producing negative coordinates.
        let tiny = Rect::new(100, 200, 320, 150);
        assert_eq!(dialog_position(tiny), (100, 200));
    }

    #[test]
    fn dialog_outcome_transitions() {
        assert!(!DialogOutcome::None.is_decided());
        assert!(DialogOutcome::Confirmed.is_decided());
        assert!(DialogOutcome::Cancelled.is_decided());
        assert_ne!(DialogOutcome::Confirmed, DialogOutcome::Cancelled);
    }
}
