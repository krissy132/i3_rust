//! X11 backend: connects to the display server, watches the root window for
//! map/unmap/property/key events, and drives [`crate::session::Session`].
//!
//! This module is the *only* place in the workspace that touches `x11rb`.
//! Robustness rules (see `AGENTS.md`):
//!
//! - the loop never panics — every event is processed inside `catch_unwind`,
//!   so a panicking event handler aborts that one event, not the loop,
//! - X11 `BadWindow` errors are tolerated (normal when a window dies while we
//!   still hold its id); other errors are logged, not fatal,
//! - a key grab that another client already holds, an unknown key name in the
//!   config, a command that cannot be started: all are logged and skipped, and
//!   the WM keeps running with everything that *does* work,
//! - transport-level connection loss ends the loop with a clear error — the
//!   supervisor in `main.rs` decides what happens next.
//!
//! The crate must compile on Windows, so the module builds everywhere;
//! [`X11Backend::connect`] fails there with a clear message instead of
//! pretending to work.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufReader, Read, Write};
use std::panic;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use i3neu_config::{Action, Config, model::AppearanceConfig};
use i3neu_wm_core::{Direction, Rect, WindowId};
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ReplyError};
use x11rb::protocol::dpms::{self, ConnectionExt as DpmsConnectionExt};
use x11rb::protocol::randr::{ConnectionExt as RandrConnectionExt, MonitorInfo, NotifyMask};
use x11rb::protocol::xproto::{
    Allow, AtomEnum, ButtonIndex, ButtonPressEvent, ButtonReleaseEvent, ChangeWindowAttributesAux,
    ClientMessageData, ClientMessageEvent, ConfigureRequestEvent, ConfigureWindowAux,
    ConnectionExt, CreateGCAux, Cursor, EventMask, Gcontext, GrabMode, ImageFormat, ImageOrder,
    InputFocus, KeyPressEvent, MapRequestEvent, MapState, Mapping, MappingNotifyEvent, ModMask,
    Pixmap, PropMode, Property, PropertyNotifyEvent, StackMode, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::X11Error;
use x11rb::{CURRENT_TIME, NONE};

use crate::exit_dialog::{DialogOutcome, ExitDialog};
use crate::keysym::{self, Grab, GrabPlan, KeyboardFacts};
use crate::persist::{self, PersistedState, PersistedStateV4, Persister, STATE_VERSION};
use crate::power::{DpmsBackend, DpmsState, PowerController};
use crate::session::{Session, Struts, core_direction, split_orientation};
use crate::state::{ReloadSignal, X11Action, reload_from_disk};

/// `WM_DELETE_WINDOW` protocol atom name (close request from a client).
const WM_DELETE_WINDOW_NAME: &str = "WM_DELETE_WINDOW";

/// Root-window property holding the PID of the running `i3neu` instance.
///
/// A second WM start reads it to detect an already-running instance and exits
/// with a clean error instead of fighting over the layout. If the recorded PID
/// is no longer alive (crash, kill -9), the property is considered stale and
/// the display is claimed by the new instance.
const WM_PID_ATOM_NAME: &str = "_I3NEU_WM_PID";

/// Root-window property holding the random token of this X server session.
///
/// Window ids are only unique for the lifetime of one X server. The token is
/// created once per server (a property on the root window lives exactly as
/// long as the server) and stored in the state file; a state file whose token
/// does not match the current server is not restored.
const SESSION_TOKEN_ATOM_NAME: &str = "_I3NEU_SESSION_TOKEN";

/// One keybinding-triggered resize step, as a share of the screen.
const RESIZE_STEP: f64 = 0.05;

/// Maximum cursor width and height accepted from a configured image.
///
/// Real cursors are tiny. The limit also keeps a malformed or hostile image
/// from forcing a multi-megabyte allocation before the X11 request-size check
/// can reject it.
const MAX_CURSOR_WIDTH: u32 = 1024;
const MAX_CURSOR_HEIGHT: u32 = 1024;

/// Maximum number of pixels accepted in one cursor image.
const MAX_CURSOR_PIXELS: u64 = 1024 * 1024;

/// Bytes in a core `PutImage` request before its image data.
///
/// The request header and fixed arguments occupy 24 bytes; the final image
/// bytes may need up to three bytes of protocol padding.
const PUT_IMAGE_REQUEST_OVERHEAD: usize = 24;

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

/// Test hook: when `I3NEU_TEST_PAUSE_BEFORE_DRAIN_MS=<n>` is set, the event
/// loop pauses for that many milliseconds before the pre-poll event drain
/// while the exit dialog is open. Tests use this window to deliver a
/// confirmation event that is buffered before the drain runs, proving the
/// loop checks the resulting shutdown state before blocking in `poll()`.
#[cfg(feature = "test-hooks")]
const PAUSE_BEFORE_DRAIN_ENV_VAR: &str = "I3NEU_TEST_PAUSE_BEFORE_DRAIN_MS";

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

/// A session token is 32 lowercase hex characters. Anything else on the root
/// window (e.g. leftovers from a different implementation) is replaced.
fn is_valid_session_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Create a random session token without adding a dependency.
///
/// `/dev/urandom` is the only entropy source needed here; if it cannot be read
/// (extremely unusual), a value derived from the wall clock and the PID is
/// still unique enough for the *local* X server property. The token is not a
/// secret and never leaves this machine.
fn generate_session_token() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut urandom) = std::fs::File::open("/dev/urandom")
        && urandom.read_exact(&mut bytes).is_ok()
    {
        let mut token = String::with_capacity(32);
        for byte in bytes {
            token.push(hex_digit(byte >> 4));
            token.push(hex_digit(byte & 0x0f));
        }
        return token;
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mixed = nanos ^ (u128::from(std::process::id()) << 64);
    format!("{mixed:032x}")
}

fn hex_digit(value: u8) -> char {
    match value & 0x0f {
        0..=9 => char::from(b'0' + (value & 0x0f)),
        other => char::from(b'a' + (other - 10)),
    }
}

/// Atoms resolved once at startup; `0` means "not available", which degrades
/// features (no UTF-8 titles, no close detection) instead of failing.
#[derive(Debug, Clone, Copy)]
struct Atoms {
    wm_name: u32,
    net_wm_name: u32,
    /// Type of `_NET_WM_NAME` (UTF8_STRING); `WM_NAME` is Latin-1/STRING.
    utf8_string: u32,
    wm_protocols: u32,
    delete_window: u32,
    wm_transient_for: u32,
    // EWMH workspace atoms
    net_number_of_desktops: u32,
    net_current_desktop: u32,
    net_desktop_names: u32,
    net_wm_desktop: u32,
    // EWMH root window atoms
    net_supported: u32,
    net_supporting_wm_check: u32,
    net_active_window: u32,
    net_client_list: u32,
    // EWMH state atoms
    net_wm_state: u32,
    net_wm_state_fullscreen: u32,
    net_wm_state_demands_attention: u32,
    // Strut atoms (for dock/panel detection)
    net_wm_strut: u32,
    net_wm_strut_partial: u32,
}

/// Temporary X11 resources used while constructing a core cursor.
///
/// Core cursors are made from two depth-one pixmaps and one GC per pixmap.
/// Keeping the resources in this guard means every early return still frees
/// the resources that were successfully created. All cleanup requests are
/// checked; cleanup failures are logged because the original construction
/// error is the actionable one.
struct CursorBuildResources<'a> {
    conn: &'a RustConnection,
    pixmaps: Vec<Pixmap>,
    gcs: Vec<Gcontext>,
}

impl<'a> CursorBuildResources<'a> {
    fn new(conn: &'a RustConnection) -> Self {
        Self {
            conn,
            pixmaps: Vec::new(),
            gcs: Vec::new(),
        }
    }
}

impl Drop for CursorBuildResources<'_> {
    fn drop(&mut self) {
        for gc in self.gcs.drain(..) {
            match self.conn.free_gc(gc) {
                Ok(cookie) => {
                    if let Err(err) = cookie.check() {
                        tracing::warn!(%gc, %err, "could not free cursor graphics context");
                    }
                }
                Err(err) => {
                    tracing::warn!(%gc, %err, "could not send cursor graphics-context cleanup");
                }
            }
        }
        for pixmap in self.pixmaps.drain(..) {
            free_pixmap_checked(self.conn, pixmap);
        }
    }
}

/// Free a pixmap and report a cleanup failure without panicking.
fn free_pixmap_checked(conn: &RustConnection, pixmap: Pixmap) {
    match conn.free_pixmap(pixmap) {
        Ok(cookie) => {
            if let Err(err) = cookie.check() {
                tracing::warn!(%pixmap, %err, "could not free cursor pixmap");
            }
        }
        Err(err) => {
            tracing::warn!(%pixmap, %err, "could not send cursor pixmap cleanup");
        }
    }
}

/// Free a cursor resource and report a cleanup failure without panicking.
fn free_cursor_checked(conn: &RustConnection, cursor: Cursor) {
    match conn.free_cursor(cursor) {
        Ok(cookie) => {
            if let Err(err) = cookie.check() {
                tracing::warn!(%cursor, %err, "could not free stale cursor");
            }
        }
        Err(err) => {
            tracing::warn!(%cursor, %err, "could not send stale-cursor cleanup");
        }
    }
}

/// Parse the configuration's `#rrggbb` color syntax into X11's 16-bit RGB
/// components.
///
/// The config validator accepts six hexadecimal digits with an optional `#`
/// prefix. Returning `None` for every other shape keeps malformed runtime
/// values from reaching the X server as an arbitrary named color.
fn parse_hex_color(color: &str) -> Option<(u16, u16, u16)> {
    let digits = color.trim().trim_start_matches('#');
    if digits.len() != 6 {
        return None;
    }
    let component = |offset: usize| -> Option<u16> {
        let high = digits.as_bytes().get(offset)?.to_ascii_lowercase();
        let low = digits.as_bytes().get(offset + 1)?.to_ascii_lowercase();
        let digit = |byte: u8| -> Option<u8> {
            match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            }
        };
        let value = digit(high)? * 16 + digit(low)?;
        // Replicate the 8-bit component into both halves of X11's 16-bit
        // channel so the requested intensity is preserved exactly.
        Some(u16::from(value) * 257)
    };
    Some((component(0)?, component(2)?, component(4)?))
}

/// Pack a one-bit image in the X11 bitmap format expected by the server.
///
/// Core `CreateCursor` accepts depth-one source and mask pixmaps, not RGBA
/// `ZPixmap` data. The server describes the exact layout in its connection
/// setup: scanlines are padded to `scanline_pad_bits`, quantized in
/// `scanline_unit_bits` units, and each unit uses the advertised bit and byte
/// order. This helper follows all four values instead of assuming the common
/// 32-bit, least-significant-first layout.
fn encode_x11_bitmap<F>(
    width: u32,
    height: u32,
    mut bit_at: F,
    scanline_unit_bits: u8,
    scanline_pad_bits: u8,
    bitmap_bit_order: ImageOrder,
    image_byte_order: ImageOrder,
) -> Result<Vec<u8>, X11BackendError>
where
    F: FnMut(u32, u32) -> bool,
{
    if width == 0 || height == 0 {
        return Err(X11BackendError::Appearance(
            "cursor image is empty".to_string(),
        ));
    }

    let unit_bits = usize::from(scanline_unit_bits);
    let pad_bits = usize::from(scanline_pad_bits);
    if !matches!(unit_bits, 8 | 16 | 32) {
        return Err(X11BackendError::Appearance(format!(
            "X11 server advertised an invalid bitmap scanline unit: {scanline_unit_bits}"
        )));
    }
    if !matches!(pad_bits, 8 | 16 | 32) || pad_bits < unit_bits || pad_bits % unit_bits != 0 {
        return Err(X11BackendError::Appearance(format!(
            "X11 server advertised an invalid bitmap scanline pad: {scanline_pad_bits}"
        )));
    }

    let width = usize::try_from(width)
        .map_err(|_| X11BackendError::Appearance("cursor width is too large".to_string()))?;
    let height = usize::try_from(height)
        .map_err(|_| X11BackendError::Appearance("cursor height is too large".to_string()))?;
    let padded_width = width.div_ceil(pad_bits) * pad_bits;
    let units_per_row = padded_width / unit_bits;
    let bytes_per_row = units_per_row * (unit_bits / 8);
    let data_len = bytes_per_row
        .checked_mul(height)
        .ok_or_else(|| X11BackendError::Appearance("cursor bitmap size overflowed".to_string()))?;
    let mut data = vec![0u8; data_len];

    let least_significant_bit = u8::from(bitmap_bit_order) == u8::from(ImageOrder::LSB_FIRST);
    let least_significant_byte = u8::from(image_byte_order) == u8::from(ImageOrder::LSB_FIRST);
    let unit_bytes = unit_bits / 8;

    for y in 0..height {
        let row_offset = y * bytes_per_row;
        for unit_index in 0..units_per_row {
            let mut unit = 0u32;
            for bit_index in 0..unit_bits {
                let x = unit_index * unit_bits + bit_index;
                if x < width && bit_at(x as u32, y as u32) {
                    let target_bit = if least_significant_bit {
                        bit_index
                    } else {
                        unit_bits - 1 - bit_index
                    };
                    unit |= 1u32 << target_bit;
                }
            }

            let unit_offset = row_offset + unit_index * unit_bytes;
            for byte_index in 0..unit_bytes {
                let shift = if least_significant_byte {
                    byte_index * 8
                } else {
                    (unit_bytes - 1 - byte_index) * 8
                };
                data[unit_offset + byte_index] = ((unit >> shift) & 0xff) as u8;
            }
        }
    }

    Ok(data)
}

/// The two depth-one pixmaps used to build a core X11 cursor.
///
/// The source pixmap selects the cursor foreground (bit one) or background
/// (bit zero). The mask pixmap selects visible source pixels (bit one) or
/// transparent pixels (bit zero).
#[derive(Clone, Copy)]
pub struct CursorBitmapPixmaps {
    source: Pixmap,
    mask: Pixmap,
}

impl CursorBitmapPixmaps {
    /// The source pixmap passed to `CreateCursor`.
    pub fn source(self) -> Pixmap {
        self.source
    }

    /// The mask pixmap passed to `CreateCursor`.
    pub fn mask(self) -> Pixmap {
        self.mask
    }

    /// Free both pixmaps on `conn`.
    ///
    /// The X server copies cursor bitmap data when `CreateCursor` succeeds, so
    /// these pixmaps can be released as soon as the cursor has been created.
    pub fn free(self, conn: &RustConnection) {
        free_pixmap_checked(conn, self.source);
        free_pixmap_checked(conn, self.mask);
    }
}

/// Convert an RGBA cursor image into depth-one source and mask pixmaps.
///
/// This is the same upload path used by the window manager. Each pixmap is
/// written with an `XY_BITMAP` graphics context whose foreground is one and
/// background is zero; this is required because X11 maps bitmap bit one to
/// the graphics context's foreground and bit zero to its background.
///
/// The returned pixmaps remain owned by the caller. Call
/// [`CursorBitmapPixmaps::free`] after `CreateCursor` has copied them (or when
/// finished inspecting them in a test).
pub fn create_cursor_bitmap_pixmaps(
    conn: &RustConnection,
    root: Window,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<CursorBitmapPixmaps, X11BackendError> {
    X11Backend::validate_cursor_dimensions(width, height)?;

    let width_usize = usize::try_from(width)
        .map_err(|_| X11BackendError::Appearance("cursor width is too large".to_string()))?;
    let height_usize = usize::try_from(height)
        .map_err(|_| X11BackendError::Appearance("cursor height is too large".to_string()))?;
    let expected_len = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| X11BackendError::Appearance("cursor image size overflowed".to_string()))?;
    if rgba.len() != expected_len {
        return Err(X11BackendError::Appearance(format!(
            "cursor RGBA data has {} bytes; expected {expected_len}",
            rgba.len()
        )));
    }
    if !rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0) {
        return Err(X11BackendError::Appearance(
            "cursor image is completely transparent".to_string(),
        ));
    }

    let (
        scanline_unit_bits,
        scanline_pad_bits,
        bitmap_bit_order,
        image_byte_order,
        max_image_bytes,
    ) = {
        let setup = conn.setup();
        let max_request_bytes = usize::from(setup.maximum_request_length).saturating_mul(4);
        (
            setup.bitmap_format_scanline_unit,
            setup.bitmap_format_scanline_pad,
            setup.bitmap_format_bit_order,
            setup.image_byte_order,
            max_request_bytes.saturating_sub(PUT_IMAGE_REQUEST_OVERHEAD + 3),
        )
    };

    // The source bit selects the cursor's white foreground for bright pixels
    // and its black background for dark pixels. The mask contains every
    // non-transparent pixel.
    let source_data = encode_x11_bitmap(
        width,
        height,
        |x, y| {
            let index = ((y as usize) * width_usize + (x as usize)) * 4;
            if rgba[index + 3] == 0 {
                return false;
            }
            let red = u32::from(rgba[index]);
            let green = u32::from(rgba[index + 1]);
            let blue = u32::from(rgba[index + 2]);
            let luminance = 299 * red + 587 * green + 114 * blue;
            luminance >= 128_000
        },
        scanline_unit_bits,
        scanline_pad_bits,
        bitmap_bit_order,
        image_byte_order,
    )?;
    let mask_data = encode_x11_bitmap(
        width,
        height,
        |x, y| {
            let index = ((y as usize) * width_usize + (x as usize)) * 4;
            rgba[index + 3] != 0
        },
        scanline_unit_bits,
        scanline_pad_bits,
        bitmap_bit_order,
        image_byte_order,
    )?;

    if source_data.len() > max_image_bytes || mask_data.len() > max_image_bytes {
        return Err(X11BackendError::Appearance(format!(
            "cursor bitmap is too large for one X11 PutImage request ({} bytes, limit {max_image_bytes})",
            source_data.len().max(mask_data.len())
        )));
    }

    let width_u16 = u16::try_from(width)
        .map_err(|_| X11BackendError::Appearance("cursor width exceeds X11 limits".to_string()))?;
    let height_u16 = u16::try_from(height)
        .map_err(|_| X11BackendError::Appearance("cursor height exceeds X11 limits".to_string()))?;

    let source_pixmap = Pixmap::from(conn.generate_id().map_err(|err| {
        X11BackendError::Appearance(format!("cannot allocate cursor pixmap ID: {err}"))
    })?);
    let mask_pixmap = Pixmap::from(conn.generate_id().map_err(|err| {
        X11BackendError::Appearance(format!("cannot allocate cursor mask ID: {err}"))
    })?);
    let source_gc = Gcontext::from(conn.generate_id().map_err(|err| {
        X11BackendError::Appearance(format!("cannot allocate cursor GC ID: {err}"))
    })?);
    let mask_gc = Gcontext::from(conn.generate_id().map_err(|err| {
        X11BackendError::Appearance(format!("cannot allocate cursor mask ID: {err}"))
    })?);

    let request_error = |err: x11rb::errors::ConnectionError| {
        X11BackendError::Appearance(format!("could not send X11 cursor request: {err}"))
    };
    let reply_error =
        |err: ReplyError| X11BackendError::Appearance(format!("X11 cursor request failed: {err}"));

    let mut resources = CursorBuildResources::new(conn);
    conn.create_pixmap(1, source_pixmap, root, width_u16, height_u16)
        .map_err(request_error)?
        .check()
        .map_err(reply_error)?;
    resources.pixmaps.push(source_pixmap);
    conn.create_pixmap(1, mask_pixmap, root, width_u16, height_u16)
        .map_err(request_error)?
        .check()
        .map_err(reply_error)?;
    resources.pixmaps.push(mask_pixmap);

    // For XY_BITMAP, bit one uses the graphics context's foreground and bit
    // zero uses its background. Set both explicitly so the server stores the
    // intended one and zero values instead of its defaults.
    let bitmap_gc = CreateGCAux::new().foreground(1).background(0);
    conn.create_gc(source_gc, source_pixmap, &bitmap_gc)
        .map_err(request_error)?
        .check()
        .map_err(reply_error)?;
    resources.gcs.push(source_gc);
    conn.create_gc(mask_gc, mask_pixmap, &bitmap_gc)
        .map_err(request_error)?
        .check()
        .map_err(reply_error)?;
    resources.gcs.push(mask_gc);

    conn.put_image(
        ImageFormat::XY_BITMAP,
        source_pixmap,
        source_gc,
        width_u16,
        height_u16,
        0,
        0,
        0,
        1,
        &source_data,
    )
    .map_err(request_error)?
    .check()
    .map_err(reply_error)?;
    conn.put_image(
        ImageFormat::XY_BITMAP,
        mask_pixmap,
        mask_gc,
        width_u16,
        height_u16,
        0,
        0,
        0,
        1,
        &mask_data,
    )
    .map_err(request_error)?
    .check()
    .map_err(reply_error)?;

    // The pixmaps must outlive this helper so the caller can create the
    // cursor (or inspect their server-side contents in an integration test).
    // Clear the guard's ownership now that both uploads have succeeded.
    resources.pixmaps.clear();
    Ok(CursorBitmapPixmaps {
        source: source_pixmap,
        mask: mask_pixmap,
    })
}

/// A monitor (output) as reported by RandR.
#[derive(Debug, Clone)]
struct Monitor {
    /// RandR output ID
    output: x11rb::protocol::randr::Output,
    /// Monitor name (atom)
    name: u32,
    /// Whether this is the primary monitor
    primary: bool,
    /// Monitor geometry in screen coordinates
    rect: Rect,
}

/// Wakeup mechanism for the blocking event loop: a Unix socket pair.
///
/// The IPC thread holds the write end and writes one byte after it published a
/// config reload. The event loop polls on both the X11 connection fd and the
/// read end, so it wakes up immediately instead of busy-waiting. Draining the
/// read end before polling again keeps the socket from filling up.
///
/// Rationale for a socket pair instead of an X11 `ClientMessage`: a
/// `ClientMessage` is only delivered to clients that selected the matching
/// event on the target window, and `SendEvent` from a *second* connection to a
/// helper window did not reliably reach the primary connection's queue. The
/// socket pair is local to the process, needs no X11 round trip and cannot be
/// lost to event-mask subtleties.
#[cfg(unix)]
#[derive(Clone)]
struct Wakeup {
    /// Write end of the socket pair, held by the IPC thread.
    writer: Arc<std::sync::Mutex<std::os::unix::net::UnixStream>>,
}

#[cfg(unix)]
impl Wakeup {
    /// Create a new wakeup mechanism using a Unix socket pair.
    fn new() -> std::io::Result<(Self, std::os::unix::net::UnixStream)> {
        let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
        // Non-blocking so a drain after `poll()` can never block even if the
        // readiness was spurious.
        reader.set_nonblocking(true)?;
        let wakeup = Self {
            writer: Arc::new(std::sync::Mutex::new(writer)),
        };
        Ok((wakeup, reader))
    }

    /// Send a wakeup signal by writing a byte to the socket pair.
    ///
    /// Failures are ignored on purpose: a wakeup is only a latency
    /// optimisation. The reload itself is published through the shared
    /// [`ReloadSignal`] and is applied at the latest on the next loop
    /// iteration triggered by any other event.
    fn wake(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write(&[1]);
        }
    }
}

/// On platforms without Unix file descriptors the IPC side is not available
/// (the WM binary only runs against X11, which this workspace treats as
/// Unix), so the wakeup is a no-op and the loop keeps its polling fallback.
#[cfg(not(unix))]
#[derive(Clone)]
struct Wakeup;

#[cfg(not(unix))]
impl Wakeup {
    fn wake(&self) {}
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
    /// The session token (which scopes window ids to one X server) could not
    /// be read or written. Persistence is disabled, but the WM keeps running.
    #[error("failed to establish the X session token: {0}")]
    SessionToken(String),
    /// Appearance setting (color, cursor image, background) could not be applied.
    #[error("appearance error: {0}")]
    Appearance(String),
}

/// Where the config lives, so the X11 side can reload it for a `Reload`
/// keybinding with exactly the code the IPC server uses.
///
/// Besides the config file and its backup, it carries the IPC socket path
/// of the running WM: spawned editor launcher processes are given the
/// running WM's config path and socket (see [`spawn_env`]).
#[derive(Debug, Clone)]
pub struct ConfigPaths {
    /// The primary config file on disk.
    pub path: std::path::PathBuf,
    /// The last-known-good backup (`<path>.bak`).
    pub backup: std::path::PathBuf,
    /// The IPC socket path of the running WM.
    pub socket: std::path::PathBuf,
}

/// The environment entries to set on the child of a spawned command.
///
/// No command receives special treatment anymore: the configuration editor
/// (GUI) has been removed, so spawns keep the inherited environment.
fn spawn_env(_command: &str, _paths: Option<&ConfigPaths>) -> Vec<(String, OsString)> {
    Vec::new()
}

/// The keyboard as the running X server reports it, plus the grab plan for the
/// active config.
struct Keyboard {
    /// The raw mapping facts the grabs and the matching were derived from.
    facts: KeyboardFacts,
    /// Lock bits removed from a key press state before matching (Caps Lock and
    /// wherever the server says Num Lock is).
    lock_bits: u16,
    /// All `GrabKey` requests for the active config, and how a key press is
    /// matched back to a binding.
    plan: GrabPlan,
}

/// A passive button grab on the root window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ButtonGrab {
    /// The button to grab (1 = left click).
    button: ButtonIndex,
    /// The modifier mask for this grab.
    modifiers: ModMask,
}

/// Whether `grabs` already holds this key code with exactly these modifiers.
///
/// The `binding` index is deliberately ignored: the X server routes a grab by
/// key code and modifier mask only, so a reload that merely renumbers bindings
/// needs no new `GrabKey` request.
fn holds_combination(grabs: &[Grab], grab: &Grab) -> bool {
    grabs
        .iter()
        .any(|held| held.keycode == grab.keycode && held.modifiers == grab.modifiers)
}

/// Explicit lifecycle of a controlled WM shutdown.
///
/// `ExitRequested` is a transient transition while the dialog is being
/// created; `DialogShown` means exactly one dialog is active. Only the
/// confirmed dialog outcome may enter `Confirmed`; `ShuttingDown`/`Done` make
/// the cleanup path idempotent no matter how often it is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownState {
    Idle,
    ExitRequested,
    DialogShown,
    Cancelled,
    Confirmed,
    ShuttingDown,
    Done,
}

/// Window attributes most recently sent to the X server. Keeping this small
/// applied-state cache lets focus changes avoid resending identical geometry
/// and lets appearance reloads update only colors that really changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AppliedWindowState {
    rect: Rect,
    border_width: u32,
    border_pixel: Option<u32>,
    raised: bool,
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
    /// Screen depth for creating windows.
    depth: u8,
    /// Visual ID for creating windows.
    visual: x11rb::protocol::xproto::Visualid,
    /// The active config; its keybindings are what is grabbed on the root.
    config: Config,
    /// Where the config lives, for reloads triggered by a keybinding.
    config_paths: Option<ConfigPaths>,
    /// Publishes config reloads; `None` until [`Self::set_config`] is called
    /// (and only for a backend that was built by hand in tests).
    reload_signal: Option<Arc<ReloadSignal>>,
    /// The reload generation that is currently applied. A different published
    /// generation means "re-read the config and re-grab".
    seen_generation: u64,
    /// The keyboard mapping, lock bits and grab plan of the active config.
    keyboard: Option<Keyboard>,
    /// The key combinations this WM currently holds on the root window.
    ///
    /// Tracked separately from `keyboard.plan` because a `GrabKey` can fail
    /// (`BadAccess` when another client holds the combination): the plan says
    /// what *should* be grabbed, this list says what really is. Refreshes use
    /// it to touch only the difference — see [`Self::refresh_key_grabs`].
    installed_grabs: Vec<Grab>,
    /// The button combinations this WM currently holds on the root window.
    /// Used for click-to-focus with passive grabs.
    installed_button_grabs: Vec<ButtonGrab>,
    /// Spawned children kept only for the fallback path where the dedicated
    /// reaper thread could not be started. Normally empty: every child is
    /// reaped by its own waiter thread, independent of the event loop.
    spawned: Vec<Child>,
    /// Wakeup mechanism for the blocking event loop.
    wakeup: Option<Wakeup>,
    /// Read end of the wakeup socket pair, used for polling in the event loop.
    #[cfg(unix)]
    wakeup_reader: Option<Arc<std::sync::Mutex<std::os::unix::net::UnixStream>>>,
    /// Random token scoping window ids to this X server; `None` when no state
    /// path could be configured.
    session_token: Option<String>,
    /// Background state writer, present when persistence is active.
    persister: Option<Persister>,
    /// State read at startup, waiting to be applied once the window scan ran.
    pending_state: Option<PersistedState>,
    /// Windows that are being intentionally unmapped for workspace switching.
    /// We track these with a reference count to avoid treating the UnmapNotify as a window close.
    /// Multiple rapid workspace switches can cause the same window to be intentionally unmapped
    /// multiple times before the UnmapNotify events arrive; a reference count ensures we only
    /// ignore exactly as many UnmapNotify events as we intentionally unmapped.
    intentional_unmaps: std::collections::HashMap<Window, u32>,
    /// Receiver for X11 actions from the IPC thread.
    action_receiver: Option<std::sync::mpsc::Receiver<X11Action>>,
    /// Detected monitors (outputs) from RandR.
    monitors: Vec<Monitor>,
    /// The root screen rect, needed to clip struts to a workspace's monitor.
    screen_rect: Rect,
    /// Viewable top-level windows and the struts read from them. Windows
    /// without struts are kept (with `Struts::default()`) so the property
    /// change watch is installed exactly once while they stay mapped.
    strut_windows: HashMap<Window, Struts>,
    /// Cached pixel value for the focused window border color.
    focus_border_pixel: Option<u32>,
    /// Cached pixel value for the unfocused window border color.
    unfocus_border_pixel: Option<u32>,
    /// Path to the PNG image whose custom cursor is currently installed.
    ///
    /// This tracks the *active* cursor, not merely the desired config value:
    /// a failed image load must leave the previous usable cursor in place.
    cursor_image_path: Option<String>,
    /// The custom cursor resource currently installed on the root window.
    ///
    /// It is freed only after the root has been switched to its replacement,
    /// so a failed reload can never leave the root pointing at a freed XID.
    custom_cursor: Option<Cursor>,
    /// Last geometry/border state sent for each managed window.
    applied_windows: HashMap<Window, AppliedWindowState>,
    /// Last published `_NET_CLIENT_LIST`; `None` means never published.
    published_client_list: Option<Vec<Window>>,
    /// Last published `_NET_WM_DESKTOP` value per window.
    published_window_desktops: HashMap<Window, u32>,
    /// Last published `_NET_ACTIVE_WINDOW` value (`None` means no active client).
    published_active_window: Option<Window>,
    /// Applies `[power]` DPMS settings and restores the previous state on exit.
    power: PowerController,
    /// Explicit shutdown lifecycle (idle, dialog, confirmed, shutting down).
    shutdown_state: ShutdownState,
    /// The single active exit confirmation dialog, integrated into this event
    /// loop as plain state (never a second event loop).
    exit_dialog: Option<ExitDialog>,
    /// Mouse button whose root-grab press was deliberately suppressed while
    /// the modal exit dialog was open. Its matching release is consumed the
    /// same way instead of being replayed to the background client.
    suppressed_button: Option<u8>,
    /// EWMH `_NET_SUPPORTING_WM_CHECK` helper window created by `init_ewmh`.
    supporting_window: Option<Window>,
    /// Whether this instance actually initialized and owns the EWMH root
    /// properties. A rejected second instance fails before `init_ewmh`, and
    /// its cleanup must never delete the running WM's properties.
    ewmh_owned: bool,
}

/// x11rb-backed implementation of [`DpmsBackend`].
struct X11Dpms<'a> {
    conn: &'a RustConnection,
}

impl DpmsBackend for X11Dpms<'_> {
    fn available(&mut self) -> bool {
        let cookie = match self
            .conn
            .query_extension(dpms::X11_EXTENSION_NAME.as_bytes())
        {
            Ok(cookie) => cookie,
            Err(err) => {
                tracing::debug!(%err, "DPMS extension query failed");
                return false;
            }
        };
        match cookie.reply() {
            Ok(reply) => reply.present,
            Err(err) => {
                tracing::debug!(%err, "DPMS extension query failed");
                false
            }
        }
    }

    fn read_state(&mut self) -> Result<DpmsState, String> {
        let timeouts = self
            .conn
            .dpms_get_timeouts()
            .map_err(|err| err.to_string())?
            .reply()
            .map_err(|err| err.to_string())?;
        let info = self
            .conn
            .dpms_info()
            .map_err(|err| err.to_string())?
            .reply()
            .map_err(|err| err.to_string())?;
        Ok(DpmsState {
            enabled: info.state,
            standby_after: timeouts.standby_timeout,
            suspend_after: timeouts.suspend_timeout,
            off_after: timeouts.off_timeout,
        })
    }

    fn set_timeouts(&mut self, standby: u16, suspend: u16, off: u16) -> Result<(), String> {
        self.conn
            .dpms_set_timeouts(standby, suspend, off)
            .map_err(|err| err.to_string())?
            .check()
            .map_err(|err| err.to_string())
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let cookie = if enabled {
            self.conn.dpms_enable()
        } else {
            self.conn.dpms_disable()
        }
        .map_err(|err| err.to_string())?;
        cookie.check().map_err(|err| err.to_string())
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        // Run the same central cleanup if the backend is dropped without a
        // completed `run()` shutdown (startup error, transport loss, panic).
        // It is idempotent; `Done` means every resource was already released.
        if self.shutdown_state != ShutdownState::Done {
            self.shutdown_cleanup();
        }
    }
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
        let depth = screen_info.root_depth;
        let visual = screen_info.root_visual;

        let mut backend = Self {
            conn,
            session: Arc::new(Mutex::new(Session::new(screen_rect))),
            root,
            atoms: Atoms {
                // Core atoms need no interning; these two do.
                wm_name: AtomEnum::WM_NAME.into(),
                net_wm_name: 0,
                utf8_string: 0,
                wm_protocols: 0,
                delete_window: 0,
                wm_transient_for: 0,
                // EWMH workspace atoms
                net_number_of_desktops: 0,
                net_current_desktop: 0,
                net_desktop_names: 0,
                net_wm_desktop: 0,
                // EWMH root window atoms
                net_supported: 0,
                net_supporting_wm_check: 0,
                net_active_window: 0,
                net_client_list: 0,
                // EWMH state atoms
                net_wm_state: 0,
                net_wm_state_fullscreen: 0,
                net_wm_state_demands_attention: 0,
                // Strut atoms (for dock/panel detection)
                net_wm_strut: 0,
                net_wm_strut_partial: 0,
            },
            default_colormap,
            depth,
            visual,
            config: Config::default(),
            config_paths: None,
            reload_signal: None,
            seen_generation: 0,
            keyboard: None,
            installed_grabs: Vec::new(),
            installed_button_grabs: Vec::new(),
            spawned: Vec::new(),
            wakeup: None,
            wakeup_reader: None,
            session_token: None,
            persister: None,
            pending_state: None,
            intentional_unmaps: std::collections::HashMap::new(),
            action_receiver: None,
            monitors: Vec::new(),
            screen_rect,
            strut_windows: HashMap::new(),
            focus_border_pixel: None,
            unfocus_border_pixel: None,
            cursor_image_path: None,
            custom_cursor: None,
            applied_windows: HashMap::new(),
            published_client_list: None,
            published_window_desktops: HashMap::new(),
            published_active_window: None,
            power: PowerController::default(),
            shutdown_state: ShutdownState::Idle,
            exit_dialog: None,
            suppressed_button: None,
            supporting_window: None,
            ewmh_owned: false,
        };
        backend.resolve_atoms();

        // Create the wakeup mechanism (Unix socket pair for polling).
        #[cfg(unix)]
        {
            let (wakeup, reader) = Wakeup::new().map_err(|e| {
                X11BackendError::SingleInstanceProperty(format!("wakeup creation failed: {e}"))
            })?;
            backend.wakeup = Some(wakeup);
            backend.wakeup_reader = Some(Arc::new(std::sync::Mutex::new(reader)));
        }
        #[cfg(not(unix))]
        {
            backend.wakeup = Some(Wakeup);
        }

        // The root background is applied by `set_config`/`apply_appearance`
        // after this instance has claimed the display. Doing it here would
        // let a rejected second WM overwrite the running WM's root background.

        // Detect monitors via RandR
        backend.detect_monitors();

        tracing::debug!(?screen_rect, root, "connected to X server");
        Ok(backend)
    }

    /// Set a solid background color on the root window.
    ///
    /// Uses the color from `[appearance] background_color` if configured,
    /// otherwise uses the documented model default (`#1e1e2e`). A failed
    /// color allocation or X11 request leaves the previous usable background
    /// in place.
    fn set_root_background(&mut self) {
        let defaults = AppearanceConfig::default();
        let bg_color = self
            .config
            .appearance
            .as_ref()
            .and_then(|appearance| appearance.background_color.as_deref())
            .or(defaults.background_color.as_deref())
            .unwrap_or("#1e1e2e");

        let Some(pixel) = self.alloc_color_pixel(bg_color) else {
            tracing::warn!(
                color = bg_color,
                "could not allocate the root background color"
            );
            return;
        };

        let aux = ChangeWindowAttributesAux::new().background_pixel(pixel);
        match self.conn.change_window_attributes(self.root, &aux) {
            Ok(cookie) => match cookie.check() {
                Ok(()) => {
                    self.clear_root_background();
                }
                Err(err) => {
                    tracing::warn!(color = bg_color, %err, "could not set the root background color");
                }
            },
            Err(err) => {
                tracing::warn!(color = bg_color, %err, "could not send the root background color");
            }
        }
    }

    /// Repaint the root with its current background color.
    ///
    /// Changing the root window's background attribute does not repaint pixels
    /// that the server has already materialized. `ClearArea` forces that
    /// repaint without generating expose events. Very large virtual desktops
    /// are cleared in protocol-sized tiles because `ClearArea` uses 16-bit
    /// dimensions.
    fn clear_root_background(&self) {
        let width = self.screen_rect.width;
        let height = self.screen_rect.height;
        if width == 0 || height == 0 {
            return;
        }
        const TILE: u32 = u16::MAX as u32;
        for y in (0..height).step_by(TILE as usize) {
            let tile_height = TILE.min(height - y);
            for x in (0..width).step_by(TILE as usize) {
                let tile_width = TILE.min(width - x);
                match self.conn.clear_area(
                    false,
                    self.root,
                    x as i16,
                    y as i16,
                    tile_width as u16,
                    tile_height as u16,
                ) {
                    Ok(cookie) => {
                        if let Err(err) = cookie.check() {
                            tracing::warn!(%err, "could not repaint the root background");
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "could not send the root-background repaint");
                    }
                }
            }
        }
    }

    /// Allocate a configured hex color and return its X11 pixel value.
    ///
    /// Returns `None` if the color is malformed or cannot be allocated in the
    /// root window's default colormap.
    fn alloc_color_pixel(&self, color: &str) -> Option<u32> {
        let (red, green, blue) = parse_hex_color(color)?;
        self.conn
            .alloc_color(self.default_colormap, red, green, blue)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.pixel)
    }

    /// Open a cursor image and determine its format from the file content.
    fn open_cursor_image_reader(
        path: &str,
    ) -> Result<image::ImageReader<BufReader<std::fs::File>>, X11BackendError> {
        let file = std::fs::File::open(path).map_err(|err| {
            X11BackendError::Appearance(format!("cannot open cursor image: {err}"))
        })?;
        image::ImageReader::new(BufReader::new(file))
            .with_guessed_format()
            .map_err(|err| {
                X11BackendError::Appearance(format!("cannot inspect cursor image: {err}"))
            })
    }

    /// Load an image and install it as the X11 cursor.
    ///
    /// The core X11 cursor protocol accepts two depth-one bitmaps: a source
    /// bitmap (foreground versus background pixels) and a shape mask. RGBA
    /// `ZPixmap` bytes are therefore *not* uploaded to either pixmap. The PNG
    /// is reduced to those two bitmaps, with the alpha channel defining the
    /// visible shape. The cursor hotspot is (0, 0).
    ///
    /// Returns an error if the file cannot be read, decoded, or the cursor
    /// cannot be created. The previous cursor remains installed on every
    /// failure path.
    fn set_cursor_from_image(&mut self, path: &str) -> Result<(), X11BackendError> {
        // Read the dimensions before decoding the pixels. This rejects an
        // oversized image without first allocating the full RGBA buffer.
        let reader = Self::open_cursor_image_reader(path)?;
        let (width, height) = reader.into_dimensions().map_err(|err| {
            X11BackendError::Appearance(format!("cannot read cursor image dimensions: {err}"))
        })?;
        Self::validate_cursor_dimensions(width, height)?;

        // Decode from the file content rather than from its extension. The
        // configured path need not end in `.png`, and a valid PNG with another
        // suffix must still work. The second reader keeps the dimension probe
        // allocation-free.
        let img = Self::open_cursor_image_reader(path)?
            .decode()
            .map_err(|err| {
                X11BackendError::Appearance(format!("cannot decode cursor image: {err}"))
            })?
            .into_rgba8();
        let (decoded_width, decoded_height) = img.dimensions();
        if decoded_width != width || decoded_height != height {
            return Err(X11BackendError::Appearance(
                "cursor image dimensions changed while it was being decoded".to_string(),
            ));
        }
        if !img.pixels().any(|pixel| pixel[3] != 0) {
            return Err(X11BackendError::Appearance(
                "cursor image is completely transparent".to_string(),
            ));
        }

        let rgba = img.as_raw();
        // Every XID is allocated by this connection. Fixed XIDs can collide
        // with another resource and are not tied to the X server's range.
        let cursor_id = Cursor::from(self.conn.generate_id().map_err(|err| {
            X11BackendError::Appearance(format!("cannot allocate cursor ID: {err}"))
        })?);
        let bitmaps = create_cursor_bitmap_pixmaps(&self.conn, self.root, width, height, rgba)?;

        let request_error = |err: x11rb::errors::ConnectionError| {
            X11BackendError::Appearance(format!("could not send X11 cursor request: {err}"))
        };
        let reply_error = |err: ReplyError| {
            X11BackendError::Appearance(format!("X11 cursor request failed: {err}"))
        };
        let create_result = self
            .conn
            .create_cursor(
                cursor_id,
                bitmaps.source(),
                bitmaps.mask(),
                0xffff,
                0xffff,
                0xffff,
                0x0000,
                0x0000,
                0x0000,
                0,
                0,
            )
            .map_err(request_error)
            .and_then(|cookie| cookie.check().map_err(reply_error));
        if let Err(err) = create_result {
            bitmaps.free(&self.conn);
            return Err(err);
        }

        // The X server copies the bitmap data when it creates the cursor, so
        // the temporary pixmaps and graphics contexts can now be released.
        bitmaps.free(&self.conn);
        if let Err(err) =
            Self::install_cursor(&self.conn, self.root, &mut self.custom_cursor, cursor_id)
        {
            free_cursor_checked(&self.conn, cursor_id);
            return Err(err);
        }

        Ok(())
    }

    /// Validate cursor dimensions before decoding or converting them to X11's
    /// 16-bit request fields.
    fn validate_cursor_dimensions(width: u32, height: u32) -> Result<(), X11BackendError> {
        if width == 0 || height == 0 {
            return Err(X11BackendError::Appearance(
                "cursor image is empty".to_string(),
            ));
        }
        if width > MAX_CURSOR_WIDTH || height > MAX_CURSOR_HEIGHT {
            return Err(X11BackendError::Appearance(format!(
                "cursor image is too large ({}x{}); maximum is {MAX_CURSOR_WIDTH}x{MAX_CURSOR_HEIGHT}",
                width, height
            )));
        }
        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_CURSOR_PIXELS {
            return Err(X11BackendError::Appearance(format!(
                "cursor image has too many pixels ({pixels}); maximum is {MAX_CURSOR_PIXELS}"
            )));
        }
        u16::try_from(width).map_err(|_| {
            X11BackendError::Appearance("cursor width exceeds X11 limits".to_string())
        })?;
        u16::try_from(height).map_err(|_| {
            X11BackendError::Appearance("cursor height exceeds X11 limits".to_string())
        })?;
        Ok(())
    }

    /// Install a newly created cursor on the root window and retire the old
    /// custom cursor only after the root points at the replacement.
    fn install_cursor(
        conn: &RustConnection,
        root: Window,
        custom_cursor: &mut Option<Cursor>,
        cursor: Cursor,
    ) -> Result<(), X11BackendError> {
        let aux = ChangeWindowAttributesAux::new().cursor(cursor);
        conn.change_window_attributes(root, &aux)
            .map_err(|err| {
                X11BackendError::Appearance(format!("could not send cursor installation: {err}"))
            })?
            .check()
            .map_err(|err| {
                X11BackendError::Appearance(format!("could not install cursor: {err}"))
            })?;

        if let Some(previous) = custom_cursor.replace(cursor) {
            free_cursor_checked(conn, previous);
        }
        Ok(())
    }

    /// Restore the X server's default root cursor and free the custom cursor.
    fn reset_cursor_to_default(&mut self) -> Result<(), X11BackendError> {
        // `None` is the root window's initial cursor attribute. On the root it
        // selects the server's normal pointer instead of hiding the pointer.
        let aux = ChangeWindowAttributesAux::new().cursor(Cursor::from(NONE));
        self.conn
            .change_window_attributes(self.root, &aux)
            .map_err(|err| {
                X11BackendError::Appearance(format!("could not send default-cursor reset: {err}"))
            })?
            .check()
            .map_err(|err| {
                X11BackendError::Appearance(format!("could not restore the default cursor: {err}"))
            })?;

        if let Some(previous) = self.custom_cursor.take() {
            free_cursor_checked(&self.conn, previous);
        }
        Ok(())
    }

    /// Handle to the shared session, for the IPC server to report on.
    pub fn session_handle(&self) -> Arc<Mutex<Session>> {
        Arc::clone(&self.session)
    }

    /// Get a wakeup callback for the IPC thread.
    /// The IPC thread uses this to wake up the event loop after a config reload.
    pub fn wakeup_sender(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.wakeup
            .clone()
            .map(|w| Arc::new(move || w.wake()) as Arc<dyn Fn() + Send + Sync>)
    }

    /// Set the receiver for X11 actions from the IPC thread.
    pub fn set_action_receiver(&mut self, receiver: std::sync::mpsc::Receiver<X11Action>) {
        self.action_receiver = Some(receiver);
    }

    /// Install a config: remember it, grab its keybindings on the root window,
    /// and start watching for reloads on the shared signal.
    ///
    /// Called once during startup (before the event loop starts, so the first
    /// key press is already covered) and again whenever a reload arrives.
    ///
    /// A config that yields no single usable grab is still accepted: an
    /// unknown key name or a keycode that this keyboard does not produce only
    /// disables that one binding (see [`Self::refresh_key_grabs`]).
    pub fn set_config(
        &mut self,
        config: Config,
        config_paths: Option<ConfigPaths>,
        reload_signal: Option<Arc<ReloadSignal>>,
    ) {
        self.config = config;
        self.config_paths = config_paths;
        self.reload_signal = reload_signal;
        self.seen_generation = self
            .reload_signal
            .as_ref()
            .map_or(0, |signal| signal.generation());
        self.apply_layout_policy();
        self.refresh_key_grabs();

        // Apply appearance settings from the new config.
        self.apply_appearance();
        self.apply_power();
    }

    /// Apply the `[power]` DPMS settings from the current config.
    ///
    /// Called on startup and on every successful reload. Errors (missing
    /// extension, protocol failures) are logged and never fatal.
    fn apply_power(&mut self) {
        let power = self.config.power.clone();
        {
            let mut dpms = X11Dpms { conn: &self.conn };
            self.power.apply(power.as_ref(), &mut dpms);
        }
        if let Err(err) = self.conn.flush() {
            tracing::warn!(%err, "could not flush DPMS requests");
        }
    }

    /// Apply appearance settings (border colors, background, cursor) from the
    /// current config. Called on startup and on every config reload.
    ///
    /// Failures are logged, not fatal — a broken color or missing image just
    /// means the previous appearance stays in effect.
    fn apply_appearance(&mut self) {
        // Copy out config values first, so we can make mutable calls on self
        // without borrow conflicts. Missing appearance values use the model
        // defaults: a removed `[appearance]` section therefore resets the
        // previous colors instead of leaving stale values active.
        let (focus_color, unfocus_color, cursor_path) = {
            let defaults = AppearanceConfig::default();
            let appearance = self.config.appearance.as_ref();
            (
                appearance
                    .and_then(|appearance| appearance.focus_border_color.as_deref())
                    .or(defaults.focus_border_color.as_deref())
                    .unwrap_or("#78a9ff")
                    .to_string(),
                appearance
                    .and_then(|appearance| appearance.unfocused_border_color.as_deref())
                    .or(defaults.unfocused_border_color.as_deref())
                    .unwrap_or("#333333")
                    .to_string(),
                appearance
                    .and_then(|appearance| appearance.cursor_image.as_deref())
                    .map(ToOwned::to_owned),
            )
        };

        // Cache border color pixels for use in apply_layout(). If allocation
        // fails, retain the previous pixel value rather than replacing a
        // working border with an arbitrary fallback.
        match self.alloc_color_pixel(&focus_color) {
            Some(pixel) => self.focus_border_pixel = Some(pixel),
            None => tracing::warn!(
                color = focus_color,
                "could not allocate the focused-border color; keeping the previous color"
            ),
        }
        match self.alloc_color_pixel(&unfocus_color) {
            Some(pixel) => self.unfocus_border_pixel = Some(pixel),
            None => tracing::warn!(
                color = unfocus_color,
                "could not allocate the unfocused-border color; keeping the previous color"
            ),
        }

        // Re-apply root background color.
        self.set_root_background();

        match cursor_path {
            Some(path) if self.cursor_image_path.as_deref() != Some(path.as_str()) => {
                match self.set_cursor_from_image(&path) {
                    Ok(()) => {
                        self.cursor_image_path = Some(path.clone());
                        tracing::info!(path = %path, "loaded cursor image");
                    }
                    Err(err) => {
                        // The previous custom cursor (or the X11 default when
                        // there was none) remains installed and usable.
                        tracing::warn!(path, %err, "failed to load cursor image");
                    }
                }
            }
            Some(_) => {}
            None if self.cursor_image_path.is_some() => {
                match self.reset_cursor_to_default() {
                    Ok(()) => {
                        self.cursor_image_path = None;
                        tracing::info!("reset cursor to the X11 default");
                    }
                    Err(err) => {
                        // Keep tracking the custom cursor so a later reload can
                        // retry the reset instead of silently forgetting it.
                        tracing::warn!(%err, "failed to reset cursor to the X11 default");
                    }
                }
            }
            None => {}
        }

        // Border attributes live on the managed windows, so a reload must
        // re-run the layout pass to make newly configured colors observable.
        self.apply_layout();
    }

    /// Apply the configured split policy to the live session.
    ///
    /// Existing trees keep their structure; only future tiled insertions use
    /// the new orientation.
    fn apply_layout_policy(&mut self) {
        let orientation = split_orientation(self.config.layout.split);
        self.sess().set_split_orientation(orientation);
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

    // -----------------------------------------------------------------------
    // Crash recovery: session token, state file, startup takeover
    // -----------------------------------------------------------------------

    /// Prepare crash recovery with the state file at `path`.
    ///
    /// Establishes the X-session token on the root window, starts the
    /// background writer and reads the persisted state (if any). A missing,
    /// corrupt, oversized or foreign state file only logs a warning: the WM
    /// always starts.
    ///
    /// Call after [`Self::subscribe`] and before
    /// [`Self::adopt_existing_windows`].
    pub fn prepare_persistence(&mut self, path: PathBuf) {
        match self.claim_session_token() {
            Ok(token) => self.session_token = Some(token),
            Err(err) => {
                // Without a token we cannot distinguish X sessions, so
                // restoring would risk adopting foreign window ids. Disable
                // persistence, keep the WM fully usable.
                tracing::warn!(
                    %err,
                    "no X session token; crash recovery is disabled for this run"
                );
                return;
            }
        }

        match Persister::start(path.clone()) {
            Ok(persister) => self.persister = Some(persister),
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    %err,
                    "could not start the state writer; the WM keeps running without persistence"
                );
                return;
            }
        }

        if let Some(state) = persist::load_or_quarantine(&path) {
            if Some(state.session_token.as_str()) == self.session_token.as_deref() {
                self.pending_state = Some(state);
            } else {
                // The file belongs to a different X server: the window ids in
                // it are meaningless here. Keep it (the first state write
                // replaces it) and start with fresh tiling.
                tracing::info!(
                    path = %path.display(),
                    "persisted state belongs to a different X session; ignoring it"
                );
            }
        }
    }

    /// Read the session token from the root window or create a fresh one.
    ///
    /// The property lives as long as the X server, which is exactly the scope
    /// in which window ids are unique. A malformed or missing property is
    /// replaced by a new random token.
    fn claim_session_token(&self) -> Result<String, X11BackendError> {
        let atom = self
            .conn
            .intern_atom(false, SESSION_TOKEN_ATOM_NAME.as_bytes())
            .map_err(|err| X11BackendError::SessionToken(err.to_string()))?
            .reply()
            .map_err(|err| X11BackendError::SessionToken(err.to_string()))?
            .atom;

        if let Some(token) = self.read_root_string(atom)
            && is_valid_session_token(&token)
        {
            tracing::debug!(token = %token, "using the existing X session token");
            return Ok(token);
        }

        let token = generate_session_token();
        self.conn
            .change_property(
                PropMode::REPLACE,
                self.root,
                atom,
                AtomEnum::STRING,
                8,
                token.len() as u32,
                token.as_bytes(),
            )
            .map_err(|err| X11BackendError::SessionToken(err.to_string()))?
            .check()
            .map_err(|err| X11BackendError::SessionToken(err.to_string()))?;
        tracing::debug!(token = %token, "created a new X session token");
        Ok(token)
    }

    /// Read a small string property from the root window.
    fn read_root_string(&self, atom: u32) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::STRING, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 8 || reply.value.len() > 64 {
            return None;
        }
        String::from_utf8(reply.value)
            .ok()
            .map(|text| text.trim().to_owned())
    }

    /// Take over the windows that already exist on the display.
    ///
    /// Must run **after** [`Self::subscribe`] installed `SUBSTRUCTURE_REDIRECT`:
    /// a window mapped concurrently is then either in the scan or arrives as a
    /// `MapRequest`, never in neither. Duplicates are harmless because
    /// [`Session::manage`] is idempotent for an already managed window.
    ///
    /// With a matching snapshot (valid session token), the saved trees for all
    /// workspaces are rebuilt for the windows that still exist; unknown windows
    /// are inserted afterwards as normal new windows. Non-viewable windows
    /// (on hidden workspaces) are included in the scan and adopted because the
    /// snapshot knows about them.
    ///
    /// **Without a usable snapshot**, only **viewable** (mapped) windows are
    /// adopted. Withdrawn (unmapped) windows are ignored — they stay unmanaged
    /// and are not mapped by the WM. This covers "crashed before the state file
    /// was written" as well as the first start on a display with pre-existing
    /// withdrawn windows.
    ///
    /// Windows on hidden workspaces are not viewable (they're unmapped), so we
    /// include them in the scan by checking for any top-level window that is
    /// not override-redirect and not input-only, regardless of map state. The
    /// map state is recorded and used to decide whether to adopt when there's
    /// no snapshot.
    pub fn adopt_existing_windows(&mut self) {
        let children = match self.conn.query_tree(self.root) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply.children,
                Err(err) => {
                    tracing::warn!(%err, "startup window scan failed; no windows adopted");
                    Vec::new()
                }
            },
            Err(err) => {
                tracing::warn!(%err, "startup window scan failed; no windows adopted");
                Vec::new()
            }
        };

        let mut scanned: Vec<(Window, String, bool)> = Vec::new(); // (window, title, is_viewable)
        for window in children {
            let attributes = match self
                .conn
                .get_window_attributes(window)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            {
                Some(attributes) => attributes,
                // The window disappeared between QueryTree and the attribute
                // request: perfectly normal during startup.
                None => continue,
            };
            if attributes.override_redirect || attributes.class == WindowClass::INPUT_ONLY {
                continue;
            }
            let is_viewable = attributes.map_state == x11rb::protocol::xproto::MapState::VIEWABLE;
            let title = self.window_title(window).unwrap_or_default();
            scanned.push((window, title, is_viewable));
        }

        let screen = self.sess().screen();
        let existing: HashSet<WindowId> = scanned.iter().map(|(w, _, _)| WindowId(*w)).collect();
        let existing_u32: HashSet<u32> = existing.iter().map(|w| w.0).collect();
        tracing::debug!(
            ?existing,
            "adopt_existing_windows: existing windows from QueryTree"
        );

        let pending = self.pending_state.take();
        let restored = pending.and_then(|state| {
            if Some(state.session_token.as_str()) != self.session_token.as_deref() {
                return None;
            }
            // Restore all workspaces from the persisted state (v3 format)
            match Session::from_snapshots(
                state.workspaces,
                state.current_workspace,
                screen,
                &existing_u32,
            ) {
                Ok(session) => Some(session),
                Err(err) => {
                    tracing::warn!(%err, "persisted state could not be restored; tiling fresh");
                    None
                }
            }
        });

        let _has_valid_snapshot = restored.is_some();
        let mut session = match restored {
            Some(session) => session,
            None => Session::new(screen),
        };
        // Adoption may replace the session with a restored one, so reapply the
        // active config's split policy before any newly discovered window is
        // inserted.
        session.set_split_orientation(split_orientation(self.config.layout.split));
        let workspace_numbers = session.workspace_numbers();
        tracing::debug!(?workspace_numbers, "restored session workspace numbers");
        for ws_num in &workspace_numbers {
            let managed = session.managed_ids_on_workspace(*ws_num);
            tracing::debug!(ws_num, ?managed, "restored session managed windows");
        }
        let restored_windows: usize = workspace_numbers
            .iter()
            .map(|n| session.managed_ids_on_workspace(*n).len())
            .sum();

        // With a valid snapshot, we adopt:
        // - All viewable windows (new or restored)
        // - Non-viewable windows that were restored from the snapshot (already managed)
        // Without a snapshot, we only adopt viewable windows — withdrawn windows
        // are not managed.
        for (window, title, is_viewable) in &scanned {
            if session.is_managed(*window) {
                session.set_title(*window, title.clone());
                continue;
            }
            if !*is_viewable {
                // Non-viewable window not in snapshot: skip it. It stays
                // unmanaged and the WM doesn't map it.
                continue;
            }
            // New viewable window: manage it on the current workspace.
            if let Err(err) = session.manage(*window, title.clone()) {
                tracing::warn!(window, %err, "could not adopt an existing window");
            }
        }

        // Map all windows on the current workspace, leave others unmapped
        let current_ws = session.current_workspace();
        for (window, _, _) in &scanned {
            if session.window_workspace(*window) == Some(current_ws) {
                let _ = self.conn.map_window(*window);
            } else {
                // Windows on other workspaces stay unmapped (they were unmapped
                // when the WM crashed, or they're new)
                let _ = self.conn.unmap_window(*window);
            }
        }

        let managed: usize = session
            .workspace_numbers()
            .iter()
            .map(|n| session.managed_ids_on_workspace(*n).len())
            .sum();
        // Publish the restored session (with the restored tree) to the shared mutex
        *self.sess() = session;
        // Adopt the current EWMH states of every managed window. This covers
        // windows that were already demanding attention before the WM started.
        let managed_windows: Vec<Window> = {
            let session = self.sess();
            session
                .workspace_numbers()
                .into_iter()
                .flat_map(|number| session.managed_ids_on_workspace(number))
                .collect()
        };
        for window in managed_windows {
            self.watch_managed_window_properties(window);
            let _ = self.sync_window_ewmh_state(window);
        }
        self.update_desktop_count_and_names();
        self.update_current_desktop();
        self.apply_layout();
        if let Err(err) = self.conn.flush() {
            tracing::error!(%err, "failed to flush the restored layout to the X server");
        }
        tracing::info!(
            scanned = scanned.len(),
            restored = restored_windows,
            managed,
            "startup window takeover complete"
        );
        // Scan for struts on all existing windows (including override-redirect docks/panels)
        self.adopt_existing_strut_windows();
    }

    /// Snapshot the session and hand it to the background writer.
    ///
    /// Called after every change to the tree or focus (all of them funnel
    /// through [`Self::apply_layout`]). Never blocks and never fails the event
    /// loop; a disk problem is the writer thread's concern.
    fn persist_state(&self) {
        let (Some(persister), Some(token)) = (&self.persister, &self.session_token) else {
            return;
        };
        let state = {
            let session = self.sess();
            let workspaces = match session.snapshot_all() {
                Ok(workspaces) => workspaces,
                Err(err) => {
                    tracing::warn!(%err, "could not snapshot the session; state file left untouched");
                    return;
                }
            };
            PersistedStateV4 {
                version: STATE_VERSION,
                session_token: token.clone(),
                current_workspace: session.current_workspace(),
                workspaces,
            }
        };
        persister.request(state);
    }

    /// Resolve the atoms that are not part of core X11. A failure here only
    /// degrades features; it is never fatal.
    fn resolve_atoms(&mut self) {
        self.atoms.net_wm_name = self.intern_atom("_NET_WM_NAME", true);
        self.atoms.utf8_string = self.intern_atom("UTF8_STRING", false);
        self.atoms.wm_protocols = self.intern_atom("WM_PROTOCOLS", false);
        self.atoms.delete_window = self.intern_atom(WM_DELETE_WINDOW_NAME, false);
        self.atoms.wm_transient_for = self.intern_atom("WM_TRANSIENT_FOR", false);
        // EWMH workspace atoms — create if they don't exist
        self.atoms.net_number_of_desktops = self.intern_atom("_NET_NUMBER_OF_DESKTOPS", false);
        tracing::debug!(
            net_number_of_desktops = self.atoms.net_number_of_desktops,
            "interned _NET_NUMBER_OF_DESKTOPS"
        );
        self.atoms.net_current_desktop = self.intern_atom("_NET_CURRENT_DESKTOP", false);
        tracing::debug!(
            net_current_desktop = self.atoms.net_current_desktop,
            "interned _NET_CURRENT_DESKTOP"
        );
        self.atoms.net_desktop_names = self.intern_atom("_NET_DESKTOP_NAMES", false);
        tracing::debug!(
            net_desktop_names = self.atoms.net_desktop_names,
            "interned _NET_DESKTOP_NAMES"
        );
        self.atoms.net_wm_desktop = self.intern_atom("_NET_WM_DESKTOP", false);
        tracing::debug!(
            net_wm_desktop = self.atoms.net_wm_desktop,
            "interned _NET_WM_DESKTOP"
        );
        // EWMH root window atoms — create if they don't exist
        self.atoms.net_supported = self.intern_atom("_NET_SUPPORTED", false);
        tracing::debug!(
            net_supported = self.atoms.net_supported,
            "interned _NET_SUPPORTED"
        );
        self.atoms.net_supporting_wm_check = self.intern_atom("_NET_SUPPORTING_WM_CHECK", false);
        tracing::debug!(
            net_supporting_wm_check = self.atoms.net_supporting_wm_check,
            "interned _NET_SUPPORTING_WM_CHECK"
        );
        self.atoms.net_active_window = self.intern_atom("_NET_ACTIVE_WINDOW", false);
        tracing::debug!(
            net_active_window = self.atoms.net_active_window,
            "interned _NET_ACTIVE_WINDOW"
        );
        self.atoms.net_client_list = self.intern_atom("_NET_CLIENT_LIST", false);
        tracing::debug!(
            net_client_list = self.atoms.net_client_list,
            "interned _NET_CLIENT_LIST"
        );
        // EWMH state atoms — create if they don't exist
        self.atoms.net_wm_state = self.intern_atom("_NET_WM_STATE", false);
        tracing::debug!(
            net_wm_state = self.atoms.net_wm_state,
            "interned _NET_WM_STATE"
        );
        self.atoms.net_wm_state_fullscreen = self.intern_atom("_NET_WM_STATE_FULLSCREEN", false);
        tracing::debug!(
            net_wm_state_fullscreen = self.atoms.net_wm_state_fullscreen,
            "interned _NET_WM_STATE_FULLSCREEN"
        );
        self.atoms.net_wm_state_demands_attention =
            self.intern_atom("_NET_WM_STATE_DEMANDS_ATTENTION", false);
        tracing::debug!(
            net_wm_state_demands_attention = self.atoms.net_wm_state_demands_attention,
            "interned _NET_WM_STATE_DEMANDS_ATTENTION"
        );
        // Strut atoms (for dock/panel detection)
        self.atoms.net_wm_strut = self.intern_atom("_NET_WM_STRUT", false);
        tracing::debug!(
            net_wm_strut = self.atoms.net_wm_strut,
            "interned _NET_WM_STRUT"
        );
        self.atoms.net_wm_strut_partial = self.intern_atom("_NET_WM_STRUT_PARTIAL", false);
        tracing::debug!(
            net_wm_strut_partial = self.atoms.net_wm_strut_partial,
            "interned _NET_WM_STRUT_PARTIAL"
        );
    }

    fn intern_atom(&self, name: &str, only_if_exists: bool) -> u32 {
        self.conn
            .intern_atom(only_if_exists, name.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom)
            .unwrap_or(0)
    }

    /// Initialize EWMH root window properties.
    ///
    /// This sets up `_NET_SUPPORTED`, `_NET_SUPPORTING_WM_CHECK`, and
    /// `_NET_ACTIVE_WINDOW` on the root window. It also creates a supporting
    /// WM check window (a child of the root) as required by the EWMH spec.
    /// Call this after `subscribe()` has installed `SUBSTRUCTURE_REDIRECT`.
    pub fn init_ewmh(&mut self) {
        self.ewmh_owned = true;
        tracing::debug!(
            net_supported = self.atoms.net_supported,
            net_supporting_wm_check = self.atoms.net_supporting_wm_check,
            net_active_window = self.atoms.net_active_window,
            "init_ewmh called"
        );
        // Create a supporting WM check window (a child of the root)
        // This window identifies us as the running window manager.
        let supporting_window = if self.atoms.net_supporting_wm_check != 0 {
            self.conn.generate_id().unwrap_or_default()
        } else {
            0
        };

        if supporting_window != 0 {
            // Create the supporting window as a child of the root with
            // override_redirect so it doesn't appear in normal window lists
            // and isn't managed by the WM.
            let aux = x11rb::protocol::xproto::CreateWindowAux::new().override_redirect(1);
            let _ = self.conn.create_window(
                self.depth,
                supporting_window,
                self.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                self.visual,
                &aux,
            );
            // Map it so it exists (required by EWMH)
            let _ = self.conn.map_window(supporting_window);

            // Remember the helper window so shutdown can destroy it and no
            // stale supporting check survives this WM instance.
            self.supporting_window = Some(supporting_window);

            // Set _NET_SUPPORTING_WM_CHECK on the root window to point to our window
            let data = supporting_window.to_ne_bytes();
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                self.root,
                self.atoms.net_supporting_wm_check,
                AtomEnum::WINDOW,
                32,
                1,
                &data,
            );

            // Also set _NET_SUPPORTING_WM_CHECK on the supporting window itself
            // (EWMH requires it to point to itself)
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                supporting_window,
                self.atoms.net_supporting_wm_check,
                AtomEnum::WINDOW,
                32,
                1,
                &data,
            );

            // Set the WM name on the supporting window
            let wm_name = b"i3neu";
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                supporting_window,
                self.atoms.wm_name,
                AtomEnum::STRING,
                8,
                wm_name.len() as u32,
                wm_name,
            );
            if self.atoms.net_wm_name != 0 && self.atoms.utf8_string != 0 {
                let _ = self.conn.change_property(
                    PropMode::REPLACE,
                    supporting_window,
                    self.atoms.net_wm_name,
                    self.atoms.utf8_string,
                    8,
                    wm_name.len() as u32,
                    wm_name,
                );
            }
        }

        // Set _NET_SUPPORTED on the root window with the list of atoms we support
        if self.atoms.net_supported != 0 {
            let supported_atoms = self.build_supported_atoms_list();
            if !supported_atoms.is_empty() {
                let data: Vec<u8> = supported_atoms
                    .iter()
                    .flat_map(|atom| atom.to_ne_bytes())
                    .collect();
                let _ = self.conn.change_property(
                    PropMode::REPLACE,
                    self.root,
                    self.atoms.net_supported,
                    AtomEnum::ATOM,
                    32,
                    supported_atoms.len() as u32,
                    &data,
                );
            }
        }

        // Set _NET_ACTIVE_WINDOW to 0 initially (no active window)
        if self.atoms.net_active_window != 0 {
            let data = 0u32.to_ne_bytes();
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                self.root,
                self.atoms.net_active_window,
                AtomEnum::WINDOW,
                32,
                1,
                &data,
            );
        }

        // Initialize desktop count and names (workspace 1)
        self.update_desktop_count_and_names();
        self.update_current_desktop();
        self.update_client_list();

        // Flush to ensure all properties are set
        let _ = self.conn.flush();
    }

    /// Build the list of EWMH atoms that this WM supports.
    fn build_supported_atoms_list(&self) -> Vec<u32> {
        let mut atoms = Vec::new();
        // Core EWMH atoms
        if self.atoms.net_supported != 0 {
            atoms.push(self.atoms.net_supported);
        }
        if self.atoms.net_supporting_wm_check != 0 {
            atoms.push(self.atoms.net_supporting_wm_check);
        }
        if self.atoms.net_active_window != 0 {
            atoms.push(self.atoms.net_active_window);
        }
        if self.atoms.net_client_list != 0 {
            atoms.push(self.atoms.net_client_list);
        }
        if self.atoms.net_number_of_desktops != 0 {
            atoms.push(self.atoms.net_number_of_desktops);
        }
        if self.atoms.net_current_desktop != 0 {
            atoms.push(self.atoms.net_current_desktop);
        }
        if self.atoms.net_desktop_names != 0 {
            atoms.push(self.atoms.net_desktop_names);
        }
        if self.atoms.net_wm_desktop != 0 {
            atoms.push(self.atoms.net_wm_desktop);
        }
        if self.atoms.net_wm_name != 0 {
            atoms.push(self.atoms.net_wm_name);
        }
        if self.atoms.wm_protocols != 0 {
            atoms.push(self.atoms.wm_protocols);
        }
        if self.atoms.delete_window != 0 {
            atoms.push(self.atoms.delete_window);
        }
        // Window-state atoms
        if self.atoms.net_wm_state != 0 {
            atoms.push(self.atoms.net_wm_state);
        }
        if self.atoms.net_wm_state_fullscreen != 0 {
            atoms.push(self.atoms.net_wm_state_fullscreen);
        }
        if self.atoms.net_wm_state_demands_attention != 0 {
            atoms.push(self.atoms.net_wm_state_demands_attention);
        }
        atoms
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
    ///
    /// Key presses need no separate selection: a passive `GrabKey` on the root
    /// window reports them to the grabbing client by itself.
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

    /// Subscribe to RandR events for monitor hotplug detection.
    pub fn subscribe_randr(&self) -> Result<(), ReplyError> {
        self.conn
            .randr_select_input(self.root, NotifyMask::SCREEN_CHANGE)
            .map_err(ReplyError::from)?
            .check()
    }

    /// Detect connected monitors via RandR and update workspace assignments.
    fn detect_monitors(&mut self) {
        // Try to get monitors via the higher-level GetMonitors API (RandR 1.5+)
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.monitors);
        if let Some(monitors) = monitors {
            self.process_monitors(&monitors);
            return;
        }
        // Fallback: use GetScreenResources + GetOutputInfo + GetCrtcInfo
        self.detect_monitors_fallback();
    }

    /// Process monitor info from GetMonitors reply.
    fn process_monitors(&mut self, monitors: &[MonitorInfo]) {
        let mut new_monitors = Vec::new();
        for (i, m) in monitors.iter().enumerate() {
            let rect = Rect::new(m.x as i32, m.y as i32, m.width as u32, m.height as u32);
            let monitor = Monitor {
                output: m.outputs.first().copied().unwrap_or_default(),
                name: m.name,
                primary: m.primary,
                rect,
            };
            tracing::debug!(
                index = i,
                output = ?monitor.output,
                name = ?monitor.name,
                primary = monitor.primary,
                x = m.x,
                y = m.y,
                width = m.width,
                height = m.height,
                "detected monitor"
            );
            new_monitors.push(monitor);
        }
        // Sort monitors by X position (left to right), then Y (top to bottom)
        new_monitors.sort_by_key(|m| (m.rect.x, m.rect.y));
        // Deduplicate monitors with identical geometries (can happen in Xvfb)
        new_monitors.dedup_by(|a, b| a.rect == b.rect);
        self.monitors = new_monitors;
        self.assign_workspaces_to_monitors();
    }

    /// Fallback monitor detection using GetScreenResources.
    fn detect_monitors_fallback(&mut self) {
        let Ok(reply) = self.conn.randr_get_screen_resources_current(self.root) else {
            tracing::warn!("RandR GetScreenResourcesCurrent failed; using single screen");
            return;
        };
        let Ok(resources) = reply.reply() else {
            tracing::warn!("RandR GetScreenResourcesCurrent reply failed; using single screen");
            return;
        };

        let mut new_monitors = Vec::new();
        for (i, &output) in resources.outputs.iter().enumerate() {
            let Ok(output_reply) = self
                .conn
                .randr_get_output_info(output, resources.config_timestamp)
            else {
                continue;
            };
            let Ok(output_info) = output_reply.reply() else {
                continue;
            };
            // Skip disconnected outputs
            if output_info.connection != x11rb::protocol::randr::Connection::CONNECTED {
                continue;
            }
            // Get CRTC info for position and mode
            if output_info.crtc == 0 {
                continue;
            }
            let Ok(crtc_reply) = self
                .conn
                .randr_get_crtc_info(output_info.crtc, resources.config_timestamp)
            else {
                continue;
            };
            let Ok(crtc_info) = crtc_reply.reply() else {
                continue;
            };
            let rect = Rect::new(
                crtc_info.x as i32,
                crtc_info.y as i32,
                crtc_info.width as u32,
                crtc_info.height as u32,
            );
            // Convert output name (Vec<u8>) to atom by interning, or use 0
            let name_atom = if !output_info.name.is_empty() {
                self.conn
                    .intern_atom(false, &output_info.name)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .map(|reply| reply.atom)
                    .unwrap_or(0)
            } else {
                0
            };
            new_monitors.push(Monitor {
                output,
                name: name_atom,
                primary: false, // We don't easily know primary in fallback
                rect,
            });
            let monitor = Monitor {
                output,
                name: name_atom,
                primary: false, // We don't easily know primary in fallback
                rect,
            };
            tracing::debug!(
                index = i,
                output = ?monitor.output,
                name = ?monitor.name,
                x = crtc_info.x,
                y = crtc_info.y,
                width = crtc_info.width,
                height = crtc_info.height,
                "detected monitor (fallback)"
            );
            new_monitors.push(monitor);
        }
        // Sort monitors by X position (left to right), then Y (top to bottom)
        new_monitors.sort_by_key(|m| (m.rect.x, m.rect.y));
        // Deduplicate monitors with identical geometries
        new_monitors.dedup_by(|a, b| a.rect == b.rect);
        self.monitors = new_monitors;
        self.assign_workspaces_to_monitors();
    }

    /// Assign workspaces to monitors: primary monitor gets workspace 1, others in order.
    fn assign_workspaces_to_monitors(&mut self) {
        let mut session = self.sess();

        // Find primary monitor index, if any
        let primary_index = self.monitors.iter().position(|m| m.primary).unwrap_or(0);

        // Assign workspace 1 to primary monitor
        if !self.monitors.is_empty() {
            let primary_monitor = &self.monitors[primary_index];
            session.set_workspace_screen(1, primary_monitor.rect);
            session.set_workspace_monitor(1, primary_index);
            tracing::debug!(
                workspace = 1,
                monitor = primary_index,
                x = primary_monitor.rect.x,
                y = primary_monitor.rect.y,
                width = primary_monitor.rect.width,
                height = primary_monitor.rect.height,
                "assigned workspace 1 to primary monitor"
            );
        }

        // Assign other workspaces to remaining monitors in order
        let mut workspace_num = 2u32;
        for (monitor_index, monitor) in self.monitors.iter().enumerate() {
            if monitor_index == primary_index {
                continue;
            }
            session.set_workspace_screen(workspace_num, monitor.rect);
            session.set_workspace_monitor(workspace_num, monitor_index);
            tracing::debug!(
                workspace = workspace_num,
                monitor = monitor_index,
                x = monitor.rect.x,
                y = monitor.rect.y,
                width = monitor.rect.width,
                height = monitor.rect.height,
                "assigned workspace to monitor"
            );
            workspace_num += 1;
        }

        // For any remaining workspaces without a monitor, use the primary monitor's rect
        // or the default screen if no monitors
        if !self.monitors.is_empty() {
            let primary_monitor_rect = self.monitors[primary_index].rect;
            let workspace_numbers = session.workspace_numbers();
            for ws_num in workspace_numbers {
                if session.workspace_monitor(ws_num).is_none() {
                    session.set_workspace_screen(ws_num, primary_monitor_rect);
                }
            }
        }
        drop(session);
        // Workspace rectangles changed: re-clip the dock reservations.
        self.refresh_struts();
    }

    // -----------------------------------------------------------------------
    // Key grabs
    // -----------------------------------------------------------------------

    /// Read the keyboard mapping and re-grab every binding of the active
    /// config.
    ///
    /// Runs at startup, after every successful config reload, and whenever the
    /// server reports a changed keyboard layout (`MappingNotify`). Key codes
    /// come from `GetKeyboardMapping` and the lock modifiers from
    /// `GetModifierMapping`, so nothing here depends on a hard-coded layout.
    fn refresh_key_grabs(&mut self) {
        let start = Instant::now();
        let facts = match self.read_keyboard_facts() {
            Ok(facts) => facts,
            Err(err) => {
                // Without the mapping no grab can be built. The WM stays fully
                // usable for windows, focus and IPC; only keybindings are
                // unavailable until the layout is read again.
                tracing::error!(%err, "could not read the keyboard mapping; keybindings stay inactive");
                self.keyboard = None;
                return;
            }
        };
        let lock_bits = facts.lock_bits();
        let resolved = keysym::resolve_bindings(&self.config, &facts);

        // Bindings whose key name this keyboard does not know are skipped, one
        // warning each — never fatal, and the rest keep working.
        for binding in &resolved {
            if binding.is_resolved() {
                continue;
            }
            let keys = self
                .config
                .keybindings
                .get(binding.index)
                .map(|binding| binding.keys.clone())
                .unwrap_or_default();
            tracing::warn!(
                index = binding.index,
                keys = %keys,
                "keybinding skipped: unknown key name, it cannot be grabbed on this keyboard"
            );
        }

        let plan = keysym::plan_grabs(&resolved, lock_bits);

        // Only touch the grabs that actually change. Releasing a combination
        // and grabbing it again opens a window in which the server routes a
        // press to the focused client instead of the WM — that press is lost
        // for the keybinding. `MappingNotify` arrives right after startup with
        // an unchanged plan, and a reload normally keeps most combinations, so
        // the difference is usually empty or small.
        let previous = self.installed_grabs.clone();
        let added: Vec<Grab> = plan
            .grabs
            .iter()
            .filter(|grab| !holds_combination(&previous, grab))
            .copied()
            .collect();
        let removed: Vec<Grab> = previous
            .iter()
            .filter(|grab| !holds_combination(&plan.grabs, grab))
            .copied()
            .collect();

        if added.is_empty() && removed.is_empty() {
            tracing::debug!(
                grabs = plan.grabs.len(),
                "keyboard re-read; the grab plan is unchanged"
            );
        } else {
            // Grab first, release afterwards: combinations that stay bound are
            // never ungrabbed, and a newly bound key is active before an old
            // one disappears.
            let installed = self.issue_grabs(&added);
            let released = self.ungrab_keys(&removed);
            self.installed_grabs
                .retain(|grab| !holds_combination(&released, grab));
            self.installed_grabs.extend(installed);
        }

        self.keyboard = Some(Keyboard {
            facts,
            lock_bits,
            plan,
        });
        // Refresh button grabs for click-to-focus (uses the same lock bits).
        self.refresh_button_grabs();
        tracing::debug!(
            section = "refresh_key_grabs",
            elapsed_us = start.elapsed().as_micros(),
            grabs = self.installed_grabs.len(),
            "key grabs refreshed"
        );
    }

    // -----------------------------------------------------------------------
    // Button grabs (for click-to-focus)
    // -----------------------------------------------------------------------

    /// Set up passive button grabs on the root window for click-to-focus.
    ///
    /// We grab Button 1 (left click) with all modifier combinations so that
    /// clicks on any window are delivered to the WM first. The WM then focuses
    /// the window and uses `AllowEvents::ReplayPointer` to pass the event
    /// through to the application.
    fn refresh_button_grabs(&mut self) {
        let lock_bits = self.keyboard.as_ref().map(|k| k.lock_bits).unwrap_or(0);

        // Normally we grab only Button 1 (left click) for click-to-focus.
        // While the modal exit dialog is open we temporarily grab every
        // common mouse button so background clicks of any button are
        // consumed by the WM instead of reaching the application underneath;
        // only clicks on the dialog itself are replayed. All grabs remain
        // passive on the root window with owner_events=false, so at rest the
        // pointer is never actively grabbed or confined.
        let buttons: Vec<u8> = if self.exit_dialog.is_some() {
            (1u8..=9).collect()
        } else {
            vec![1]
        };
        let base_mask = 0u16;
        let grab_masks = keysym::grab_variants(base_mask, lock_bits);

        let previous = self.installed_button_grabs.clone();
        let mut desired = Vec::with_capacity(buttons.len() * grab_masks.len());
        for button in buttons {
            for mask in &grab_masks {
                desired.push(ButtonGrab {
                    button: ButtonIndex::from(button),
                    modifiers: ModMask::from(*mask),
                });
            }
        }
        let added: Vec<ButtonGrab> = desired
            .iter()
            .copied()
            .filter(|grab| !previous.contains(grab))
            .collect();
        let removed: Vec<ButtonGrab> = previous
            .iter()
            .copied()
            .filter(|grab| !desired.contains(grab))
            .collect();

        if added.is_empty() && removed.is_empty() {
            tracing::debug!(
                grabs = self.installed_button_grabs.len(),
                "button grabs unchanged"
            );
        } else {
            let installed = self.issue_button_grabs(&added);
            let released = self.ungrab_buttons(&removed);
            self.installed_button_grabs
                .retain(|g| !released.contains(g));
            self.installed_button_grabs.extend(installed);
        }
    }

    /// Issue passive button grabs on the root window.
    fn issue_button_grabs(&self, grabs: &[ButtonGrab]) -> Vec<ButtonGrab> {
        let mut installed = Vec::new();
        for grab in grabs {
            let result = self
                .conn
                .grab_button(
                    false, // owner_events: false - events go to grab window (root)
                    self.root,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                    GrabMode::SYNC, // SYNC for pointer: we control replay via AllowEvents
                    GrabMode::ASYNC, // ASYNC for keyboard: not relevant for button grabs
                    Window::from(0u32), // confine_to: none
                    x11rb::protocol::xproto::Cursor::from(0u32), // cursor: none
                    grab.button,
                    grab.modifiers,
                )
                .map_err(|err| err.to_string())
                .and_then(|cookie| cookie.check().map_err(|err| err.to_string()));
            match result {
                Ok(()) => installed.push(*grab),
                Err(err) => {
                    tracing::warn!(
                        button = u8::from(grab.button),
                        modifiers = u16::from(grab.modifiers),
                        %err,
                        "could not grab button (another client may hold it)"
                    );
                }
            }
        }
        if !installed.is_empty() {
            tracing::info!(
                requested = grabs.len(),
                installed = installed.len(),
                "button grabs updated on root window"
            );
        }
        installed
    }

    /// Release passive button grabs on the root window.
    fn ungrab_buttons(&self, grabs: &[ButtonGrab]) -> Vec<ButtonGrab> {
        let mut released = Vec::new();
        for grab in grabs {
            let result = self
                .conn
                .ungrab_button(grab.button, self.root, grab.modifiers)
                .map_err(|err| err.to_string())
                .and_then(|cookie| cookie.check().map_err(|err| err.to_string()));
            match result {
                Ok(()) => released.push(*grab),
                Err(err) => tracing::debug!(
                    button = u8::from(grab.button),
                    modifiers = u16::from(grab.modifiers),
                    %err,
                    "un-grabbing a button failed"
                ),
            }
        }
        released
    }

    /// Read `GetKeyboardMapping` + `GetModifierMapping` as plain data.
    fn read_keyboard_facts(&self) -> Result<KeyboardFacts, ReplyError> {
        let setup = self.conn.setup();
        let span = u16::from(setup.max_keycode)
            .saturating_sub(u16::from(setup.min_keycode))
            .saturating_add(1);
        // A server without any key codes cannot yield keyboard facts.
        let count = u8::try_from(span.min(255)).unwrap_or(0);
        if count == 0 {
            return Ok(KeyboardFacts::default());
        }

        let mapping = self
            .conn
            .get_keyboard_mapping(setup.min_keycode, count)?
            .reply()?;
        let modifiers = self.conn.get_modifier_mapping()?.reply()?;

        // The modifier reply is flat: 8 modifiers × keycodes_per_modifier
        // keycodes. x11rb does not expose the per-modifier count, only the
        // total — and the total always is a multiple of 8.
        let keycodes = modifiers.keycodes.as_slice();
        let per = if keycodes.is_empty() {
            0
        } else {
            (keycodes.len() / 8).max(1)
        };
        let modifier_slots: Vec<Vec<u8>> = if per == 0 {
            Vec::new()
        } else {
            keycodes.chunks(per).map(<[u8]>::to_vec).collect()
        };

        Ok(KeyboardFacts {
            keysyms_per_keycode: mapping.keysyms_per_keycode,
            first_keycode: setup.min_keycode,
            keysyms: mapping.keysyms,
            modifier_slots,
        })
    }

    /// Release the given key grabs on the root window.
    ///
    /// Only the combinations in `grabs` are touched: re-grabbing an unchanged
    /// combination would briefly release it, and a press in that window is
    /// routed to the focused client instead of the WM (see
    /// [`Self::refresh_key_grabs`]). Returns the combinations the server
    /// confirmed as released, so the caller can update its bookkeeping.
    fn ungrab_keys(&self, grabs: &[Grab]) -> Vec<Grab> {
        let mut released = Vec::with_capacity(grabs.len());
        for grab in grabs {
            let result = self
                .conn
                .ungrab_key(grab.keycode, self.root, grab.modifiers.into())
                .map_err(|err| err.to_string())
                .and_then(|cookie| cookie.check().map_err(|err| err.to_string()));
            match result {
                Ok(()) => released.push(*grab),
                Err(err) => tracing::debug!(
                    keycode = grab.keycode,
                    modifiers = grab.modifiers,
                    %err,
                    "un-grabbing a key failed"
                ),
            }
        }
        released
    }

    /// Issue the given `GrabKey` requests, checking each one.
    ///
    /// A grab can fail — classically with `BadAccess` when another client
    /// already holds that key combination. That disables exactly one binding,
    /// so it is logged and the rest keep working. Returns the combinations
    /// that are now really grabbed.
    fn issue_grabs(&self, grabs: &[Grab]) -> Vec<Grab> {
        let mut installed = Vec::with_capacity(grabs.len());
        let mut failed = 0usize;
        for grab in grabs {
            let result = self
                .conn
                .grab_key(
                    false, // owner_events: report to the grab window
                    self.root,
                    grab.modifiers.into(),
                    grab.keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .map_err(|err| err.to_string())
                .and_then(|cookie| cookie.check().map_err(|err| err.to_string()));
            match result {
                Ok(()) => installed.push(*grab),
                Err(err) => {
                    failed += 1;
                    tracing::warn!(
                        keycode = grab.keycode,
                        modifiers = grab.modifiers,
                        %err,
                        "could not grab this key combination (another client may hold it)"
                    );
                }
            }
        }
        tracing::info!(
            grabs = grabs.len(),
            installed = installed.len(),
            failed,
            "key grabs updated on the root window"
        );
        installed
    }

    /// Apply a config reload that was published on the shared signal.
    ///
    /// Only ever triggered by a *new* generation, and a generation is only
    /// bumped after the config parsed and validated — so a broken config file
    /// can never reach the key grabs, and the previously active bindings simply
    /// stay active.
    fn apply_pending_config(&mut self) {
        let start = Instant::now();
        // A reload must not re-grab keys or rearrange the session while the
        // modal dialog is open or a shutdown is in progress. The signal stays
        // pending and applies after a cancellation.
        if !self.accepts_user_actions() {
            return;
        }
        let Some(signal) = self.reload_signal.as_ref() else {
            return;
        };
        let Some((generation, config)) = signal.snapshot_if_changed(self.seen_generation) else {
            return;
        };
        self.seen_generation = generation;
        tracing::info!(
            generation,
            "applying a reloaded config and re-grabbing its keys"
        );
        self.config = config;
        self.apply_layout_policy();
        self.refresh_key_grabs();
        // Appearance is part of the active config too. Without this call a
        // reload changed colors and cursor settings only in the config model,
        // while the live X11 root and windows kept their old appearance.
        self.apply_appearance();
        self.apply_power();
        tracing::debug!(
            section = "apply_pending_config",
            generation,
            elapsed_us = start.elapsed().as_micros(),
            "config reloaded and applied"
        );
    }

    /// Process pending X11 actions from the IPC thread.
    ///
    /// This runs on the X11 event loop thread and performs the actual X11
    /// operations (window mapping/unmapping, focus changes, layout) that the
    /// IPC thread requested.
    fn process_pending_actions(&mut self) {
        let Some(receiver) = &self.action_receiver else {
            return;
        };
        // Collect actions first to avoid borrow checker issues
        let mut actions = Vec::new();
        while let Ok(action) = receiver.try_recv() {
            actions.push(action);
        }
        if !actions.is_empty() {
            tracing::debug!(count = actions.len(), "processing X11 actions");
        }
        // Once an exit dialog is active or a shutdown has started, user
        // actions must not mutate the session anymore. The dialog outcome is
        // the only transition to a confirmed shutdown.
        if !self.accepts_user_actions() {
            if !actions.is_empty() {
                tracing::debug!(
                    count = actions.len(),
                    "ignoring X11 actions during exit dialog/shutdown"
                );
            }
            return;
        }
        for action in actions {
            // An earlier action in this batch (notably `Exit`) may have opened
            // the modal dialog or started shutdown. Re-check before every
            // action so stale queued actions cannot mutate the session.
            if !self.accepts_user_actions() {
                tracing::debug!(
                    state = ?self.shutdown_state,
                    "ignoring remaining X11 actions during exit dialog/shutdown"
                );
                break;
            }
            match action {
                X11Action::FocusWindow { window_id } => {
                    tracing::debug!(window = window_id, "handling FocusWindow action");
                    self.handle_focus_window(window_id);
                }
                X11Action::SwitchWorkspace { number } => {
                    tracing::debug!(workspace = number, "handling SwitchWorkspace action");
                    self.handle_switch_workspace(number);
                }
                X11Action::MoveWindowToWorkspace { number } => {
                    tracing::debug!(workspace = number, "handling MoveWindowToWorkspace action");
                    self.handle_move_window_to_workspace(number);
                }
                X11Action::Exit => {
                    tracing::debug!("handling Exit action");
                    self.request_exit_dialog();
                }
            }
        }
    }

    /// Handle a FocusWindow action on the X11 thread.
    fn handle_focus_window(&mut self, window_id: u32) {
        // Check which workspace the window is on
        let ws_num = {
            let session = self.sess();
            session.window_workspace(window_id)
        };
        if let Some(ws_num) = ws_num {
            let current_ws = self.sess().current_workspace();
            if ws_num != current_ws {
                // Switch workspace first
                self.handle_switch_workspace(ws_num);
            }
            // Now focus the window on the current workspace
            {
                let mut session = self.sess();
                if let Err(err) = session.focus(window_id) {
                    tracing::debug!(window = window_id, %err, "focus failed in action handler");
                }
            }
            // Apply layout and set input focus
            self.apply_layout();
        } else {
            tracing::debug!(window = window_id, "focus_window: window not managed");
        }
    }

    /// Handle a SwitchWorkspace action on the X11 thread.
    fn handle_switch_workspace(&mut self, number: u32) {
        if number == 0 || number > 99 {
            tracing::warn!(
                workspace = number,
                "invalid workspace number (must be 1-99)"
            );
            return;
        }
        let previous = {
            let mut session = self.sess();
            session.switch_workspace(number)
        };
        if previous != number {
            tracing::debug!(
                from = previous,
                to = number,
                "switched workspace via action"
            );
            // Update EWMH _NET_CURRENT_DESKTOP (0-indexed)
            self.update_current_desktop();
            // Update _NET_WM_DESKTOP for all managed windows
            self.update_window_desktop_hints();
            // Unmap windows from previous workspace, map windows for new workspace
            self.apply_workspace_switch(previous, number);
        }
    }

    /// Handle a MoveWindowToWorkspace action on the X11 thread.
    fn handle_move_window_to_workspace(&mut self, number: u32) {
        if number == 0 || number > 99 {
            tracing::warn!(
                workspace = number,
                "invalid workspace number (must be 1-99)"
            );
            return;
        }
        let Some(window) = self.sess().focused() else {
            tracing::debug!("move_to_workspace: no window is focused");
            return;
        };
        let current_ws = self.sess().current_workspace();
        let result = self.sess().move_window_to_workspace(window, number);
        match result {
            Ok(()) => {
                // Update the window's _NET_WM_DESKTOP hint
                self.set_window_desktop(window, number);
                // If moving to a different workspace, unmap the window
                if number != current_ws {
                    *self.intentional_unmaps.entry(window).or_insert(0) += 1;
                    let _ = self.conn.unmap_window(window);
                }
                self.apply_layout();
            }
            Err(err) => tracing::debug!(%err, "move to workspace failed"),
        }
    }

    /// Dispatch every event that x11rb has already buffered or can read
    /// without blocking.
    ///
    /// Reply-waiting requests (`GetKeyboardMapping`, `GetProperty`, the
    /// `.check()` of a grab, …) read *all* available bytes from the socket and
    /// queue the events they contain inside x11rb. The kernel file descriptor
    /// is then no longer readable, so a `poll()` that only watches the fd would
    /// sleep while an event sits in the library's queue. Running this before
    /// blocking closes that gap.
    fn drain_pending_events(&mut self) -> Result<(), X11BackendError> {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(event)) => self.handle_event_safely(&event),
                Ok(None) => return Ok(()),
                Err(err) => {
                    tracing::error!(%err, "X11 event stream ended");
                    return Err(X11BackendError::Stream(err));
                }
            }
        }
    }

    /// Test-only pause before the pre-poll event drain while the exit dialog
    /// is open. See [`PAUSE_BEFORE_DRAIN_ENV_VAR`].
    #[cfg(feature = "test-hooks")]
    fn pause_before_drain_hook(&self) {
        if !matches!(self.shutdown_state, ShutdownState::DialogShown) {
            return;
        }
        let Ok(ms) = std::env::var(PAUSE_BEFORE_DRAIN_ENV_VAR) else {
            return;
        };
        let Ok(ms) = ms.trim().parse::<u64>() else {
            return;
        };
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }

    /// Production builds: no hook, no environment lookup, no overhead.
    #[cfg(not(feature = "test-hooks"))]
    fn pause_before_drain_hook(&self) {}

    /// Finish the loop if a dialog decision confirmed shutdown (or cleanup
    /// already completed). Safe to call anywhere outside event dispatch.
    fn handle_confirmed_shutdown(&mut self) -> bool {
        if self.shutdown_state == ShutdownState::Confirmed {
            tracing::info!("exit confirmed; shutting down the event loop");
            self.begin_shutdown();
            return true;
        }
        self.shutdown_state == ShutdownState::Done
    }

    /// Run the event loop until the connection dies or the process is killed.
    ///
    /// The loop blocks in `poll()` on two file descriptors:
    ///
    /// - the X11 connection, which becomes readable when an event arrives,
    /// - the wakeup socket pair, written by the IPC thread after a config
    ///   reload (see [`Wakeup`]).
    ///
    /// While the WM is idle it consumes no CPU: there is no periodic sleep or
    /// poll timeout. The only exception is the fallback path where a spawned
    /// child could not get a reaper thread; then a bounded timeout lets
    /// [`Self::reap_children`] collect it.
    pub fn run(&mut self) -> Result<(), X11BackendError> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let x11_fd = self.conn.stream().as_raw_fd();
            let wakeup_fd = self
                .wakeup_reader
                .as_ref()
                .and_then(|reader| reader.lock().ok().map(|reader| reader.as_raw_fd()))
                .unwrap_or(-1);

            let mut fds = [
                libc::pollfd {
                    fd: x11_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wakeup_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            loop {
                let loop_start = Instant::now();
                self.apply_pending_config();
                self.reap_children();
                // Process pending X11 actions from the IPC thread.
                self.process_pending_actions();
                // Only a confirmed dialog outcome enters `Confirmed`; this is
                // the single place that starts the central shutdown.
                if self.handle_confirmed_shutdown() {
                    return Ok(());
                }
                // Flush any X11 requests issued by action handlers (e.g. set_input_focus).
                if let Err(err) = self.conn.flush() {
                    tracing::error!(%err, "failed to flush X11 requests after action processing");
                }
                self.pause_before_drain_hook();
                // `apply_pending_config` can read the keyboard mapping; such a
                // reply-waiting call may already have pulled events off the
                // socket into x11rb's queue. Dispatch them before blocking, or
                // `poll()` would never wake up for them.
                self.drain_pending_events()?;
                // Draining buffered events can carry the dialog's confirmation.
                // Check before `poll()`: with no further X11 event arriving, a
                // confirmed shutdown would otherwise stay blocked forever.
                if self.handle_confirmed_shutdown() {
                    return Ok(());
                }

                // Block until an fd is ready. Only a child that fell back to
                // idle reaping needs the loop to wake up periodically.
                let timeout = if self.spawned.is_empty() { -1 } else { 250 };

                // SAFETY: `fds` is a valid, initialized two-element `pollfd`
                // array; `poll` only reads and writes its elements during the
                // call, and the pointer stays valid for exactly that long.
                let ready =
                    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
                if ready < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue; // a signal interrupted poll(); just retry
                    }
                    tracing::error!(%err, "poll failed");
                    return Err(X11BackendError::Stream(
                        x11rb::errors::ConnectionError::from(err),
                    ));
                }

                let wakeup_revents = fds[1].revents;
                if wakeup_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    tracing::debug!("X11 event loop: wakeup received");
                    // Drain every pending wakeup byte; their content is
                    // irrelevant, only the readability matters.
                    let mut buf = [0u8; 64];
                    if let Some(reader) = &self.wakeup_reader
                        && let Ok(mut reader) = reader.lock()
                    {
                        loop {
                            match reader.read(&mut buf) {
                                Ok(0) => break,
                                Ok(_) => continue,
                                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(err) => {
                                    tracing::warn!(%err, "could not drain the wakeup socket");
                                    break;
                                }
                            }
                        }
                    }
                    // `apply_pending_config`/`reap_children` run at the top of
                    // the loop, so the reload is applied before the next poll.
                }
                if wakeup_revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    // The write end is gone (it lives as long as the backend,
                    // so this means shutdown). Stop polling the fd, or poll()
                    // would report the error again and again.
                    tracing::warn!(
                        revents = wakeup_revents,
                        "wakeup socket is gone; IPC reloads will apply on the next X11 event"
                    );
                    fds[1].fd = -1;
                    fds[1].events = 0;
                    fds[1].revents = 0;
                }

                if fds[0].revents != 0 {
                    // Also called for POLLHUP/POLLERR: the read then reports
                    // the transport error that ends the loop.
                    self.drain_pending_events()?;
                }
                tracing::trace!(
                    section = "event_loop_iteration",
                    elapsed_us = loop_start.elapsed().as_micros(),
                    "event loop iteration"
                );
            }
        }

        #[cfg(not(unix))]
        {
            // X11 support in this workspace is Unix-only in practice; keep the
            // loop compiling elsewhere with the original polling fallback.
            loop {
                let loop_start = Instant::now();
                self.apply_pending_config();
                self.reap_children();
                self.process_pending_actions();
                if self.handle_confirmed_shutdown() {
                    return Ok(());
                }
                match self.conn.poll_for_event() {
                    Ok(Some(event)) => self.handle_event_safely(&event),
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(15)),
                    Err(err) => {
                        tracing::error!(%err, "X11 event stream ended");
                        return Err(X11BackendError::Stream(err));
                    }
                }
                tracing::trace!(
                    section = "event_loop_iteration",
                    elapsed_us = loop_start.elapsed().as_micros(),
                    "event loop iteration"
                );
            }
        }
    }

    /// Process one event, isolating panics so a single bad event cannot kill
    /// the loop. The test-hook panic (if due) fires inside the same guard, so
    /// the loop demonstrably survives it.
    ///
    /// Ends with an explicit `flush()`: x11rb buffers requests in its write
    /// buffer, and `poll_for_event()` does **not** flush it (only
    /// reply-awaiting calls do). Without this flush, every layout request the
    /// handler just issued (`configure_window`, `map_window`,
    /// `set_input_focus`) would sit in the buffer until some later call happens
    /// to wait for a reply — windows would stay unmapped or stuck at their 1x1
    /// creation size.
    fn handle_event_safely(&mut self, event: &Event) {
        let start = Instant::now();
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            self.handle_event(event);
            self.panic_hook_after_event();
        }));
        if result.is_err() {
            tracing::error!("event handler panicked; continuing with the next event");
        }
        // A flush failure is a transport-level problem; the next loop iteration
        // will report it and end the loop. Until then we keep serving events,
        // so just log.
        if let Err(err) = self.conn.flush() {
            tracing::error!(%err, "failed to flush X11 requests to the server");
        }
        tracing::trace!(
            section = "handle_event_safely",
            event = ?event,
            elapsed_us = start.elapsed().as_micros(),
            "event handled safely"
        );
    }

    /// Test hook: panic after the *n*-th successfully processed event, when
    /// `I3NEU_TEST_PANIC_AFTER_EVENTS=n` is set (test builds only — see
    /// [`PANIC_HOOK_ENV_VAR`]).
    #[cfg(feature = "test-hooks")]
    fn panic_hook_after_event(&self) {
        use std::sync::atomic::AtomicU64;
        static EVENTS_PROCESSED: AtomicU64 = AtomicU64::new(0);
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
        let start = Instant::now();
        tracing::trace!(event = ?event, "received event");
        // The exit dialog is state of this event loop: route only its own
        // events to it, then keep processing normal WM events as usual.
        if self.route_exit_dialog_event(event) {
            return;
        }
        if matches!(
            self.shutdown_state,
            ShutdownState::Confirmed | ShutdownState::ShuttingDown | ShutdownState::Done
        ) {
            // Confirmation is final: ignore any event already queued behind the
            // confirming key/click, including repeated exit or close events.
            return;
        }
        match event {
            Event::MapRequest(req) => self.on_map_request(req),
            Event::MapNotify(notify) => self.on_map_notify(notify),
            Event::UnmapNotify(notify) => self.on_unmap_notify(notify.window),
            Event::DestroyNotify(notify) => self.on_destroy(notify.window),
            Event::PropertyNotify(notify) => self.on_property_notify(notify),
            Event::ClientMessage(msg) => self.on_client_message(msg),
            Event::ConfigureRequest(req) => self.on_configure_request(req),
            Event::KeyPress(press) => self.on_key_press(press),
            Event::ButtonPress(press) => self.on_button_press(press),
            Event::ButtonRelease(release) => self.on_button_release(release),
            Event::MappingNotify(notify) => self.on_mapping_notify(notify),
            Event::Error(err) => self.on_x11_error(err),
            Event::RandrScreenChangeNotify(notify) => self.on_randr_screen_change(notify),
            // Exposures, focus changes and anything else are deliberately
            // ignored: the tiling layout is authoritative, not the client's idea.
            _ => {}
        }
        tracing::trace!(
            section = "handle_event",
            event = ?event,
            elapsed_us = start.elapsed().as_micros(),
            "event handled"
        );
    }

    /// A new window wants to be mapped: adopt it, read its title, tile it and
    /// map it.
    fn on_map_request(&mut self, req: &MapRequestEvent) {
        // Only top-level windows (children of the root) are managed;
        // override-redirect windows never send MapRequest anyway.
        if req.parent != self.root {
            tracing::debug!(
                window = req.window,
                parent = req.parent,
                "ignoring MapRequest: not a root child"
            );
            return;
        }
        let title = self.window_title(req.window).unwrap_or_default();
        tracing::debug!(window = req.window, title = %title, "MapRequest received");
        let managed = {
            let mut session = self.sess();
            session.manage(req.window, title)
        };
        match managed {
            Ok(()) => {
                // Check if this is a dialog window (WM_TRANSIENT_FOR set)
                let is_dialog = self.is_dialog_window(req.window);
                if is_dialog {
                    // Auto-float dialog windows
                    let _ = self.sess().set_floating(req.window, true);
                    tracing::debug!(window = req.window, "dialog window auto-floated");
                }
                // Select PropertyChange on the client window to track title and
                // EWMH state changes. ButtonPress is handled via passive grabs
                // on the root window (see refresh_button_grabs).
                self.watch_managed_window_properties(req.window);
                // Map first, then lay out: `SetInputFocus` on a window that is
                // not yet viewable fails with a `Match` error, so the layout —
                // and with it the focus change to the newly managed window —
                // has to come *after* the map. (Seen live: the focus stayed on
                // PointerRoot forever because the focus call ran first.)
                let _ = self.conn.map_window(req.window);
                // Read the initial EWMH states (fullscreen and urgency) before
                // laying the window out.
                let _ = self.sync_window_ewmh_state(req.window);
                self.apply_layout();
                tracing::debug!(window = req.window, "window managed");
            }
            Err(err) => {
                // Duplicate MapRequest or similar: log and keep running.
                tracing::warn!(window = req.window, %err, "could not manage window");
            }
        }
    }

    /// A window was mapped (MapNotify).
    ///
    /// Docks/panels are typically override-redirect and never send a
    /// MapRequest, but their struts must still reserve space. Every mapped
    /// top-level window is therefore watched for strut property changes while
    /// it stays viewable — including windows that have no struts yet, because a
    /// panel may set them only after mapping.
    fn on_map_notify(&mut self, notify: &x11rb::protocol::xproto::MapNotifyEvent) {
        // Only care about top-level windows (children of root)
        if notify.event != self.root {
            return;
        }
        if self.watch_strut_window(notify.window) {
            self.recalculate_struts();
        }
    }

    /// A window was unmapped: drop it from the session and re-tile, unless it
    /// was an intentional unmap for workspace switching.
    ///
    /// An unmapped dock/panel no longer reserves space, even if its window
    /// still exists and keeps its strut property.
    fn on_unmap_notify(&mut self, window: Window) {
        let struts_changed = self.unwatch_strut_window(window);
        if let Some(count) = self.intentional_unmaps.get_mut(&window) {
            *count -= 1;
            if *count == 0 {
                self.intentional_unmaps.remove(&window);
            }
            tracing::debug!(
                window,
                "intentional unmap for workspace switch, not unmanaging"
            );
            if struts_changed {
                self.recalculate_struts();
            }
            return;
        }
        self.unmanage(window);
        if struts_changed {
            self.recalculate_struts();
        }
    }

    /// A window was destroyed. A destroy always unmaps first, but never rely
    /// on seeing that event — cleanup is idempotent, so just run it.
    fn on_destroy(&mut self, window: Window) {
        let struts_changed = self.unwatch_strut_window(window);
        self.unmanage(window);
        if struts_changed {
            self.recalculate_struts();
        }
    }

    /// Watch a managed window for property changes.
    ///
    /// The watch remains active while the window is unmapped on a hidden
    /// workspace, so a client can still add or remove
    /// `_NET_WM_STATE_DEMANDS_ATTENTION` there.
    fn watch_managed_window_properties(&self, window: Window) {
        let event_mask = self
            .conn
            .get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map_or(EventMask::PROPERTY_CHANGE, |attributes| {
                attributes.your_event_mask | EventMask::PROPERTY_CHANGE
            });
        if let Ok(cookie) = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(event_mask),
        ) {
            let _ = cookie.check();
        }
    }

    /// Start watching a viewable top-level window for strut changes.
    ///
    /// Returns `true` when the window was newly tracked. Windows without
    /// struts are tracked too (with an empty [`Struts`]) so a later property
    /// change is observed without another map event.
    fn watch_strut_window(&mut self, window: Window) -> bool {
        if self.strut_windows.contains_key(&window) {
            return false;
        }
        let attributes = match self.conn.get_window_attributes(window) {
            Ok(cookie) => match cookie.reply() {
                Ok(attributes) => attributes,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        if attributes.map_state != MapState::VIEWABLE {
            return false;
        }
        // Keep existing selections (e.g. title changes on managed windows) and
        // add the property watch needed for strut updates.
        let event_mask = attributes.your_event_mask | EventMask::PROPERTY_CHANGE;
        let _ = self
            .conn
            .change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(event_mask),
            )
            .map(|cookie| cookie.check());
        let struts = self.read_window_struts(window);
        if struts != Struts::default() {
            tracing::debug!(window, ?struts, "watching dock/panel struts");
        }
        self.strut_windows.insert(window, struts);
        true
    }

    /// Stop watching an unmapped/destroyed window.
    ///
    /// Returns `true` if the window contributed struts, so the caller knows a
    /// recalculation (and layout pass) is needed.
    fn unwatch_strut_window(&mut self, window: Window) -> bool {
        self.strut_windows
            .remove(&window)
            .is_some_and(|struts| struts != Struts::default())
    }

    /// Track all viewable top-level windows that already exist, including
    /// docks/panels mapped before the WM started.
    fn adopt_existing_strut_windows(&mut self) {
        let children = match self.conn.query_tree(self.root) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply.children,
                Err(_) => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        for window in children {
            self.watch_strut_window(window);
        }
        self.recalculate_struts();
    }

    /// Recompute the reserved area from every currently mapped dock/panel and
    /// apply it to all existing workspaces.
    ///
    /// The combined struts are rebuilt from scratch on every change, so a
    /// removed/destroyed dock can never leave a stale reservation behind and a
    /// dock can never be counted twice.
    fn recalculate_struts(&mut self) {
        self.refresh_struts();
        self.apply_layout();
    }

    /// Recompute and store per-workspace struts without applying the layout.
    ///
    /// Struts are root-relative; each workspace is clipped to the monitor it
    /// occupies, so a dock on one monitor does not shrink another monitor's
    /// workspace.
    fn refresh_struts(&mut self) {
        let docks: Vec<Struts> = self.strut_windows.values().copied().collect();
        let workspace_numbers = self.sess().workspace_numbers();
        let mut session = self.sess();
        for ws_num in workspace_numbers {
            let Some(workspace) = session.workspace(ws_num) else {
                continue;
            };
            let mut combined = Struts::default();
            for dock in &docks {
                combined.merge(dock.clip_to(workspace.screen(), self.screen_rect));
            }
            session.set_workspace_struts(ws_num, combined);
        }
    }

    /// A title changed: refresh the cached title for the session.
    /// Also handles strut changes and fullscreen state changes from dock/panel windows.
    fn on_property_notify(&mut self, notify: &PropertyNotifyEvent) {
        // Handle strut changes (both NEW_VALUE and DELETE). Only viewable
        // windows are watched; an unmapped dock must not reserve anything.
        if notify.atom == self.atoms.net_wm_strut || notify.atom == self.atoms.net_wm_strut_partial
        {
            if self.strut_windows.contains_key(&notify.window) {
                let struts = self.read_window_struts(notify.window);
                if self.strut_windows.get(&notify.window) != Some(&struts) {
                    self.strut_windows.insert(notify.window, struts);
                    self.recalculate_struts();
                }
            } else if self.watch_strut_window(notify.window) {
                // A property event can arrive before the MapNotify for a
                // window that was mapped right after setting its struts.
                self.recalculate_struts();
            }
            return;
        }

        // Handle _NET_WM_STATE changes for both NEW_VALUE and DELETE. A
        // deleted property means that none of the states is active anymore.
        if notify.atom == self.atoms.net_wm_state {
            if !self.sess().is_managed(notify.window) {
                return;
            }
            if self.sync_window_ewmh_state(notify.window) {
                self.apply_layout();
            }
            return;
        }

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

    /// Read struts from a window's _NET_WM_STRUT or _NET_WM_STRUT_PARTIAL property.
    fn read_window_struts(&self, window: Window) -> Struts {
        // Try _NET_WM_STRUT_PARTIAL first (12 values)
        if let Some(struts) = self.try_read_struts(window, self.atoms.net_wm_strut_partial, 12) {
            return Struts::from_wm_strut_partial(&struts);
        }
        // Fallback to _NET_WM_STRUT (4 values)
        if let Some(struts) = self.try_read_struts(window, self.atoms.net_wm_strut, 4) {
            return Struts::from_wm_strut(&struts);
        }
        Struts::default()
    }

    /// Try to read struts from a property, returning the parsed values if successful.
    fn try_read_struts(
        &self,
        window: Window,
        atom: u32,
        expected_count: usize,
    ) -> Option<Vec<u32>> {
        if atom == 0 {
            return None;
        }
        let reply = self
            .conn
            .get_property(
                false,
                window,
                atom,
                AtomEnum::CARDINAL,
                0,
                expected_count as u32,
            )
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 32 || reply.value.len() < expected_count * 4 {
            return None;
        }
        Some(
            reply
                .value
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| u32::from_ne_bytes(*chunk))
                .collect(),
        )
    }

    /// Client messages for ICCCM close requests and the EWMH messages
    /// advertised by this WM.
    fn on_client_message(&mut self, msg: &ClientMessageEvent) {
        if msg.format != 32 {
            return;
        }
        if msg.type_ == self.atoms.wm_protocols {
            if msg.data.as_data32()[0] == self.atoms.delete_window {
                self.unmanage(msg.window);
            }
            return;
        }
        if msg.type_ == self.atoms.net_wm_state {
            self.on_net_wm_state(msg);
            return;
        }
        if msg.type_ == self.atoms.net_active_window {
            self.handle_focus_window(msg.window);
        }
    }

    /// Apply an EWMH `_NET_WM_STATE` request. Currently fullscreen is the only
    /// changeable state; urgency remains a client-owned property hint.
    fn on_net_wm_state(&mut self, msg: &ClientMessageEvent) {
        let data = msg.data.as_data32();
        let changes_fullscreen = data[1] == self.atoms.net_wm_state_fullscreen
            || data[2] == self.atoms.net_wm_state_fullscreen;
        if !changes_fullscreen || self.atoms.net_wm_state_fullscreen == 0 {
            return;
        }
        let current = {
            let session = self.sess();
            if !session.is_managed(msg.window) {
                return;
            }
            session.is_fullscreen(msg.window)
        };
        let fullscreen = match data[0] {
            0 => false, // _NET_WM_STATE_REMOVE
            1 => true,  // _NET_WM_STATE_ADD
            2 => !current,
            _ => return,
        };
        if fullscreen == current {
            return;
        }
        if let Err(err) = self.sess().set_fullscreen(msg.window, fullscreen) {
            tracing::debug!(window = msg.window, %err, "EWMH fullscreen request failed");
            return;
        }
        self.update_window_fullscreen_property(msg.window, fullscreen);
        self.apply_layout();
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

    // -----------------------------------------------------------------------
    // Key presses
    // -----------------------------------------------------------------------

    /// The keyboard layout changed: key codes and modifier assignments may all
    /// be different now, so every grab is rebuilt from a fresh mapping read.
    fn on_mapping_notify(&mut self, notify: &MappingNotifyEvent) {
        if notify.request == Mapping::POINTER {
            return; // a pointer mapping change cannot affect key grabs
        }
        tracing::debug!(
            first_keycode = notify.first_keycode,
            count = notify.count,
            "keyboard mapping changed; re-reading it and re-grabbing the keys"
        );
        self.refresh_key_grabs();
    }

    /// A key was pressed: find the binding that owns it and run its action.
    fn on_key_press(&mut self, press: &KeyPressEvent) {
        if !self.accepts_user_actions() {
            tracing::debug!("key press ignored while exit dialog/shutdown is active");
            return;
        }
        let Some(keyboard) = self.keyboard.as_ref() else {
            tracing::debug!("no keyboard mapping; key press ignored");
            return;
        };
        let Some(index) =
            keyboard
                .plan
                .matching(press.detail, press.state.into(), keyboard.lock_bits)
        else {
            // Not a bound combination (or no binding matched its modifiers):
            // nothing to do.
            return;
        };
        // Clone the action and the keys out of the config: running the action
        // mutates the backend, so it cannot borrow the config while it runs.
        let Some(binding) = self.config.keybindings.get(index) else {
            return;
        };
        let keys = binding.keys.clone();
        let action = binding.action.clone();
        // The keysym goes into the log: it is what makes a "this key does
        // nothing" report diagnosable without reading the keyboard mapping.
        let keysym = keyboard
            .facts
            .keysym_of(press.detail, 0)
            .map(keysym::keysym_name);
        tracing::debug!(keycode = press.detail, ?keysym, keys = %keys, "keybinding triggered");
        self.run_action(&action);
    }

    /// A mouse button was pressed on a managed window: focus that window.
    ///
    /// This implements click-to-focus. Only left button (button 1) on managed
    /// windows triggers a focus change. Clicks on unmanaged, override-redirect,
    /// or dock windows are ignored. The focus change updates both the internal
    /// session state and the X11 input focus.
    ///
    /// The button press event comes from a passive grab on the root window with
    /// `owner_events = false` and `GrabMode::SYNC` for the pointer. The `child`
    /// field of the event contains the actual window under the pointer (or 0 for
    /// the root window background). After focusing the window, we use
    /// `AllowEvents::ReplayPointer` to pass the event through to the target
    /// window so the application receives the click.
    fn on_button_press(&mut self, press: &ButtonPressEvent) {
        // While the modal exit dialog is open, only clicks on the dialog itself
        // may pass through (so its buttons keep working). Every background
        // click is consumed by the WM: the root passive grab receives it, and
        // `AsyncPointer` thaws the SYNC pointer without replaying the event to
        // the client underneath.
        if let Some(dialog_window) = self.exit_dialog.as_ref().map(ExitDialog::window) {
            self.suppressed_button = Some(press.detail);
            let _ = self.conn.allow_events(Allow::ASYNC_POINTER, CURRENT_TIME);
            if press.child == dialog_window && press.detail == 1 {
                let outcome = match self.exit_dialog.as_mut() {
                    Some(dialog) => dialog.handle_root_click(press.root_x, press.root_y),
                    None => DialogOutcome::None,
                };
                if outcome.is_decided() {
                    self.resolve_exit_dialog(outcome);
                }
            }
            return;
        }
        self.suppressed_button = None;

        // Only handle left-click (button 1) for focus. Other buttons are ignored
        // to avoid interfering with application-specific mouse handling.
        if press.detail != 1 {
            // Not a left click: still replay the event so the application receives it.
            let _ = self.conn.allow_events(Allow::REPLAY_POINTER, CURRENT_TIME);
            return;
        }

        // The actual window under the pointer. With owner_events=false and a
        // passive grab on the root window, press.event is the root window and
        // press.child is the window the pointer was over (or 0 for root background).
        let window = press.child;
        if window == 0 {
            // Click on root window background: no window to focus.
            // Still replay the event (though there's no target application).
            let _ = self.conn.allow_events(Allow::REPLAY_POINTER, CURRENT_TIME);
            return;
        }

        if !self.sess().is_managed(window) || !self.accepts_user_actions() {
            // Click on an unmanaged window (dock, panel, override-redirect,
            // etc.) or during shutdown must not change focus of managed
            // windows. Still replay the event so the target receives the click.
            let _ = self.conn.allow_events(Allow::REPLAY_POINTER, CURRENT_TIME);
            return;
        }

        tracing::debug!(window, "ButtonPress on managed window, focusing");
        let result = self.sess().focus(window);
        match result {
            Ok(()) => {
                self.apply_layout();
                // Replay the pointer event so the application receives the click.
                let _ = self.conn.allow_events(Allow::REPLAY_POINTER, CURRENT_TIME);
            }
            Err(err) => {
                tracing::debug!(window, %err, "focus on click failed");
                // Still replay the event even if focus failed.
                let _ = self.conn.allow_events(Allow::REPLAY_POINTER, CURRENT_TIME);
            }
        }
    }

    /// A mouse button was released. Normally replay the event so the
    /// application receives it; a press suppressed by the modal exit dialog
    /// consumes its release too. The grab uses SYNC mode for the pointer, so
    /// both press and release events are frozen until we call AllowEvents.
    fn on_button_release(&mut self, release: &ButtonReleaseEvent) {
        if self.suppressed_button == Some(release.detail) {
            self.suppressed_button = None;
            let _ = self.conn.allow_events(Allow::ASYNC_POINTER, CURRENT_TIME);
        } else {
            // Replay the pointer event so the application receives the release.
            let _ = self.conn.allow_events(Allow::REPLAY_POINTER, CURRENT_TIME);
        }
    }

    /// Execute one action. Never fatal: a failure is logged and the loop keeps
    /// running.
    fn run_action(&mut self, action: &Action) {
        match action {
            Action::Spawn { command } | Action::Exec { command } => self.spawn_command(command),
            Action::Focus { direction } => {
                let direction = self.config.layout.movement_axes.map_direction(*direction);
                self.focus_direction(core_direction(direction));
            }
            Action::Move { direction } => {
                let direction = self.config.layout.movement_axes.map_direction(*direction);
                self.move_window(core_direction(direction));
            }
            Action::Resize { direction } => {
                let direction = self.config.layout.movement_axes.map_direction(*direction);
                self.resize_window(core_direction(direction));
            }
            Action::Kill => self.kill_focused_window(),
            Action::Reload => self.reload_config(),
            Action::Workspace { number } => self.switch_workspace(*number),
            Action::MoveToWorkspace { number } => self.move_window_to_workspace(*number),
            Action::ToggleFloat => self.toggle_floating(),
            Action::ToggleFullscreen => self.toggle_fullscreen(),
            Action::Exit => self.request_exit_dialog(),
        }
    }

    /// Whether ordinary user actions may run right now.
    ///
    /// The modal exit dialog and every state from `Confirmed` onwards block
    /// new focus/move/workspace/key actions; `Cancelled` returns to normal.
    fn accepts_user_actions(&self) -> bool {
        matches!(
            self.shutdown_state,
            ShutdownState::Idle | ShutdownState::Cancelled
        )
    }

    /// Show a confirmation dialog, integrated into this event loop.
    ///
    /// The dialog owns only X11 IDs; its events are routed here by
    /// `handle_event`. Repeated requests while a dialog is active are ignored.
    /// It never grabs or confines the pointer; the temporary keyboard grab is
    /// released by `ExitDialog::close`.
    fn request_exit_dialog(&mut self) {
        if !self.accepts_user_actions() {
            tracing::debug!(
                state = ?self.shutdown_state,
                "exit request ignored: dialog active or shutdown already started"
            );
            return;
        }
        // `Cancelled` is a resting state: transition explicitly so a new
        // request starts from a known state and cannot create two dialogs.
        self.shutdown_state = ShutdownState::ExitRequested;

        let monitor = {
            let session = self.sess();
            session
                .workspace_screen(session.current_workspace())
                .unwrap_or(self.screen_rect)
        };
        // Capture the real X11 focus so cancel restores exactly what the user
        // had before the dialog, even when it was not a managed window.
        let previous_focus = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus)
            .or_else(|| self.sess().focused())
            .unwrap_or_else(|| Window::from(u32::from(InputFocus::POINTER_ROOT)));

        let dialog = match ExitDialog::new(
            &self.conn,
            self.root,
            self.depth,
            self.visual,
            monitor,
            previous_focus,
        ) {
            Ok(dialog) => dialog,
            Err(err) => {
                tracing::warn!(%err, "could not create exit dialog");
                self.shutdown_state = ShutdownState::Cancelled;
                return;
            }
        };
        // Install the temporary mouse grabs before the dialog window is
        // mapped: a click arriving right after it appears must already be
        // consumed instead of slipping through to the background client.
        self.exit_dialog = Some(dialog);
        self.refresh_button_grabs();
        let show_result = match self.exit_dialog.as_mut() {
            Some(dialog) => dialog.show(&self.conn),
            None => {
                self.shutdown_state = ShutdownState::Cancelled;
                self.refresh_button_grabs();
                return;
            }
        };
        if let Err(err) = show_result {
            tracing::warn!(%err, "could not show exit dialog");
            if let Some(mut dialog) = self.exit_dialog.take() {
                let _ = dialog.close(&self.conn);
            }
            self.shutdown_state = ShutdownState::Cancelled;
            self.refresh_button_grabs();
            return;
        }
        self.shutdown_state = ShutdownState::DialogShown;
        tracing::info!("exit confirmation dialog shown");
    }

    /// Route dialog-targeted X11 events to the active dialog.
    ///
    /// Returns `true` when the event belonged to the dialog and must not be
    /// handled as a normal WM event. All other events keep their usual path.
    fn route_exit_dialog_event(&mut self, event: &Event) -> bool {
        let Some(dialog) = self.exit_dialog.as_ref() else {
            return false;
        };
        let dialog_window = dialog.window();
        let targets_dialog = match event {
            Event::Expose(ev) => ev.window == dialog_window,
            Event::MotionNotify(ev) => ev.event == dialog_window,
            Event::ButtonPress(ev) => ev.event == dialog_window,
            Event::ButtonRelease(ev) => ev.event == dialog_window,
            Event::KeyPress(ev) => ev.event == dialog_window,
            Event::KeyRelease(ev) => ev.event == dialog_window,
            _ => false,
        };
        if !targets_dialog {
            return false;
        }
        let keysym = if let Event::KeyPress(press) = event {
            self.keyboard
                .as_ref()
                .and_then(|keyboard| keyboard.facts.keysym_of(press.detail, 0))
        } else {
            None
        };
        let outcome = {
            let Some(dialog) = self.exit_dialog.as_mut() else {
                return false;
            };
            dialog.handle_event(&self.conn, event, keysym)
        };
        if outcome.is_decided() {
            self.resolve_exit_dialog(outcome);
        }
        true
    }

    /// Apply the user's dialog decision. Only `Confirmed` can lead to shutdown;
    /// `Cancelled` restores focus, closes the dialog, and returns to normal.
    fn resolve_exit_dialog(&mut self, outcome: DialogOutcome) {
        let Some(mut dialog) = self.exit_dialog.take() else {
            return;
        };
        match outcome {
            DialogOutcome::Confirmed => {
                if let Err(err) = dialog.close(&self.conn) {
                    tracing::warn!(%err, "could not close exit dialog after confirmation");
                }
                self.shutdown_state = ShutdownState::Confirmed;
                tracing::info!("exit confirmed through dialog");
            }
            DialogOutcome::Cancelled => {
                dialog.restore_focus(&self.conn);
                if let Err(err) = dialog.close(&self.conn) {
                    tracing::warn!(%err, "could not close exit dialog after cancellation");
                }
                self.shutdown_state = ShutdownState::Cancelled;
                tracing::info!("exit cancelled through dialog");
            }
            DialogOutcome::None => {
                self.exit_dialog = Some(dialog);
            }
        }
        // Drop the temporary dialog mouse grabs (or restore the normal
        // click-to-focus grab plan) as soon as the dialog closes.
        self.refresh_button_grabs();
    }

    /// Enter the central shutdown cleanup. Idempotent and never touches client
    /// windows or the X server process.
    fn begin_shutdown(&mut self) {
        if matches!(
            self.shutdown_state,
            ShutdownState::ShuttingDown | ShutdownState::Done
        ) {
            return;
        }
        self.shutdown_state = ShutdownState::ShuttingDown;
        tracing::info!("starting controlled WM shutdown");
        self.shutdown_cleanup();
    }

    /// Release every resource owned by this WM instance exactly once.
    ///
    /// Called by `begin_shutdown` and, as a fallback for abnormal exits, by
    /// `Drop`. It closes the dialog, releases grabs, removes our EWMH root
    /// properties, destroys the supporting window, clears root subscriptions,
    /// restores cursor/DPMS, reaps exited children and flushes the connection.
    /// Client windows are deliberately left mapped and alive.
    fn shutdown_cleanup(&mut self) {
        if self.shutdown_state == ShutdownState::Done {
            return;
        }
        self.shutdown_state = ShutdownState::ShuttingDown;

        if let Some(mut dialog) = self.exit_dialog.take()
            && let Err(err) = dialog.close(&self.conn)
        {
            tracing::warn!(%err, "could not close active exit dialog during shutdown");
        }

        let keyboard_grabs = std::mem::take(&mut self.installed_grabs);
        self.ungrab_keys(&keyboard_grabs);
        let button_grabs = std::mem::take(&mut self.installed_button_grabs);
        self.ungrab_buttons(&button_grabs);

        // Clear our root event mask (including SubstructureRedirect) and RandR
        // event selection. This releases the display for the next WM.
        if let Err(err) = self
            .conn
            .change_window_attributes(
                self.root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            )
            .map_err(|err| err.to_string())
            .and_then(|cookie| cookie.check().map_err(|err| err.to_string()))
        {
            tracing::debug!(%err, "could not clear root event mask during shutdown");
        }
        if let Err(err) = self
            .conn
            .randr_select_input(self.root, NotifyMask::from(0u8))
            .map_err(|err| err.to_string())
            .and_then(|cookie| cookie.check().map_err(|err| err.to_string()))
        {
            tracing::debug!(%err, "could not clear RandR input selection during shutdown");
        }

        if self.ewmh_owned {
            self.ewmh_owned = false;
            for atom in [
                self.atoms.net_supported,
                self.atoms.net_supporting_wm_check,
                self.atoms.net_active_window,
                self.atoms.net_client_list,
                self.atoms.net_desktop_names,
                self.atoms.net_number_of_desktops,
                self.atoms.net_current_desktop,
            ] {
                if atom == 0 {
                    continue;
                }
                if let Err(err) = self
                    .conn
                    .delete_property(self.root, atom)
                    .map_err(|err| err.to_string())
                    .and_then(|cookie| cookie.check().map_err(|err| err.to_string()))
                {
                    tracing::debug!(
                        %err,
                        atom,
                        "could not delete EWMH root property during shutdown"
                    );
                }
            }
        }

        // Remove the single-instance PID property only if it still names this
        // process (never clobber a newer instance).
        let pid_atom = self.intern_atom(WM_PID_ATOM_NAME, true);
        if pid_atom != 0
            && self.read_recorded_pid(pid_atom) == Some(std::process::id())
            && let Err(err) = self
                .conn
                .delete_property(self.root, pid_atom)
                .map_err(|err| err.to_string())
                .and_then(|cookie| cookie.check().map_err(|err| err.to_string()))
        {
            tracing::debug!(%err, "could not delete WM PID property during shutdown");
        }

        if let Some(supporting) = self.supporting_window.take()
            && let Err(err) = self
                .conn
                .destroy_window(supporting)
                .map_err(|err| err.to_string())
                .and_then(|cookie| cookie.check().map_err(|err| err.to_string()))
        {
            tracing::debug!(%err, "could not destroy EWMH supporting window during shutdown");
        }

        if (self.custom_cursor.is_some() || self.cursor_image_path.is_some())
            && let Err(err) = self.reset_cursor_to_default()
        {
            tracing::debug!(%err, "could not restore default cursor during shutdown");
        }
        {
            let mut dpms = X11Dpms { conn: &self.conn };
            self.power.restore_on_exit(&mut dpms);
        }
        self.reap_children();
        // Stop and join the background state writer so the final state is
        // flushed before the process exits. Never blocks on client cleanup.
        self.persister.take();

        let _ = self.conn.flush();
        self.shutdown_state = ShutdownState::Done;
        tracing::info!("controlled WM shutdown cleanup complete");
    }

    /// Read-only view of the shutdown lifecycle (for unit tests).
    pub fn shutdown_state(&self) -> ShutdownState {
        self.shutdown_state
    }

    // -----------------------------------------------------------------------
    // Actions
    // -----------------------------------------------------------------------

    /// Start a command through `sh -c`, detached from the WM.
    ///
    /// Both `Spawn` and `Exec` run through a shell. `Spawn` is the action for
    /// starting an application (today most interestingly a terminal); `Exec`
    /// is for arbitrary commands and scripts. Since no terminal is tracked
    /// yet, both end up in the same place — they differ in what a config uses
    /// them for, not in how they are run.
    ///
    /// The child is put into its own process group so that it survives the WM
    /// (no terminal signals reach it), and its exit status is tracked so it can
    /// be reaped instead of becoming a zombie.
    fn spawn_command(&mut self, command: &str) {
        let mut child = Command::new("sh");
        child
            .arg("-c")
            .arg(command)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A new process group detaches the child from the WM's session: the
        // SIGHUP that reaching a stopped WM would send to a terminal's
        // children does not reach it.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            child.process_group(0);
        }
        // Editor launcher commands get the WM's actual config path and IPC
        // socket; other commands keep the inherited environment.
        for (key, value) in spawn_env(command, self.config_paths.as_ref()) {
            child.env(key, value);
        }
        match child.spawn() {
            Ok(child) => {
                tracing::info!(command, pid = child.id(), "started command");
                self.track_child(child);
            }
            Err(err) => {
                // A failing spawn (missing binary, bad command) is a config
                // problem, not a reason to stop the WM.
                tracing::error!(%err, command, "could not start the command");
            }
        }
    }

    /// Reap a spawned child on a dedicated waiter thread.
    ///
    /// The event loop blocks in `poll()` without a timeout while the WM is
    /// idle, so a child that exits between two X11 events would stay a zombie
    /// until some unrelated event arrived. `Child::wait()` on a small thread
    /// collects the exit status the moment the process exits, independent of
    /// the event loop.
    ///
    /// If the thread cannot be started (resource exhaustion), the child stays
    /// in `spawned`; [`Self::reap_children`] then collects it on the next loop
    /// iteration, and the loop uses a bounded poll timeout while such a
    /// fallback child exists.
    fn track_child(&mut self, child: Child) {
        let pid = child.id();
        // The thread takes the child out of the slot. If spawning the thread
        // fails, the slot still owns the handle, so it is never leaked and can
        // still be reaped.
        let slot = Arc::new(Mutex::new(Some(child)));
        let thread_slot = Arc::clone(&slot);
        let spawned = std::thread::Builder::new()
            .name(format!("i3neu-reap-{pid}"))
            .spawn(move || {
                let child = thread_slot.lock().ok().and_then(|mut slot| slot.take());
                if let Some(mut child) = child {
                    match child.wait() {
                        Ok(status) => tracing::debug!(pid, %status, "spawned command exited"),
                        Err(err) => tracing::warn!(%err, pid, "could not reap a spawned command"),
                    }
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(
                %err,
                pid,
                "could not start a child reaper; falling back to idle reaping"
            );
            if let Some(child) = slot.lock().ok().and_then(|mut slot| slot.take()) {
                self.spawned.push(child);
            }
        }
    }

    /// Reap spawned children that have exited (fallback path).
    ///
    /// Normally every child is already reaped by its own waiter thread and
    /// this is a no-op. It only does work for a child whose reaper thread
    /// could not be started — keeping that child out of the zombie state is
    /// still guaranteed, just on the next loop iteration instead of instantly.
    fn reap_children(&mut self) {
        let mut index = 0;
        while index < self.spawned.len() {
            let exited = match self.spawned[index].try_wait() {
                Ok(Some(status)) => Some(status),
                Ok(None) => {
                    index += 1; // still running: its handle stays
                    continue;
                }
                Err(err) => {
                    tracing::warn!(%err, "could not reap a spawned command");
                    // The child was already reaped elsewhere (ECHILD), so it
                    // cannot become a zombie; wait() answers the same error.
                    let mut gone = self.spawned.remove(index);
                    let _ = gone.wait();
                    continue;
                }
            };
            if let Some(status) = exited {
                let mut child = self.spawned.remove(index);
                tracing::debug!(pid = child.id(), %status, "spawned command exited");
                let _ = child.wait();
            }
        }
    }

    /// Handle RandR screen change notification (monitor hotplug/resolution change).
    fn on_randr_screen_change(&mut self, notify: &x11rb::protocol::randr::ScreenChangeNotifyEvent) {
        tracing::info!(
            width = notify.width,
            height = notify.height,
            "RandR screen change detected; re-detecting monitors"
        );
        // The root screen is the coordinate space struts are relative to.
        self.screen_rect = Rect::new(0, 0, u32::from(notify.width), u32::from(notify.height));
        // Re-detect monitors
        self.detect_monitors();
        // Re-apply layout for all workspaces
        self.apply_layout();
    }

    /// Move focus to the nearest window in the given direction.
    fn focus_direction(&mut self, direction: Direction) {
        if self.sess().focused().is_none() {
            tracing::debug!(?direction, "no window is focused; focus move ignored");
            return;
        }
        // Copy the result out of the lock first: `apply_layout` needs `&mut self`,
        // which the session guard would still borrow.
        let result = self.sess().focus_direction(direction);
        match result {
            Ok(()) => self.apply_layout(),
            Err(err) => tracing::debug!(%err, ?direction, "focus move went nowhere"),
        }
    }

    /// Move the focused window towards the given direction.
    fn move_window(&mut self, direction: Direction) {
        let Some(window) = self.sess().focused() else {
            tracing::debug!(?direction, "no window is focused; move ignored");
            return;
        };
        let result = self.sess().move_window(window, direction);
        match result {
            Ok(()) => self.apply_layout(),
            Err(err) => tracing::debug!(%err, ?direction, "window move went nowhere"),
        }
    }

    /// Resize the container holding the focused window by one step.
    fn resize_window(&mut self, direction: Direction) {
        let result = self.sess().resize(direction, RESIZE_STEP);
        match result {
            Ok(()) => self.apply_layout(),
            Err(err) => tracing::debug!(%err, ?direction, "resize went nowhere"),
        }
    }

    /// Switch to a different workspace.
    fn switch_workspace(&mut self, number: u32) {
        if number == 0 || number > 99 {
            tracing::warn!(
                workspace = number,
                "invalid workspace number (must be 1-99)"
            );
            return;
        }
        let previous = {
            let mut session = self.sess();
            session.switch_workspace(number)
        };
        if previous != number {
            tracing::debug!(from = previous, to = number, "switched workspace");
            // A new workspace is created without struts; apply the reservations
            // of the currently mapped docks before its windows are laid out.
            self.refresh_struts();
            // Update EWMH _NET_CURRENT_DESKTOP (0-indexed)
            self.update_current_desktop();
            // Update _NET_WM_DESKTOP for all managed windows
            self.update_window_desktop_hints();
            // Unmap windows from previous workspace, map windows for new workspace
            self.apply_workspace_switch(previous, number);
            tracing::debug!(from = previous, to = number, "workspace switch complete");
        } else {
            tracing::debug!(workspace = number, "already on this workspace");
        }
    }

    /// Move the focused window to a different workspace.
    fn move_window_to_workspace(&mut self, number: u32) {
        if number == 0 || number > 99 {
            tracing::warn!(
                workspace = number,
                "invalid workspace number (must be 1-99)"
            );
            return;
        }
        let Some(window) = self.sess().focused() else {
            tracing::debug!("move_to_workspace: no window is focused");
            return;
        };
        let current_ws = self.sess().current_workspace();
        let result = self.sess().move_window_to_workspace(window, number);
        match result {
            Ok(()) => {
                // Update the window's _NET_WM_DESKTOP hint
                self.set_window_desktop(window, number);
                // If moving to a different workspace, unmap the window
                if number != current_ws {
                    *self.intentional_unmaps.entry(window).or_insert(0) += 1;
                    let _ = self.conn.unmap_window(window);
                }
                self.apply_layout();
            }
            Err(err) => tracing::debug!(%err, "move to workspace failed"),
        }
    }

    /// Close the focused window: politely first, forcefully if it does not
    /// offer the `WM_DELETE_WINDOW` protocol.
    ///
    /// A window without a focused window is a no-op, not a crash.
    fn kill_focused_window(&mut self) {
        let Some(window) = self.sess().focused() else {
            tracing::debug!("kill: no window is focused; nothing to close");
            return;
        };
        if self.supports_protocol(window, self.atoms.delete_window) {
            tracing::debug!(window, "asking the client to close its window");
            self.request_close(window);
            return;
        }
        // No WM_DELETE_WINDOW: the client cannot be asked, so its connection is
        // closed and the server destroys its windows.
        tracing::debug!(
            window,
            "closing the window's connection (no WM_DELETE_WINDOW)"
        );
        self.force_close(window);
    }

    /// Toggle fullscreen state of the focused window and publish it through
    /// `_NET_WM_STATE`. External clients use the corresponding ClientMessage
    /// path in [`Self::on_net_wm_state`].
    fn toggle_fullscreen(&mut self) {
        let Some(window) = self.sess().focused() else {
            tracing::debug!("toggle_fullscreen: no window is focused");
            return;
        };
        if self.atoms.net_wm_state == 0 || self.atoms.net_wm_state_fullscreen == 0 {
            tracing::debug!("toggle_fullscreen: EWMH atoms not available");
            return;
        }
        let is_fullscreen = self.sess().is_fullscreen(window);
        if let Err(err) = self.sess().toggle_fullscreen(window) {
            tracing::debug!(window, %err, "toggle_fullscreen failed");
            return;
        }

        // A keybinding is already handled by the WM, so no synthetic client
        // message is needed. Publish the resulting state directly.
        self.update_window_fullscreen_property(window, !is_fullscreen);
        // Re-apply layout to position/size the fullscreen window
        self.apply_layout();
    }

    /// Update the _NET_WM_STATE property on a window to reflect fullscreen state.
    fn update_window_fullscreen_property(&self, window: Window, fullscreen: bool) {
        if self.atoms.net_wm_state == 0 || self.atoms.net_wm_state_fullscreen == 0 {
            return;
        }
        let mut states = Vec::new();
        if fullscreen {
            states.push(self.atoms.net_wm_state_fullscreen);
        }
        // Read existing states and preserve non-fullscreen ones
        if let Ok(reply) = self.conn.get_property(
            false,
            window,
            self.atoms.net_wm_state,
            AtomEnum::ATOM,
            0,
            64,
        ) && let Ok(reply) = reply.reply()
            && reply.format == 32
        {
            for chunk in reply.value.as_chunks::<4>().0 {
                let atom = u32::from_ne_bytes(*chunk);
                if atom != self.atoms.net_wm_state_fullscreen && atom != 0 {
                    states.push(atom);
                }
            }
        }
        // Write the updated state list
        let data: Vec<u8> = states.iter().flat_map(|s| s.to_ne_bytes()).collect();
        let data_len = (data.len() / 4) as u32; // 4 bytes per u32
        let _ = self.conn.change_property(
            PropMode::REPLACE,
            window,
            self.atoms.net_wm_state,
            AtomEnum::ATOM,
            32,
            data_len,
            &data,
        );
    }

    /// Read the EWMH state atoms currently set on a window.
    fn get_window_ewmh_states(&self, window: Window) -> Vec<u32> {
        if self.atoms.net_wm_state == 0 {
            return Vec::new();
        }
        let Ok(cookie) = self.conn.get_property(
            false,
            window,
            self.atoms.net_wm_state,
            AtomEnum::ATOM,
            0,
            64,
        ) else {
            return Vec::new();
        };
        let Ok(reply) = cookie.reply() else {
            return Vec::new();
        };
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
    }

    /// Synchronize the live EWMH window states with the session.
    ///
    /// Returns `true` when the fullscreen state changed and the caller must
    /// apply a new layout. Urgency changes only update the session metadata;
    /// they never affect window geometry.
    fn sync_window_ewmh_state(&self, window: Window) -> bool {
        let states = self.get_window_ewmh_states(window);
        let fullscreen = self.atoms.net_wm_state_fullscreen != 0
            && states.contains(&self.atoms.net_wm_state_fullscreen);
        let urgent = self.atoms.net_wm_state_demands_attention != 0
            && states.contains(&self.atoms.net_wm_state_demands_attention);

        let mut session = self.sess();
        if !session.is_managed(window) {
            return false;
        }
        let fullscreen_changed = session.is_fullscreen(window) != fullscreen;
        if let Err(err) = session.set_fullscreen(window, fullscreen) {
            tracing::debug!(window, %err, "set_fullscreen from EWMH state failed");
        }
        if let Err(err) = session.set_urgent(window, urgent) {
            tracing::debug!(window, %err, "set_urgent from EWMH state failed");
        }
        fullscreen_changed
    }

    /// Toggle floating state of the focused window.
    fn toggle_floating(&mut self) {
        let Some(window) = self.sess().focused() else {
            tracing::debug!("toggle_floating: no window is focused");
            return;
        };
        if let Err(err) = self.sess().toggle_floating(window) {
            tracing::debug!(window, %err, "toggle_floating failed");
            return;
        }
        // Re-apply layout (floating windows are excluded from tiling)
        self.apply_layout();
    }

    /// Check if a window is a dialog (has WM_TRANSIENT_FOR set).
    fn is_dialog_window(&self, window: Window) -> bool {
        let atom = self.atoms.wm_transient_for;
        if atom == 0 {
            return false;
        }
        let reply = match self
            .conn
            .get_property(false, window, atom, AtomEnum::WINDOW, 0, 1)
        {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        reply.format == 32 && !reply.value.is_empty()
    }

    /// Whether the window advertises `protocol` in its `WM_PROTOCOLS`.
    fn supports_protocol(&self, window: Window, protocol: u32) -> bool {
        if protocol == 0 {
            return false; // atom never interned
        }
        let reply = match self.conn.get_property(
            false,
            window,
            self.atoms.wm_protocols,
            AtomEnum::ATOM,
            0,
            64,
        ) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply,
                Err(err) => {
                    tracing::debug!(window, %err, "could not read WM_PROTOCOLS");
                    return false;
                }
            },
            Err(err) => {
                tracing::debug!(window, %err, "could not request WM_PROTOCOLS");
                return false;
            }
        };
        if reply.format != 32 {
            return false;
        }
        // Format 32 means 4 bytes per atom; x11rb decodes multi-byte values
        // in native byte order, exactly like its own atom list parsing.
        // `as_chunks` splits the value into exactly those groups (a trailing
        // partial group cannot exist for well-formed ATOM data).
        reply
            .value
            .as_chunks::<4>()
            .0
            .iter()
            .any(|chunk| u32::from_ne_bytes(*chunk) == protocol)
    }

    /// Send the `WM_DELETE_WINDOW` client message, so a well-behaved client can
    /// clean up and exit.
    fn request_close(&self, window: Window) {
        let message = ClientMessageEvent::new(
            32,
            window,
            self.atoms.wm_protocols,
            ClientMessageData::from([self.atoms.delete_window, CURRENT_TIME, 0, 0, 0]),
        );
        if let Ok(cookie) = self
            .conn
            .send_event(false, window, EventMask::NO_EVENT, message)
            && let Err(err) = cookie.check()
        {
            tracing::debug!(window, %err, "WM_DELETE_WINDOW could not be delivered");
        }
    }

    /// Close the connection that owns the window, which destroys its windows.
    fn force_close(&self, window: Window) {
        if let Err(err) = self.conn.kill_client(window) {
            tracing::debug!(window, %err, "closing the client connection failed");
        }
    }

    /// Re-read the config file, validate it, and publish it — the same path an
    /// IPC `reload` request takes, so both reload triggers behave identically.
    fn reload_config(&mut self) {
        let Some(paths) = self.config_paths.clone() else {
            tracing::error!("reload keybinding used, but no config path is known");
            return;
        };
        if self.reload_signal.is_none() {
            // Nobody else listens (no IPC side attached to this backend): still
            // publish locally, so this backend applies what it just read.
            self.reload_signal = Some(Arc::new(ReloadSignal::new(self.config.clone())));
        }
        let Some(signal) = self.reload_signal.clone() else {
            return;
        };
        match reload_from_disk(&paths.path, &paths.backup, &signal) {
            Ok(report) => {
                tracing::info!(?report.source, "config reloaded by keybinding");
                // `reload_from_disk` published a new generation, so this can
                // only find one — apply it right away instead of waiting for the
                // next event to arrive.
                self.apply_pending_config();
            }
            Err(err) => {
                // An invalid config is rejected; the running one (and its
                // grabs) stay untouched.
                tracing::warn!(%err, "config reload rejected; the running config stays active");
            }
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
    /// `WM_NAME`. Both requests are sent before waiting for either reply so a
    /// missing UTF-8 title does not cost two serial server round-trips.
    fn window_title(&self, window: Window) -> Option<String> {
        fn decode(reply: x11rb::protocol::xproto::GetPropertyReply) -> Option<String> {
            String::from_utf8(reply.value)
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
        }

        let utf8 = (self.atoms.net_wm_name != 0)
            .then(|| {
                self.conn.get_property(
                    false,
                    window,
                    self.atoms.net_wm_name,
                    self.atoms.utf8_string,
                    0,
                    4096,
                )
            })
            .and_then(Result::ok);
        let legacy = self
            .conn
            .get_property(
                false,
                window,
                self.atoms.wm_name,
                u32::from(AtomEnum::STRING),
                0,
                4096,
            )
            .ok();
        utf8.and_then(|cookie| cookie.reply().ok())
            .and_then(decode)
            .or_else(|| {
                legacy
                    .and_then(|cookie| cookie.reply().ok())
                    .and_then(decode)
            })
    }

    /// Publish the authoritative list of windows managed by this WM.
    ///
    /// `_NET_CLIENT_LIST` is the EWMH source that distinguishes managed clients
    /// from unrelated root children. It contains windows on every workspace,
    /// including windows currently unmapped because another workspace is active.
    fn update_client_list(&mut self) {
        if self.atoms.net_client_list == 0 {
            return;
        }

        let mut windows = {
            let session = self.sess();
            session
                .workspace_numbers()
                .into_iter()
                .flat_map(|number| session.managed_ids_on_workspace(number))
                .collect::<Vec<_>>()
        };
        windows.sort_unstable();
        windows.dedup();
        if self.published_client_list.as_ref() == Some(&windows) {
            return;
        }

        let data: Vec<u8> = windows
            .iter()
            .flat_map(|window| window.to_ne_bytes())
            .collect();
        if let Ok(cookie) = self.conn.change_property(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_client_list,
            AtomEnum::WINDOW,
            32,
            windows.len() as u32,
            &data,
        ) {
            let _ = cookie.check();
        }
        self.published_client_list = Some(windows);
    }

    /// Update the EWMH _NET_CURRENT_DESKTOP property (0-indexed).
    fn update_current_desktop(&self) {
        if self.atoms.net_current_desktop == 0 {
            return;
        }
        let current = self.sess().current_workspace();
        if current == 0 {
            return;
        }
        // EWMH uses 0-indexed desktops
        let desktop = current - 1;
        let data = desktop.to_ne_bytes();
        let _ = self.conn.change_property(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_current_desktop,
            AtomEnum::CARDINAL,
            32,
            1,
            &data,
        );
    }

    /// Update the EWMH _NET_ACTIVE_WINDOW property when focus actually changed.
    fn update_active_window(&mut self, window: Option<Window>) {
        if self.atoms.net_active_window == 0 || self.published_active_window == window {
            return;
        }
        let window_id = window.unwrap_or(0);
        let data = window_id.to_ne_bytes();
        let _ = self.conn.change_property(
            PropMode::REPLACE,
            self.root,
            self.atoms.net_active_window,
            AtomEnum::WINDOW,
            32,
            1,
            &data,
        );
        self.published_active_window = window;
    }

    /// Update the EWMH _NET_NUMBER_OF_DESKTOPS and _NET_DESKTOP_NAMES.
    fn update_desktop_count_and_names(&self) {
        tracing::debug!(
            net_number_of_desktops = self.atoms.net_number_of_desktops,
            net_desktop_names = self.atoms.net_desktop_names,
            "update_desktop_count_and_names called"
        );
        if self.atoms.net_number_of_desktops == 0 && self.atoms.net_desktop_names == 0 {
            tracing::debug!("update_desktop_count_and_names: atoms are 0, returning");
            return;
        }
        let session = self.sess();
        let numbers = session.workspace_numbers();
        tracing::debug!(?numbers, "workspace_numbers");
        if numbers.is_empty() {
            tracing::debug!(
                "update_desktop_count_and_names: workspace_numbers is empty, returning"
            );
            return;
        }
        let max_desktop = *numbers.last().unwrap_or(&1);
        if self.atoms.net_number_of_desktops != 0 {
            let data = max_desktop.to_ne_bytes();
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                self.root,
                self.atoms.net_number_of_desktops,
                AtomEnum::CARDINAL,
                32,
                1,
                &data,
            );
        }
        if self.atoms.net_desktop_names != 0 && self.atoms.utf8_string != 0 {
            let names: Vec<String> = numbers.iter().map(|n| n.to_string()).collect();
            let data: Vec<u8> = names
                .iter()
                .flat_map(|s| {
                    let mut bytes = s.as_bytes().to_vec();
                    bytes.push(0); // null terminator
                    bytes
                })
                .collect();
            let _ = self.conn.change_property(
                PropMode::REPLACE,
                self.root,
                self.atoms.net_desktop_names,
                self.atoms.utf8_string,
                8,
                data.len() as u32,
                &data,
            );
        }
        // Flush to ensure the property changes are sent to the X server
        let _ = self.conn.flush();
    }

    /// Set the _NET_WM_DESKTOP property on a window if it changed.
    fn set_window_desktop(&mut self, window: Window, desktop: u32) {
        if self.published_window_desktops.get(&window) == Some(&desktop) {
            return;
        }
        let net_wm_desktop = if self.atoms.net_wm_desktop != 0 {
            self.atoms.net_wm_desktop
        } else {
            // Lazy-create the atom if it doesn't exist yet (e.g., on a fresh X session).
            self.intern_atom("_NET_WM_DESKTOP", false)
        };
        if net_wm_desktop == 0 {
            return;
        }
        // EWMH uses 0-indexed desktops; 0xFFFFFFFF means "all desktops"
        let ewmh_desktop = if desktop == 0 {
            0xFFFFFFFF
        } else {
            desktop - 1
        };
        let data = ewmh_desktop.to_ne_bytes();
        let _ = self.conn.change_property(
            PropMode::REPLACE,
            window,
            net_wm_desktop,
            AtomEnum::CARDINAL,
            32,
            1,
            &data,
        );
        self.published_window_desktops.insert(window, desktop);
    }

    /// Update _NET_WM_DESKTOP for new or moved managed windows only.
    fn update_window_desktop_hints(&mut self) {
        if self.atoms.net_wm_desktop == 0 {
            return;
        }
        let assignments = {
            let session = self.sess();
            session
                .workspace_numbers()
                .into_iter()
                .flat_map(|number| {
                    session
                        .managed_ids_on_workspace(number)
                        .into_iter()
                        .map(move |window| (window, number))
                })
                .collect::<Vec<_>>()
        };
        let managed = assignments
            .iter()
            .map(|(window, _)| *window)
            .collect::<HashSet<_>>();
        self.published_window_desktops
            .retain(|window, _| managed.contains(window));
        for (window, workspace) in assignments {
            self.set_window_desktop(window, workspace);
        }
    }

    /// Apply workspace switch: unmap windows from previous workspace, map for new.
    fn apply_workspace_switch(&mut self, previous: u32, current: u32) {
        tracing::debug!(previous, current, "apply_workspace_switch");
        // Unmap all windows from the previous workspace
        let prev_windows = self.sess().managed_ids_on_workspace(previous);
        tracing::debug!(?prev_windows, "unmapping windows from previous workspace");
        for window in prev_windows {
            *self.intentional_unmaps.entry(window).or_insert(0) += 1;
            // Remove border from unmapped windows
            let _ = self
                .conn
                .configure_window(window, &ConfigureWindowAux::new().border_width(0));
            if let Some(applied) = self.applied_windows.get_mut(&window) {
                applied.border_width = 0;
            }
            let _ = self.conn.unmap_window(window);
        }

        // Map all windows from the current workspace
        let curr_windows = self.sess().managed_ids_on_workspace(current);
        tracing::debug!(?curr_windows, "mapping windows from current workspace");
        for window in curr_windows {
            let _ = self.conn.map_window(window);
        }

        // Apply layout for the new workspace
        self.apply_layout();

        // Flush to ensure unmap/map take effect
        let _ = self.conn.flush();

        // Update EWMH desktop count/names
        self.update_desktop_count_and_names();
    }

    /// Push changed session state to the X server and focus the focused window.
    /// With multi-monitor, applies layout for all workspaces on their assigned monitors.
    fn apply_layout(&mut self) {
        let start = Instant::now();
        // Copy everything needed out under one lock. In particular, do not take
        // the session mutex once per window while IPC readers are active.
        let (focused, current_ws, workspace_layouts) = {
            let session = self.sess();
            let focused = session.focused();
            let current_ws = session.current_workspace();
            let mut layouts = Vec::new();
            for ws_num in session.workspace_numbers() {
                if let Some(ws) = session.workspace(ws_num) {
                    let ws_layout = ws.layout();
                    let stale = ws.layout_is_stale();
                    for (window, rect) in ws_layout {
                        layouts.push((ws_num, window, rect, stale, session.is_fullscreen(window)));
                    }
                }
            }
            (focused, current_ws, layouts)
        };
        const FOCUSED_BORDER_WIDTH: u32 = 2;
        let focus_border_pixel = self.focus_border_pixel.unwrap_or(0x00ff00);
        let unfocus_border_pixel = self.unfocus_border_pixel.unwrap_or(0x333333);

        let live_windows = workspace_layouts
            .iter()
            .map(|(_, window, _, _, _)| *window)
            .collect::<HashSet<_>>();
        let window_count = workspace_layouts.len();
        self.applied_windows
            .retain(|window, _| live_windows.contains(window));

        for (ws_num, window, rect, layout_is_stale, is_fullscreen) in workspace_layouts {
            let focused_here = Some(window) == focused && current_ws == ws_num;
            let border_width = if is_fullscreen {
                0
            } else if focused_here {
                FOCUSED_BORDER_WIDTH
            } else {
                0
            };
            let border_pixel = if is_fullscreen {
                None
            } else if focused_here {
                Some(focus_border_pixel)
            } else {
                Some(unfocus_border_pixel)
            };
            let raised = focused_here || is_fullscreen;
            let previous = self.applied_windows.get(&window).copied();

            if layout_is_stale {
                tracing::warn!(
                    workspace = ws_num,
                    window,
                    "layout is stale; skipping window geometry updates but keeping focus/EWMH"
                );
                // Match the previous stale-frame behavior: only the focused
                // non-fullscreen border is refreshed. Do not cache unapplied
                // geometry, so a later valid frame is always sent.
                if focused_here
                    && !is_fullscreen
                    && previous.and_then(|state| state.border_pixel) != border_pixel
                {
                    let attr_aux =
                        ChangeWindowAttributesAux::new().border_pixel(focus_border_pixel);
                    let _ = self.conn.change_window_attributes(window, &attr_aux);
                    if let Some(state) = self.applied_windows.get_mut(&window) {
                        state.border_pixel = border_pixel;
                    }
                }
                continue;
            }

            let desired = AppliedWindowState {
                rect,
                border_width,
                border_pixel,
                raised,
            };
            let configure_needed = previous.is_none_or(|state| {
                state.rect != rect
                    || state.border_width != border_width
                    || (!state.raised && raised)
            });
            if configure_needed {
                let aux = ConfigureWindowAux::new()
                    .x(rect.x)
                    .y(rect.y)
                    .width(rect.width)
                    .height(rect.height);
                let aux = if raised {
                    aux.stack_mode(StackMode::ABOVE).border_width(border_width)
                } else {
                    aux.border_width(border_width)
                };
                let _ = self.conn.configure_window(window, &aux);
            }

            if previous.and_then(|state| state.border_pixel) != border_pixel
                && let Some(pixel) = border_pixel
            {
                let attr_aux = ChangeWindowAttributesAux::new().border_pixel(pixel);
                let _ = self.conn.change_window_attributes(window, &attr_aux);
            }
            self.applied_windows.insert(window, desired);
        }

        if let Some(focused) = focused
            && self.exit_dialog.is_none()
        {
            let _ = self
                .conn
                .set_input_focus(InputFocus::POINTER_ROOT, focused, CURRENT_TIME);
        }
        self.update_active_window(focused);
        self.update_window_desktop_hints();
        self.update_client_list();
        // Tree or focus changed: persist the new state. Disk I/O remains on the
        // background writer; only the required state snapshot is made here.
        self.persist_state();
        tracing::debug!(
            section = "apply_layout",
            elapsed_us = start.elapsed().as_micros(),
            window_count,
            "layout applied to X server"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colors_are_parsed_into_x11_rgb_components() {
        assert_eq!(parse_hex_color("#ff8000"), Some((65535, 32896, 0)));
        assert_eq!(parse_hex_color("00ff00"), Some((0, 65535, 0)));
        assert_eq!(parse_hex_color("#GG0000"), None);
        assert_eq!(parse_hex_color("#fff"), None);
        assert_eq!(parse_hex_color(""), None);
    }

    #[test]
    fn cursor_bitmap_uses_lsb_first_bits_and_pads_each_scanline() {
        let data = encode_x11_bitmap(
            3,
            2,
            |x, y| x == 1 && y == 0,
            8,
            8,
            ImageOrder::LSB_FIRST,
            ImageOrder::LSB_FIRST,
        )
        .expect("valid bitmap");

        assert_eq!(data, vec![0b0000_0010, 0]);
    }

    #[test]
    fn cursor_bitmap_honors_msb_first_bit_order() {
        let data = encode_x11_bitmap(
            8,
            1,
            |x, _| x == 0,
            8,
            8,
            ImageOrder::MSB_FIRST,
            ImageOrder::LSB_FIRST,
        )
        .expect("valid bitmap");

        assert_eq!(data, vec![0b1000_0000]);
    }

    #[test]
    fn cursor_bitmap_honors_image_byte_order() {
        let lsb = encode_x11_bitmap(
            1,
            1,
            |_, _| true,
            32,
            32,
            ImageOrder::LSB_FIRST,
            ImageOrder::LSB_FIRST,
        )
        .expect("valid bitmap");
        let msb = encode_x11_bitmap(
            1,
            1,
            |_, _| true,
            32,
            32,
            ImageOrder::LSB_FIRST,
            ImageOrder::MSB_FIRST,
        )
        .expect("valid bitmap");

        assert_eq!(lsb, vec![1, 0, 0, 0]);
        assert_eq!(msb, vec![0, 0, 0, 1]);
    }

    #[test]
    fn cursor_bitmap_uses_the_servers_scanline_padding() {
        let data = encode_x11_bitmap(
            1,
            2,
            |_, y| y == 1,
            8,
            32,
            ImageOrder::LSB_FIRST,
            ImageOrder::LSB_FIRST,
        )
        .expect("valid bitmap");

        assert_eq!(data, vec![0, 0, 0, 0, 1, 0, 0, 0]);
    }

    #[test]
    fn cursor_bitmap_supports_sixteen_bit_units_and_independent_orders() {
        let data = encode_x11_bitmap(
            1,
            1,
            |_, _| true,
            16,
            16,
            ImageOrder::MSB_FIRST,
            ImageOrder::MSB_FIRST,
        )
        .expect("valid bitmap");

        assert_eq!(data, vec![0x80, 0x00]);
    }

    #[test]
    fn cursor_bitmap_supports_units_smaller_than_scanline_padding() {
        let data = encode_x11_bitmap(
            1,
            1,
            |_, _| true,
            8,
            32,
            ImageOrder::LSB_FIRST,
            ImageOrder::LSB_FIRST,
        )
        .expect("valid bitmap");

        assert_eq!(data, vec![0x01, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn cursor_bitmap_rejects_invalid_server_formats_and_empty_images() {
        assert!(
            encode_x11_bitmap(
                1,
                1,
                |_, _| true,
                24,
                32,
                ImageOrder::LSB_FIRST,
                ImageOrder::LSB_FIRST,
            )
            .is_err()
        );
        assert!(
            encode_x11_bitmap(
                1,
                1,
                |_, _| true,
                32,
                16,
                ImageOrder::LSB_FIRST,
                ImageOrder::LSB_FIRST,
            )
            .is_err()
        );
        assert!(
            encode_x11_bitmap(
                0,
                1,
                |_, _| true,
                8,
                8,
                ImageOrder::LSB_FIRST,
                ImageOrder::LSB_FIRST,
            )
            .is_err()
        );
    }

    #[test]
    fn cursor_dimensions_are_bounded_before_decoding() {
        assert!(X11Backend::validate_cursor_dimensions(0, 1).is_err());
        assert!(X11Backend::validate_cursor_dimensions(1, 0).is_err());
        assert!(X11Backend::validate_cursor_dimensions(MAX_CURSOR_WIDTH + 1, 1).is_err());
        assert!(X11Backend::validate_cursor_dimensions(1, MAX_CURSOR_HEIGHT + 1).is_err());
        assert!(
            X11Backend::validate_cursor_dimensions(MAX_CURSOR_WIDTH, MAX_CURSOR_HEIGHT).is_ok()
        );
    }
    // -----------------------------------------------------------------
    // Editor launcher environment: the WM passes its actual config path
    // and IPC socket to spawned editor launcher commands.
    // -----------------------------------------------------------------

    fn paths_with(dir: &std::path::Path, config_name: &str, socket_name: &str) -> ConfigPaths {
        ConfigPaths {
            path: dir.join(config_name),
            backup: dir.join(format!("{config_name}.bak")),
            socket: dir.join(socket_name),
        }
    }

    #[test]
    fn spawn_env_always_returns_empty() {
        let dir =
            std::env::temp_dir().join(format!("i3neu-wm-x11-test-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let paths = paths_with(&dir, "my config.toml", "my socket.sock");

        // No command receives special treatment anymore: the configuration
        // editor (GUI) has been removed, so spawns keep the inherited env.
        assert!(spawn_env("config", Some(&paths)).is_empty());
        assert!(spawn_env("xterm", Some(&paths)).is_empty());
        assert!(spawn_env("sleep 5", Some(&paths)).is_empty());
        assert!(spawn_env("config", None).is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn spawned_command_keeps_inherited_environment() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-x11-child-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // Paths with spaces: the OsString values must survive untouched.
        let config_path = dir.join("my config.toml");
        let socket_path = dir.join("my socket.sock");
        let paths = ConfigPaths {
            path: config_path.clone(),
            backup: dir.join("my config.toml.bak"),
            socket: socket_path.clone(),
        };

        // A normal command keeps the inherited environment: spawn_env returns
        // no entries, so nothing is overridden.
        let command = "printf '%s\\n' \"$I3NEU_CONFIG_PATH\" \"$I3NEU_IPC_SOCKET\"";
        let mut child = Command::new("sh");
        child.arg("-c").arg(command);
        child.env("I3NEU_CONFIG_PATH", "inherited-wrong.toml");
        child.env("I3NEU_IPC_SOCKET", "inherited-wrong.sock");
        for (key, value) in spawn_env("config", Some(&paths)) {
            child.env(key, value);
        }
        let output = child.output().expect("spawn sh");
        assert!(output.status.success());

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("inherited-wrong.toml"));
        assert_eq!(lines.next(), Some("inherited-wrong.sock"));

        // A normal command keeps the inherited environment: the variable
        // is not set, so the shell expands it to an empty string.
        let mut child = Command::new("sh");
        child.arg("-c").arg("printf '%s\\n' \"$I3NEU_CONFIG_PATH\"");
        let output = child.output().expect("spawn sh");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(stdout, "\n");

        std::fs::remove_dir_all(&dir).ok();
    }
}
