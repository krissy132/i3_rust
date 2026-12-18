//! Single-instance guard for the configuration editor (Unix only).
//!
//! The editor is one window over one config file. Two editors over that file
//! silently overwrite each other's edits — the window manager then reloads
//! whichever save reached disk last — so the editor refuses to start while
//! another instance is already running. Both entry points (`config` from a
//! terminal and the `Mod4+Shift+c` shortcut, which runs that same command)
//! therefore behave identically: one editor at a time, and a clear message
//! instead of a second window.
//!
//! The guard reuses the project's existing Unix-socket layer
//! ([`i3neu_protocol::socket::Server`]) instead of inventing a lock file:
//!
//! - binding a socket is an atomic "is anyone there?" question,
//! - `Server::bind` tells a *live* socket (another editor) from a *stale* one
//!   (an editor that crashed) and only removes the latter, so a crashed editor
//!   never blocks the next start,
//! - files, directories and symlinks are never removed, only sockets.
//!
//! The guard socket lives next to the WM's IPC socket, so a user who redirects
//! `I3NEU_IPC_SOCKET` gets the editor, the reload path and the guard in the
//! same directory. If no runtime directory can be determined, the guard is
//! skipped: starting an editor is more useful than refusing it.

use std::path::PathBuf;

use i3neu_protocol::socket::Server;

/// File name of the guard socket, next to the WM's IPC socket.
const LOCK_FILE_NAME: &str = "gui.sock";

/// What [`acquire`] found.
pub enum Acquired {
    /// Another editor is already running: this process must not start one.
    AlreadyRunning { path: PathBuf, reason: String },
    /// This process may run the editor; the guard lives as long as the value.
    Granted(Guard),
}

/// The held single-instance guard.
///
/// The socket file is deliberately *not* unlinked on drop: unlinking it would
/// race with a concurrently starting editor, and `Server::bind` already cleans a
/// leftover socket file safely on the next start.
pub struct Guard {
    /// The bound guard socket. Held — and only held — for this process's
    /// lifetime; dropping the guard closes the listener.
    server: Option<Server>,
}

impl Guard {
    /// A guard without a socket — used when no runtime directory exists.
    fn unguarded() -> Self {
        Self { server: None }
    }

    /// A guard holding a bound guard socket.
    fn holding(server: Server) -> Self {
        Self {
            server: Some(server),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Close the listener when the editor goes away. The socket *file* is
        // deliberately left in place: `Server::bind` tells it apart from a live
        // socket and removes only the stale one, so the next editor starts
        // without a manual cleanup step.
        self.server = None;
    }
}

/// Try to become the running editor, resolving the guard path with `resolve`.
///
/// The resolver is a parameter so the decision is testable without mutating
/// process-global environment variables while other tests run.
pub fn acquire_with(resolve: impl FnOnce() -> Option<PathBuf>) -> Acquired {
    let Some(path) = resolve() else {
        return Acquired::Granted(Guard::unguarded());
    };
    match Server::bind(&path) {
        Ok(server) => Acquired::Granted(Guard::holding(server)),
        // A bind failure with a live socket means another editor is running;
        // every other failure (permissions, a foreign file at the path) must
        // not block the user from editing their config, so the editor starts.
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => Acquired::AlreadyRunning {
            path,
            reason: err.to_string(),
        },
        Err(err) => {
            eprintln!(
                "config editor: could not claim the single-instance guard at {} \
                 ({err}); starting the editor anyway",
                path.display()
            );
            Acquired::Granted(Guard::unguarded())
        }
    }
}

/// Try to become the running editor.
pub fn acquire() -> Acquired {
    acquire_with(guard_path)
}

/// The guard socket path, next to the WM's IPC socket.
pub fn guard_path() -> Option<PathBuf> {
    guard_path_from(socket_base_path())
}

/// Derive the guard path from the WM's IPC socket path.
///
/// Kept pure so the rule ("`gui.sock` next to `ipc.sock`") is testable.
fn guard_path_from(base: Option<PathBuf>) -> Option<PathBuf> {
    let mut base = base?;
    base.set_file_name(LOCK_FILE_NAME);
    Some(base)
}

/// The WM's IPC socket path the guard is placed next to.
///
/// This is the very resolver the WM server and the GUI's reload path use
/// (`$I3NEU_IPC_SOCKET` → `$XDG_RUNTIME_DIR/i3neu/ipc.sock`), so the editor, its
/// reload target and its guard always live in one directory. It returns `None`
/// when there is no runtime directory to put a socket in — the guard is then
/// skipped rather than guessed.
fn socket_base_path() -> Option<PathBuf> {
    i3neu_protocol::socket::resolve_socket_path(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "i3neu-gui-guard-{name}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        path
    }

    #[test]
    fn the_guard_lives_next_to_the_ipc_socket() {
        let guard = guard_path_from(Some(PathBuf::from("/run/user/1000/i3neu/ipc.sock")));
        assert_eq!(
            guard,
            Some(PathBuf::from("/run/user/1000/i3neu/gui.sock")),
            "the editor, its reload path and the guard must share one directory"
        );
        assert_eq!(guard_path_from(None), None);
    }

    #[test]
    fn a_second_editor_is_refused() {
        let dir = temp_dir("second");
        let path = dir.join("ipc.sock");

        let first = acquire_with(|| Some(path.with_file_name(LOCK_FILE_NAME)));
        assert!(
            matches!(first, Acquired::Granted(_)),
            "the first editor must get the guard"
        );

        let second = acquire_with(|| Some(path.with_file_name(LOCK_FILE_NAME)));
        match second {
            Acquired::AlreadyRunning { path: held, .. } => {
                assert_eq!(held, path.with_file_name(LOCK_FILE_NAME));
            }
            Acquired::Granted(_) => panic!("a second editor must not be started"),
        }
        // The first guard is still held here; dropping it at the end of the
        // test leaves a socket file the next bind cleans up.
    }

    #[test]
    fn a_crashed_editor_does_not_block_the_next_start() {
        let dir = temp_dir("crashed");
        let path = dir.join("ipc.sock");

        let first = acquire_with(|| Some(path.with_file_name(LOCK_FILE_NAME)));
        assert!(matches!(first, Acquired::Granted(_)));
        drop(first);
        let leftover = path.with_file_name(LOCK_FILE_NAME);
        assert!(
            leftover.exists(),
            "the socket file survives the editor's exit; the next start must \
             still clean it up safely"
        );

        let second = acquire_with(|| Some(path.with_file_name(LOCK_FILE_NAME)));
        assert!(
            matches!(second, Acquired::Granted(_)),
            "a stale socket from a crashed editor must not block the editor"
        );
    }

    #[test]
    fn the_editor_starts_when_there_is_nowhere_to_guard() {
        let acquired = acquire_with(|| None);
        assert!(
            matches!(acquired, Acquired::Granted(_)),
            "without a runtime directory the editor must still start"
        );
    }

    #[test]
    fn a_regular_file_at_the_guard_path_does_not_block_the_editor() {
        // Someone else owns that name (or a failed install left a file): the
        // editor must not become un-startable over it.
        let dir = temp_dir("foreign-file");
        let path = dir.join(LOCK_FILE_NAME);
        std::fs::write(&path, b"not a socket").expect("write a foreign file");

        let acquired = acquire_with(|| Some(path.clone()));
        assert!(
            matches!(acquired, Acquired::Granted(_)),
            "a foreign file at the guard path must not block the editor"
        );
        assert!(
            std::fs::read_to_string(&path).is_ok(),
            "a regular file must never be removed by the guard"
        );
    }
}
