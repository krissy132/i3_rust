//! IPC message types for talking to a running `i3neu` window manager.
//!
//! This crate defines **message types only** — no socket code, no X11, no
//! I/O (see `AGENTS.md`). The transport is JSON lines over a Unix socket,
//! implemented in `wm` (server) and CLI clients.
//!
//! Design rules:
//! - Every message is a single JSON object, tagged by a `"type"` field
//!   (`#[serde(tag = "type", rename_all = "snake_case")]`).
//! - Unknown fields are ignored on both sides, so older peers can talk to
//!   newer ones as long as the major `PROTOCOL_VERSION` matches.
//! - Replies are one-per-request; the server never pushes spontaneously.

pub mod framing;

#[cfg(unix)]
pub mod socket;

pub use framing::{read_line, write_line};

#[cfg(unix)]
pub use socket::{Conn, Server, connect, default_socket_path, resolve_socket_path};

use serde::{Deserialize, Serialize};

/// Major protocol version. Bump when a message shape changes in a way that
/// breaks older peers.
pub const PROTOCOL_VERSION: u32 = 1;

/// Environment variable clients and the server use to locate the IPC socket.
pub const SOCKET_ENV_VAR: &str = "I3NEU_IPC_SOCKET";

// ---------------------------------------------------------------------------
// Requests (client -> server)
// ---------------------------------------------------------------------------

/// A request from a client (CLI tool) to the running window manager.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Liveness check; the server answers with `Reply::Pong`.
    Ping,
    /// Ask for the server's protocol version.
    GetVersion,
    /// Ask for the list of workspaces.
    GetWorkspaces,
    /// Ask for the list of managed windows, optionally filtered by workspace.
    GetWindows {
        /// Workspace name to filter by; `None` means all workspaces.
        workspace: Option<String>,
    },
    /// Focus the given window (moves focus within its workspace).
    FocusWindow { window_id: u32 },
    /// Move the given window towards the given direction (swaps with the
    /// nearest neighbor).
    MoveWindow {
        window_id: u32,
        direction: Direction,
    },
    /// Resize the split container around the given window.
    ResizeWindow {
        window_id: u32,
        direction: Direction,
        /// Fraction of the container to grow (e.g. `0.05`).
        delta: f64,
    },
    /// Re-read and atomically apply the config file (backup first).
    ReloadConfig,
    /// Request a controlled shutdown of the window manager.
    ///
    /// Like the `Super + Shift + E` keybinding, this shows a confirmation
    /// dialog first — a direct IPC request must not bypass confirmation, so the
    /// dialog is opened on the WM's display and the WM exits only after an
    /// explicit confirmation.
    Exit,
    /// Ask the server for its currently active config, as TOML text.
    GetConfig,
}

// ---------------------------------------------------------------------------
// Replies (server -> client)
// ---------------------------------------------------------------------------

/// A reply from the window manager to a `Request`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    /// Answer to `Request::Ping`.
    Pong {
        /// Protocol version the server speaks.
        version: u32,
    },
    /// Answer to `Request::GetVersion`.
    Version {
        /// Protocol version the server speaks.
        version: u32,
    },
    /// Answer to `Request::GetWorkspaces`.
    Workspaces { workspaces: Vec<WorkspaceInfo> },
    /// Answer to `Request::GetWindows`.
    Windows { windows: Vec<WindowInfo> },
    /// Answer to `Request::GetConfig`.
    Config {
        /// The active configuration, serialized as TOML.
        toml: String,
    },
    /// Generic success (e.g. after a successful reload or move).
    Ok,
    /// Something went wrong.
    Error {
        /// Machine-readable error code (e.g. `"window_not_found"`).
        code: String,
        /// Human-readable message, safe to show to the user.
        message: String,
    },
}

impl Reply {
    /// Convenience constructor for an error reply.
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Reply::Error {
            code: code.into(),
            message: message.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared data types
// ---------------------------------------------------------------------------

/// A cardinal direction, mirroring the keybindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// One workspace as seen by a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    /// Workspace name, e.g. `"1"`.
    pub name: String,
    /// Whether this workspace is currently visible on its screen.
    pub focused: bool,
    /// Whether any window on this workspace demands attention.
    pub urgent: bool,
    /// Number of managed windows on this workspace.
    pub window_count: u32,
    /// Screen area the workspace tiles over.
    pub rect: RectInfo,
}

/// One managed window as seen by a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// X11 window id (stable while the window exists).
    pub window_id: u32,
    /// Window title (best effort; empty string if unknown).
    pub name: String,
    /// Class of the window (best effort; empty string if unknown).
    pub window_class: String,
    /// Workspace the window lives on.
    pub workspace: String,
    /// Whether this window currently holds focus.
    pub focused: bool,
    /// Whether the window demands attention.
    pub urgent: bool,
    /// Whether the window is floating (not tiled).
    pub floating: bool,
    /// Current on-screen geometry.
    pub rect: RectInfo,
}

/// An on-screen rectangle (X11 coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RectInfo {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl RectInfo {
    /// Create a rect from raw coordinates.
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

// ---------------------------------------------------------------------------
// Wire format helpers
// ---------------------------------------------------------------------------

/// Encode a request as a single JSON line (with trailing newline).
pub fn encode_line<T: Serialize>(value: &T) -> serde_json::Result<String> {
    let mut json = serde_json::to_string(value)?;
    json.push('\n');
    Ok(json)
}

/// Decode one JSON line into a request.
pub fn decode_request(line: &str) -> serde_json::Result<Request> {
    serde_json::from_str(line)
}

/// Decode one JSON line into a reply.
pub fn decode_reply(line: &str) -> serde_json::Result<Reply> {
    serde_json::from_str(line)
}
