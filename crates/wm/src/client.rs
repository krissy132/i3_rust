//! CLI client helpers for the `status` and `reload` subcommands.
//!
//! The client connects to the running WM's IPC socket, sends one request,
//! and prints the reply. On non-Unix platforms the IPC layer is unavailable,
//! so these commands report a clear error instead.

use i3neu_protocol::{Reply, Request};

#[cfg(unix)]
use crate::state::resolve_socket_path;

/// Send one request to the running WM and return its reply.
///
/// On non-Unix platforms this always fails with a descriptive error.
pub fn send_request(request: &Request) -> Result<Reply, ClientError> {
    #[cfg(unix)]
    {
        let path = resolve_socket_path(None).ok_or(ClientError::NoSocket(
            "no IPC socket path could be determined".into(),
        ))?;
        let mut conn = i3neu_protocol::socket::connect(&path).map_err(|err| {
            ClientError::NoSocket(format!("cannot connect to {}: {err}", path.display()))
        })?;
        // Serialize *without* the trailing newline: `Conn::write_line` appends
        // exactly one line terminator (double-framing a line would
        // desynchronize the request/reply stream).
        let line =
            serde_json::to_string(request).map_err(|err| ClientError::Internal(err.to_string()))?;
        conn.write_line(&line)
            .map_err(|err| ClientError::Io(err.to_string()))?;
        let reply_line = conn
            .read_line()
            .map_err(|err| ClientError::Io(err.to_string()))?
            .ok_or_else(|| ClientError::Io("server closed the connection".into()))?;
        i3neu_protocol::decode_reply(&reply_line)
            .map_err(|err| ClientError::Internal(err.to_string()))
    }
    #[cfg(not(unix))]
    {
        let _ = request;
        Err(ClientError::UnsupportedPlatform)
    }
}

/// Errors a client can hit.
#[derive(Debug)]
pub enum ClientError {
    /// No socket path or the socket is unreachable (WM not running?).
    #[cfg(unix)]
    NoSocket(String),
    /// I/O error while talking to the WM.
    #[cfg(unix)]
    Io(String),
    /// The WM sent something we cannot parse.
    #[cfg(unix)]
    Internal(String),
    /// IPC requires a Unix system; this is Windows (or another platform).
    UnsupportedPlatform,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(unix)]
            ClientError::NoSocket(msg) => write!(f, "{msg} (is i3neu running?)"),
            #[cfg(unix)]
            ClientError::Io(msg) => write!(f, "IPC I/O error: {msg}"),
            #[cfg(unix)]
            ClientError::Internal(msg) => write!(f, "IPC protocol error: {msg}"),
            ClientError::UnsupportedPlatform => {
                write!(f, "i3neu IPC requires a Unix system")
            }
        }
    }
}

impl std::error::Error for ClientError {}
