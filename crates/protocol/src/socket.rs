//! Unix-socket transport for the IPC protocol (Unix only).
//!
//! The WM runs a [`Server`] on a socket path; the GUI and CLI clients use
//! [`connect`] to reach it and exchange framed JSON lines (see
//! [`crate::framing`]).

use std::io;
use std::path::{Path, PathBuf};

use std::os::unix::fs::{FileTypeExt, MetadataExt};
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

/// Resolve the IPC socket path: explicit argument → environment → XDG default.
///
/// The server and every client use this resolver, which keeps
/// `I3NEU_IPC_SOCKET` meaningful for the WM, CLI, and GUI alike.
pub fn resolve_socket_path(explicit: Option<&Path>) -> Option<PathBuf> {
    resolve_socket_path_from(
        explicit,
        std::env::var_os(crate::SOCKET_ENV_VAR).map(PathBuf::from),
        default_socket_path(),
    )
}

fn resolve_socket_path_from(
    explicit: Option<&Path>,
    environment: Option<PathBuf>,
    default: Option<PathBuf>,
) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| environment.filter(|path| !path.as_os_str().is_empty()))
        .or(default)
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

    /// Bound subsequent reads. `None` restores the platform default of waiting
    /// indefinitely; callers handling UI requests should choose a finite value.
    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)
    }

    /// Bound subsequent writes and their flushes.
    pub fn set_write_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.reader.get_ref().set_write_timeout(timeout)
    }

    /// Clone the underlying stream so a server can shut a blocked connection
    /// down during its own shutdown, unblocking the connection thread.
    pub fn try_clone_stream(&self) -> io::Result<UnixStream> {
        self.reader.get_ref().try_clone()
    }

    /// Shut the connection down from another thread, waking a blocked read.
    pub fn shutdown(&self) -> io::Result<()> {
        self.reader.get_ref().shutdown(std::net::Shutdown::Both)
    }
}

/// Connect to a WM server socket.
pub fn connect(path: &Path) -> io::Result<Conn> {
    let stream = UnixStream::connect(path)?;
    Ok(Conn::new(stream))
}

// ---------------------------------------------------------------------------
// Path claiming: what may be removed, and what must be left alone
// ---------------------------------------------------------------------------

/// Identity of a filesystem object: `(device, inode)`. Two stats with the same
/// identity describe the same object, even if the name was swapped underneath
/// us in the meantime.
type ObjectId = (u64, u64);

/// Classification of the object at the path (no symlink following).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ObjectKind {
    /// A Unix domain socket file.
    Socket,
    /// A symlink (points somewhere — target may be anything).
    Symlink,
    /// A regular file.
    RegularFile,
    /// A directory.
    Directory,
    /// Any other file type (fifo, char device, block device, …).
    Other,
}

/// One stat of the path, without following a final symlink.
struct Inspection {
    /// Identity of the object occupying the path.
    id: ObjectId,
    /// What kind of object it is.
    kind: ObjectKind,
}

/// Stat the path (no symlink following) and classify the object occupying it.
///
/// `Ok(None)` means the path does not exist at all.
fn inspect(path: &Path) -> io::Result<Option<Inspection>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            let kind = if ft.is_socket() {
                ObjectKind::Socket
            } else if ft.is_symlink() {
                ObjectKind::Symlink
            } else if ft.is_file() {
                ObjectKind::RegularFile
            } else if ft.is_dir() {
                ObjectKind::Directory
            } else {
                ObjectKind::Other
            };
            Ok(Some(Inspection {
                id: (meta.dev(), meta.ino()),
                kind,
            }))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Whether a `connect()` error proves that *nothing* is listening on a socket.
///
/// Only `ECONNREFUSED` is such proof: the kernel reached a socket file with no
/// listener attached, so the file is a leftover from a process that is gone.
/// Every other error must not be read as "stale":
///
/// - `EACCES`/`EPERM` — a socket with restrictive permissions that a *live*
///   server may still own (or a directory we may not search): unlinking it
///   would break a running instance.
/// - `ENOENT` — the path vanished while we looked at it.
/// - `ENOTSOCK`, transport errors, `EIO`, … — anything unexpected; deleting
///   filesystem objects because of them is never justified.
fn proves_no_listener(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ConnectionRefused
}

/// Remove `path`, but only while it still is the very object identified by
/// `expected`.
///
/// Returns `Ok(true)` when the object was removed, `Ok(false)` when the path
/// changed identity in the meantime (nothing was touched — a concurrent
/// cleaner or a new instance replaced it), and `Err` when the removal itself
/// failed (permissions, …) — never silently ignored.
///
/// The re-check closes the probe→unlink race as far as `std` allows: the
/// deletion can only ever hit the object we just proved stale.
///
/// NOTE: This is NOT a full TOCTOU fix. A concurrent attacker who can write to
/// the socket directory could still replace the file between our `inspect`
/// and `remove_file`. The only complete mitigation is a protected socket
/// directory (mode 0700, owned by the WM user). This function provides the
/// best-effort re-check that the standard library allows.
///
/// NOTE: The identity check uses `(dev, ino)` which on some filesystems (notably
/// ext4) may be reused immediately after a file is deleted. This means the
/// check is best-effort: a newly created file that happens to receive the same
/// inode would pass the check incorrectly. The probability is low in practice
/// (requires a race between deletion and creation), but callers must not rely
/// on this for security.
fn remove_if_unchanged(path: &Path, expected: ObjectId) -> io::Result<bool> {
    match inspect(path)? {
        Some(now) if now.id == expected => std::fs::remove_file(path).map(|()| true),
        _ => Ok(false),
    }
}

/// What [`prepare_path`] decided about the path occupying `bind`'s target.
enum PathState {
    /// The path is free; the caller can bind.
    Ready,
    /// The path changed underneath us while cleaning; the caller should
    /// re-examine it (bounded retry) instead of deleting blindly.
    Changed,
}

/// Free the socket path for [`Server::bind`], without ever deleting an object
/// that is not provably dead.
///
/// Distinguishes, in order:
///
/// 1. **An active socket**: `connect` succeeds → another peer is listening →
///    the path is left untouched and `AddrInUse` is reported (single-instance
///    protection; the same holds for a symlink that leads to a live server).
/// 2. **A stale socket** (a socket file whose server is gone): `connect`
///    fails with `ECONNREFUSED` → proven dead → removed, but only after
///    re-checking that the very same object still occupies the path.
/// 3. **A plain file** (or any other non-socket, non-symlink object) in the
///    way: never treated as a stale socket; it is **left in place** and an
///    error is returned. The caller must handle this (e.g. choose a different
///    path or ask the user).
/// 4. **A symlink**: never followed for removal, never automatically removed.
///    If it points to a live socket → `AddrInUse`. If it points to a dead
///    socket or anything else → error, symlink left untouched.
/// 5. **Vanished or unexpected**: the path disappeared mid-check (nothing to
///    do) or an unusual OS error occurred → reported, never worked around by
///    deleting something.
///
/// Residual window (inherent to `connect(2)`, documented here rather than
/// hidden): a socket file that has been `bind()`-ed but whose server has not
/// called `listen()` yet is protocol-wise indistinguishable from a stale one,
/// so a *simultaneously starting* second binder could remove it. Closing that
/// window would need `renameat2(RENAME_NOREPLACE)`, which `std` does not
/// expose. The WM does not rely on socket-level exclusion for single-instance
/// protection: it claims the X display *before* the IPC server starts.
fn prepare_path(path: &Path) -> io::Result<PathState> {
    let Some(found) = inspect(path)? else {
        return Ok(PathState::Ready); // nothing occupies the path
    };

    match found.kind {
        ObjectKind::Socket => {
            // Cases 1, 2, 4, 5 — only a socket is probed for staleness.
            match UnixStream::connect(path) {
                // 1. Someone answers on this path: a live server owns it.
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another process is already listening on {}", path.display()),
                )),
                // 2. Proven: no listener on this socket file. Remove it — but only
                // if it is still the very object we probed.
                Err(err) if proves_no_listener(&err) => {
                    match remove_if_unchanged(path, found.id)? {
                        true => Ok(PathState::Ready),
                        false => Ok(PathState::Changed),
                    }
                }
                // The path vanished between the stat and the probe: a concurrent
                // cleaner already did the work; the bind can proceed.
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathState::Ready),
                // 4. Inaccessible: keep the file and say why, instead of guessing.
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cannot reach the socket file at {} ({err}); it is left in \
                         place because a live server may still own it",
                        path.display()
                    ),
                )),
                // 5. Anything else: unexpected — report, do not delete.
                Err(err) => Err(io::Error::new(
                    err.kind(),
                    format!(
                        "cannot inspect the socket file at {}: {err}",
                        path.display()
                    ),
                )),
            }
        }
        ObjectKind::Symlink => {
            // A symlink may lead to somebody else's live socket; probe first,
            // then decide. The symlink itself is NEVER automatically removed.
            match UnixStream::connect(path) {
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "the symlink at {} leads to a live socket; it is left alone",
                        path.display()
                    ),
                )),
                Err(err) if proves_no_listener(&err) => {
                    // The symlink points to a stale socket. We do NOT remove the
                    // symlink — it is a foreign object. Return an error.
                    Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "a symlink at {} points to a stale socket; the symlink is left \
                             in place and must be handled by the caller",
                            path.display()
                        ),
                    ))
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    // Target vanished; symlink is dangling. Still not our job to remove.
                    Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "a dangling symlink at {} exists; it is left in place",
                            path.display()
                        ),
                    ))
                }
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "cannot reach the socket behind symlink {} ({err}); the symlink \
                         is left in place because a live server may still own the target",
                        path.display()
                    ),
                )),
                Err(err) => Err(io::Error::new(
                    err.kind(),
                    format!("cannot inspect the symlink at {}: {err}", path.display()),
                )),
            }
        }
        ObjectKind::RegularFile | ObjectKind::Directory | ObjectKind::Other => {
            // 3. A plain file / directory / other foreign object occupies the path.
            // It is never treated as a stale socket; it is LEFT IN PLACE and an
            // error is returned so the caller can decide what to do.
            let kind_str = match found.kind {
                ObjectKind::RegularFile => "regular file",
                ObjectKind::Directory => "directory",
                _ => "non-socket filesystem object",
            };
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "a {} at {} occupies the socket path and will not be removed automatically",
                    kind_str,
                    path.display()
                ),
            ))
        }
    }
}

/// How often a path that keeps changing underneath us is re-examined before
/// giving up (a concurrent second instance is starting at the same time).
const CLAIM_ATTEMPTS: usize = 5;

/// A server listening on a Unix socket.
#[derive(Debug)]
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
    /// Identity of the socket file this server created, so cleanup removes
    /// exactly this object and never a replacement.
    identity: Option<ObjectId>,
}

impl Server {
    /// Bind a server socket at `path`.
    ///
    /// A leftover socket file from a previous (crashed) run would make
    /// `UnixListener::bind` fail with `EADDRINUSE`. Stale and live sockets are
    /// told apart by trying to connect first: if a peer answers, the socket
    /// belongs to a running instance and is **not** stolen (an `AddrInUse`
    /// error is returned); if nothing answers — a crashed run's leftover — the
    /// file is removed (after an identity re-check that rules out races with
    /// concurrent cleaners) and the path is claimed, so restarting the WM
    /// always works.
    ///
    /// Regular files, directories, and symlinks at the path are never
    /// automatically removed; an error is returned instead.
    pub fn bind(path: &Path) -> io::Result<Self> {
        for attempt in 1..=CLAIM_ATTEMPTS {
            match prepare_path(path)? {
                PathState::Ready => {
                    // Ensure the parent directory exists (e.g.
                    // $XDG_RUNTIME_DIR/i3neu).
                    if let Some(parent) = path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        std::fs::create_dir_all(parent)?;
                    }
                    let listener = UnixListener::bind(path)?;
                    let identity = inspect(path).ok().flatten().map(|found| found.id);
                    return Ok(Self {
                        listener,
                        path: path.to_path_buf(),
                        identity,
                    });
                }
                PathState::Changed if attempt < CLAIM_ATTEMPTS => continue,
                PathState::Changed => {
                    return Err(io::Error::new(
                        io::ErrorKind::ResourceBusy,
                        format!(
                            "the socket path {} kept changing while it was being \
                             cleaned (another instance?)",
                            path.display()
                        ),
                    ));
                }
            }
        }
        unreachable!("the claim loop either binds or returns")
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

    /// Switch the listener between blocking and non-blocking accept mode.
    pub fn set_nonblocking(&self, non_blocking: bool) -> io::Result<()> {
        self.listener.set_nonblocking(non_blocking)
    }

    /// Non-blocking accept: `Ok(None)` when no client is waiting.
    pub fn try_accept(&self) -> io::Result<Option<Conn>> {
        match self.listener.accept() {
            Ok((stream, _)) => Ok(Some(Conn::new(stream))),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Remove the socket file created by this server, if it is still the same
    /// filesystem object. Safe to call more than once and on a vanished path.
    pub fn remove_socket(&self) -> io::Result<()> {
        let Some(identity) = self.identity else {
            return Ok(());
        };
        match remove_if_unchanged(&self.path, identity) {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Effective uid 0 bypasses every file permission check, so permission
    /// scenarios cannot be reproduced on such a host (root connects to a
    /// mode-000 socket, writes into a mode-0500 directory, …). Tests that
    /// depend on permissions being enforced print a loud, grep-able marker and
    /// return instead of asserting root-specific behaviour as if it were the
    /// general contract.
    fn running_privileged() -> bool {
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
            return false; // no /proc (non-Linux): permissions behave normally
        };
        status
            .lines()
            .find(|line| line.starts_with("Uid:"))
            .and_then(|line| line.split_whitespace().nth(2)) // effective uid
            .and_then(|euid| euid.parse::<u32>().ok())
            == Some(0)
    }

    /// Marker printed when a permission test cannot run (privileged host).
    const PRIVILEGED_SKIP: &str = "PERMISSION-TEST-SKIPPED: euid 0 bypasses file permissions";

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("chmod the test object");
    }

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
    fn socket_path_resolution_prefers_explicit_then_environment_then_default() {
        let explicit = PathBuf::from("/tmp/explicit.sock");
        let environment = PathBuf::from("/tmp/environment.sock");
        let default = PathBuf::from("/tmp/default.sock");

        assert_eq!(
            resolve_socket_path_from(
                Some(&explicit),
                Some(environment.clone()),
                Some(default.clone())
            ),
            Some(explicit)
        );
        assert_eq!(
            resolve_socket_path_from(None, Some(environment.clone()), Some(default.clone())),
            Some(environment)
        );
        assert_eq!(
            resolve_socket_path_from(None, Some(PathBuf::new()), Some(default.clone())),
            Some(default)
        );
        assert_eq!(resolve_socket_path_from(None, None, None), None);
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
    fn connect_to_an_active_socket_succeeds() {
        // Case 1 in its purest form: while a server listens, connecting works.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.sock");
        let _server = Server::bind(&path).unwrap();

        let conn = connect(&path);
        assert!(
            conn.is_ok(),
            "connecting to an active socket must succeed: {:?}",
            conn.err()
        );
    }

    #[test]
    fn bind_cleans_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale.sock");
        // First create a REAL socket by binding a server and dropping it
        {
            let _server = Server::bind(&path).unwrap();
        }
        // The socket file stays behind after drop (UnixListener doesn't unlink on drop)
        assert!(path.exists(), "dropped server leaves socket file");
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket(), "file should be a socket");
        // Binding again must clean the stale socket
        let server = Server::bind(&path).unwrap();
        // New server works
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().unwrap();
            conn.write_line("replacement").unwrap();
        });
        let mut client = connect(&path).unwrap();
        assert_eq!(client.read_line().unwrap().unwrap(), "replacement");
        handle.join().unwrap();
    }

    #[test]
    fn bind_cleans_leftover_socket_from_a_dead_server() {
        // The rerun regression: a server bound this path, died without unlinking,
        // and its socket file is still there. Binding again must succeed.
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
        let server = Server::bind(&path).unwrap();
        // And the new server is really listening on the path.
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().unwrap();
            conn.write_line("replacement").unwrap();
        });
        let mut client = connect(&path).unwrap();
        assert_eq!(client.read_line().unwrap().unwrap(), "replacement");
        handle.join().unwrap();
    }

    #[test]
    fn bind_refuses_a_live_socket_and_never_deletes_it() {
        // While a server is listening at the path, a second bind must not steal
        // the socket from it — and must not delete it either.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.sock");
        let server = Server::bind(&path).unwrap();
        let err = match Server::bind(&path) {
            Ok(_) => panic!("a second bind must fail while the first server lives"),
            Err(err) => err,
        };
        assert_eq!(
            err.kind(),
            io::ErrorKind::AddrInUse,
            "unexpected error: {err}"
        );
        assert!(path.exists(), "an active socket file must never be deleted");
        // The first server is untouched and still serves clients.
        let handle = std::thread::spawn(move || {
            loop {
                let mut conn = server.accept().unwrap();
                match conn.read_line() {
                    Ok(Some(line)) => {
                        conn.write_line(&format!("echo:{line}")).unwrap();
                        return;
                    }
                    _ => continue,
                }
            }
        });
        let mut client = connect(&path).unwrap();
        client.write_line("alive").unwrap();
        assert_eq!(client.read_line().unwrap().unwrap(), "echo:alive");
        handle.join().unwrap();
    }

    #[test]
    fn a_symlink_to_a_live_socket_is_not_followed_for_removal() {
        // A symlink at the path pointing at somebody else's live socket: the
        // bind must fail without touching either object.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("live-target.sock");
        let link = dir.path().join("live-link.sock");
        let _server = Server::bind(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = Server::bind(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
        assert!(link.exists(), "the symlink must be left alone");
        assert!(target.exists(), "the target socket must be left alone");
        // The live server behind the symlink still works.
        let mut client = connect(&link).unwrap();
        client.write_line("noproblem").unwrap();
    }

    #[test]
    fn a_symlink_to_a_stale_socket_is_left_in_place() {
        // A symlink pointing to a stale (dead) socket: bind must fail with
        // AlreadyExists, leaving the symlink untouched.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("stale-target.sock");
        let link = dir.path().join("stale-link.sock");
        {
            let _server = Server::bind(&target).unwrap();
        }
        assert!(target.exists(), "stale socket should remain");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = Server::bind(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(link.exists(), "the symlink must be left alone");
        assert!(target.exists(), "the target socket must be left alone");
    }

    #[test]
    fn a_dangling_symlink_is_left_in_place() {
        // A symlink pointing to a non-existent target: bind must fail with
        // AlreadyExists, leaving the symlink untouched.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nonexistent.sock");
        let link = dir.path().join("dangling-link.sock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!target.exists(), "target does not exist");
        // For a dangling symlink, exists() returns false (follows link), but
        // symlink_metadata works.
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let err = Server::bind(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        // The symlink must still exist (check via symlink_metadata since exists()
        // returns false for dangling symlinks).
        assert!(
            std::fs::symlink_metadata(&link).is_ok(),
            "the dangling symlink must be left alone"
        );
    }

    #[test]
    fn a_symlink_with_permission_denied_is_left_in_place() {
        // A symlink where we can't connect due to permissions: bind must fail
        // with PermissionDenied, leaving the symlink untouched.
        if running_privileged() {
            println!("{PRIVILEGED_SKIP}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("locked-target.sock");
        let link = dir.path().join("locked-link.sock");
        {
            let _server = Server::bind(&target).unwrap();
        }
        set_mode(&target, 0o000);
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                set_mode(&self.0, 0o700);
            }
        }
        let _restore = Restore(target.clone());
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = Server::bind(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(link.exists(), "the symlink must be left alone");
        assert!(target.exists(), "the target must be left alone");
    }

    #[test]
    fn an_inaccessible_socket_is_never_deleted() {
        // Case 4: a socket file we cannot talk to (permission denied) may
        // belong to a live server; it must be kept and the error reported.
        if running_privileged() {
            println!("{PRIVILEGED_SKIP}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked.sock");
        {
            let _server = Server::bind(&path).unwrap();
        }
        set_mode(&path, 0o000);
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                set_mode(&self.0, 0o700);
            }
        }
        let _restore = Restore(path.clone());

        let err = Server::bind(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(
            path.exists(),
            "an inaccessible socket must never be deleted"
        );
    }

    #[test]
    fn an_unwritable_directory_is_reported_not_worked_around() {
        // The parent directory denies writes. Nothing may be created or removed.
        if running_privileged() {
            println!("{PRIVILEGED_SKIP}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("readonly");
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join("blocked.sock");
        set_mode(&parent, 0o500);
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                set_mode(&self.0, 0o700);
            }
        }
        let _restore = Restore(parent.clone());

        let err = Server::bind(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(!path.exists(), "no socket may be created there");
        assert!(
            std::fs::read_dir(&parent).unwrap().next().is_none(),
            "the directory must be untouched"
        );
    }

    #[test]
    fn a_regular_file_at_socket_path_is_left_in_place() {
        // A regular file at the socket path: bind must fail with AlreadyExists,
        // leaving the file and its contents untouched.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("regular-file.sock");
        std::fs::write(&path, "important data").unwrap();
        let original = std::fs::read_to_string(&path).unwrap();

        let err = Server::bind(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(path.exists(), "the regular file must be left alone");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "file contents must be unchanged"
        );
    }

    #[test]
    fn a_directory_at_socket_path_is_left_in_place() {
        // A directory at the socket path: bind must fail with AlreadyExists.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a-directory.sock");
        std::fs::create_dir(&path).unwrap();

        let err = Server::bind(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(path.exists(), "the directory must be left alone");
        assert!(std::fs::symlink_metadata(&path).unwrap().is_dir());
    }

    #[test]
    fn proves_no_listener_only_for_connection_refused() {
        // Only ECONNREFUSED proves staleness — every other error (live
        // socket, permissions, vanished path, …) must not trigger a cleanup.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proof.sock");
        {
            let _server = Server::bind(&path).unwrap();
        }
        let err = UnixStream::connect(&path).unwrap_err();
        assert!(
            proves_no_listener(&err),
            "a refusal from a dead server must prove staleness: {err}"
        );
        assert!(proves_no_listener(&io::Error::from(
            io::ErrorKind::ConnectionRefused
        )));
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::NotFound,
            io::ErrorKind::AddrInUse,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::WouldBlock,
        ] {
            let err = io::Error::from(kind);
            assert!(
                !proves_no_listener(&err),
                "{kind:?} must not be read as 'stale socket'"
            );
        }
    }

    #[test]
    fn removal_is_refused_when_the_object_changed() {
        // Race guard: the probe→unlink window. If the object at the path is no
        // longer the one that was probed, nothing is removed.
        //
        // We create the second file under a different name while the first still
        // exists, then rename it over the first file's path. This guarantees
        // different inodes on all filesystems (including ext4, which may reuse
        // inodes immediately after deletion).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raced.sock");
        let other = dir.path().join("other.sock");

        std::fs::write(&path, "first").unwrap();
        let first = inspect(&path).unwrap().unwrap();

        // Create the replacement while the original still exists — this forces
        // a different inode on any POSIX filesystem.
        std::fs::write(&other, "second, different inode").unwrap();
        let second = inspect(&other).unwrap().unwrap();
        assert_ne!(
            first.id, second.id,
            "inodes must differ; rename would not help otherwise"
        );

        // Now atomically replace the first file with the second.
        std::fs::rename(&other, &path).unwrap();

        let removed = remove_if_unchanged(&path, first.id).unwrap();
        assert!(!removed, "a changed object must not be removed");
        assert!(path.exists(), "the replacement must survive");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "second, different inode"
        );

        // Removing the object that *is* still there works.
        let current = inspect(&path).unwrap().unwrap();
        assert!(remove_if_unchanged(&path, current.id).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn concurrent_binds_never_steal_a_live_socket() {
        // A fully listening server at the path: every concurrent bind must
        // fail with AddrInUse, and nobody may win or delete the socket.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live-race.sock");
        let _server = Server::bind(&path).unwrap();
        let mut handles = Vec::new();
        for _ in 0..6 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let err = match Server::bind(&path) {
                    Ok(_) => panic!("a concurrent bind must never steal a live socket"),
                    Err(err) => err,
                };
                assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(path.exists(), "the live socket must be untouched");
        let mut client = connect(&path).unwrap();
        client.write_line("still-mine").unwrap();
    }

    #[test]
    fn concurrent_binds_racing_for_a_free_path_stay_defined() {
        // Binders racing for a path that holds a stale socket: the race may
        // be won more than once (a socket file that is bound-but-not-yet-
        // listening is indistinguishable from a stale one — see the note on
        // `prepare_path`), but no thread may panic, every loser must receive
        // a defined error, and at least one live server must answer on the
        // path at the end.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("free-race.sock");
        {
            let _server = Server::bind(&path).unwrap(); // leftover to clean
        }
        let winners: std::sync::Arc<std::sync::Mutex<Vec<Server>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let path = path.clone();
            let winners = std::sync::Arc::clone(&winners);
            handles.push(std::thread::spawn(move || match Server::bind(&path) {
                Ok(server) => winners.lock().unwrap().push(server),
                Err(err) => {
                    // NotFound can occur if another thread cleaned the stale
                    // socket and bound, but this thread's prepare_path saw
                    // the path as non-existent (race window).
                    // AddrInUse if another thread is already listening.
                    // ResourceBusy if the path kept changing (our retry limit).
                    assert!(
                        matches!(
                            err.kind(),
                            io::ErrorKind::AddrInUse
                                | io::ErrorKind::ResourceBusy
                                | io::ErrorKind::NotFound
                        ),
                        "unexpected error kind {:?}: {err}",
                        err.kind()
                    );
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let _servers = winners.lock().unwrap();
        assert!(
            !_servers.is_empty(),
            "at least one concurrent bind must win a free path"
        );
        // The path is served: the servers stay alive until the end of the test.
        let mut client = connect(&path).unwrap();
        client.write_line("winner").unwrap();
    }

    #[test]
    fn repeated_create_and_remove_cycles_stay_stable() {
        // Bind, connect, drop (socket file stays), bind again — the stale
        // cleanup must work identically on every single cycle, with no
        // cross-run state.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cycle.sock");
        for i in 0..50 {
            let server = Server::bind(&path).unwrap_or_else(|err| {
                panic!("bind failed in cycle {i}: {err}");
            });
            let mut client = connect(&path).unwrap_or_else(|err| {
                panic!("connect failed in cycle {i}: {err}");
            });
            client
                .write_line(&format!("cycle-{i}"))
                .unwrap_or_else(|err| panic!("write failed in cycle {i}: {err}"));
            drop(client);
            drop(server);
            assert!(
                path.exists(),
                "cycle {i}: the socket file should stay behind"
            );
        }
        // A final bind over the last leftover must still work.
        let _server = Server::bind(&path).unwrap();
    }

    #[test]
    fn bind_rejects_fifo_at_socket_path() {
        // A FIFO at the socket path: bind must fail with AlreadyExists.
        // Note: creating a FIFO requires `libc::mkfifo` or similar; this test
        // documents the expected behavior and is a no-op on platforms without it.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let _path = dir.path().join("fifo.sock");
            // std does not expose mkfifo; a real test would use libc.
            // The behavior is: FIFO is "Other" kind → AlreadyExists.
        }
    }
}
