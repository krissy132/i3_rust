//! Unix-socket transport for the IPC protocol (Unix only).
//!
//! The WM runs a [`Server`] on a socket path; the GUI and CLI clients use
//! [`connect`] to reach it and exchange framed JSON lines (see
//! [`crate::framing`]).

use std::io;
use std::path::{Path, PathBuf};

use std::os::unix::net::{UnixListener, UnixStream};

use crate::framing::{read_line, write_line};

/// The conventional socket path: `$XDG_RUNTIME_DIR/i3neu/ipc.sock`.
///
/// Returns `None` if `XDG_RUNTIME_DIR` is not set (the WM then falls back to
/// its own choice; see the `wm` crate).
pub fn default_socket_path() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(runtime).join("i3neu").join("ipc.sock"))
}

/// One connected peer (client-side or server-side): a buffered stream that
/// speaks the framed line protocol.
pub struct Conn {
    reader: std::io::BufReader<UnixStream>,
}

impl Conn {
    fn new(stream: UnixStream) -> Self {
        Self {
            reader: std::io::BufReader::new(stream),
        }
    }

    /// Read one framed line, or `None` on EOF.
    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        read_line(&mut self.reader)
    }

    /// Write one framed line.
    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        write_line(self.reader.get_mut(), line)
    }
}

/// Connect to a WM server socket.
pub fn connect(path: &Path) -> io::Result<Conn> {
    let stream = UnixStream::connect(path)?;
    Ok(Conn::new(stream))
}

/// A server listening on a Unix socket.
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
}

impl Server {
    /// Bind a server socket at `path`.
    ///
    /// A stale socket file left behind by a previous (crashed) run is removed
    /// first, so starting the WM again always works.
    pub fn bind(path: &Path) -> io::Result<Self> {
        // Clean up stale sockets from previous runs.
        let _ = std::fs::remove_file(path);
        // Ensure the parent directory exists (e.g. $XDG_RUNTIME_DIR/i3neu).
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(path)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// The path the server is listening on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Wait for the next client connection.
    pub fn accept(&self) -> io::Result<Conn> {
        let (stream, _) = self.listener.accept()?;
        Ok(Conn::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_socket_path_uses_xdg_runtime_dir() {
        // Set/unset the env var in a controlled way is racy across threads;
        // just check the shape when the var is present.
        if std::env::var_os("XDG_RUNTIME_DIR").is_some() {
            let path = default_socket_path().unwrap();
            assert!(path.ends_with("i3neu/ipc.sock"));
        }
    }

    #[test]
    fn server_and_client_exchange_lines() {
        let dir = std::env::temp_dir().join("i3neu-protocol-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");

        let server = Server::bind(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().unwrap();
            let line = conn.read_line().unwrap().unwrap();
            conn.write_line(&format!("echo:{line}")).unwrap();
        });

        let mut client = connect(&path).unwrap();
        client.write_line("ping").unwrap();
        assert_eq!(client.read_line().unwrap().unwrap(), "echo:ping");

        handle.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn bind_cleans_stale_socket() {
        let dir = std::env::temp_dir().join("i3neu-protocol-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.sock");
        std::fs::write(&path, "not a socket").unwrap();
        // Must succeed despite the stale file.
        let _server = Server::bind(&path).unwrap();
    }
}
