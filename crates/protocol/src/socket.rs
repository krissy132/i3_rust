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
    /// A leftover socket file from a previous (crashed) run would make
    /// `UnixListener::bind` fail with `EADDRINUSE`. Stale and live sockets are
    /// told apart by trying to connect first: if a peer answers, the socket
    /// belongs to a running instance and is **not** stolen (an `AddrInUse`
    /// error is returned); if nothing answers — a crashed run's leftover, or a
    /// plain file someone dropped there — the file is removed and the path is
    /// claimed, so restarting the WM always works.
    pub fn bind(path: &Path) -> io::Result<Self> {
        if path.exists() {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another process is already listening on {}", path.display()),
                ));
            }
            // Nothing answers: stale socket or foreign file — remove it so the
            // bind below can claim the path.
            let _ = std::fs::remove_file(path);
        }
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
        // A fresh temp dir per run: the socket path is unique, so repeated
        // runs never trip over each other's leftovers, and the dir is removed
        // when the test ends.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sock");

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
    }

    #[test]
    fn bind_cleans_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale.sock");
        std::fs::write(&path, "not a socket").unwrap();
        // Must succeed despite the stale file.
        let _server = Server::bind(&path).unwrap();
    }

    #[test]
    fn bind_cleans_leftover_socket_from_a_dead_server() {
        // The rerun regression that used to break `bind_cleans_stale_socket`:
        // a server bound this path, died (or was killed) without unlinking,
        // and its socket file is still there. (UnixListener does not unlink on
        // drop.) Binding again must succeed — writing to the leftover file
        // first would fail with ENXIO, which is exactly what the old shared
        // fixed-path test hit on its second run.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leftover.sock");
        {
            let _server = Server::bind(&path).unwrap();
            // Dropped without cleanup: the socket file stays behind.
        }
        assert!(
            path.exists(),
            "a dropped server should leave its socket file behind (test premise)"
        );
        // Nothing is listening anymore, so the leftover must be cleaned up.
        let _server = Server::bind(&path).unwrap();
    }

    #[test]
    fn bind_refuses_a_live_socket() {
        // The counterpart: while a server is listening at the path, a second
        // bind must not steal the socket from it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.sock");
        let _server = Server::bind(&path).unwrap();
        let err = match Server::bind(&path) {
            Ok(_) => panic!("a second bind must fail while the first server lives"),
            Err(err) => err,
        };
        assert_eq!(
            err.kind(),
            io::ErrorKind::AddrInUse,
            "unexpected error: {err}"
        );
    }
}
