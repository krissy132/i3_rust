//! Watches `config.toml` and `config.gor` using inotify, keeps them in sync,
//! and triggers a config reload when either changes.
//!
//! The watcher runs in a dedicated background thread. On every completed file
//! change it:
//! 1. Parses the changed file (auto-detects TOML vs native syntax)
//! 2. Writes the sibling file in its own format
//! 3. Calls the reload callback, which re-reads `config.toml` into the WM
//!
//! The parent directory is watched instead of the files themselves, so atomic
//! saves (write temp file + rename) and editor renames do not silently remove
//! the watch. Own writes to the sibling are ignored via a last-seen content
//! cache to avoid a sync feedback loop.

use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

use i3neu_config::parse;
use i3neu_config::watch::{reconcile_existing, sync_sibling};
use tracing::{error, info, warn};

/// Debounce window after a completed write event before the files are read.
const SETTLE_DELAY: Duration = Duration::from_millis(100);

/// Start watching both config files in a background thread.
///
/// The inotify descriptor and directory watch are set up synchronously, so
/// setup failures are returned to the caller instead of disappearing in the
/// background thread.
///
/// `on_change` is called after every successful synchronization. It should
/// trigger a config reload (e.g. [`crate::state::reload_from_disk`] plus the
/// wakeup callback).
pub fn start_watching<F>(toml_path: &Path, gor_path: &Path, on_change: F) -> std::io::Result<()>
where
    F: Fn() + Send + Sync + 'static,
{
    let watch_dir = toml_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let toml_name = toml_path
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "config path has no file name",
            )
        })?
        .to_os_string();
    let gor_name = gor_path
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "config sibling path has no file name",
            )
        })?
        .to_os_string();

    // SAFETY: `inotify_init1` only takes flags and returns a new descriptor or
    // -1; no pointer arguments are involved.
    let inotify_fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if inotify_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd_guard = InotifyFd(inotify_fd);

    // `IN_CREATE` is deliberately absent: a newly created file may still be
    // empty or partially written. The completed write is reported by
    // `IN_CLOSE_WRITE` (direct write) or `IN_MOVED_TO` (atomic rename).
    let mask: u32 = libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_IGNORED;
    let wd = add_watch(inotify_fd, watch_dir, mask)?;

    info!(
        "config watcher started for {} and {}",
        toml_path.display(),
        gor_path.display()
    );

    let toml_path = toml_path.to_path_buf();
    let gor_path = gor_path.to_path_buf();
    let cb = Arc::new(on_change);

    thread::Builder::new()
        .name("i3neu-config-watcher".to_owned())
        .spawn(move || {
            if let Err(err) = run(fd_guard, wd, toml_path, gor_path, toml_name, gor_name, cb) {
                error!(%err, "config watcher stopped");
            }
        })?;

    Ok(())
}

/// Closes the inotify descriptor even when `run` returns early.
struct InotifyFd(i32);

impl Drop for InotifyFd {
    fn drop(&mut self) {
        // SAFETY: the descriptor was returned by `inotify_init1` and is owned
        // exclusively by this guard.
        unsafe {
            libc::close(self.0);
        }
    }
}

fn run(
    fd_guard: InotifyFd,
    wd: i32,
    toml_path: PathBuf,
    gor_path: PathBuf,
    toml_name: OsString,
    gor_name: OsString,
    cb: Arc<dyn Fn() + Send + Sync>,
) -> std::io::Result<()> {
    let fd = fd_guard.0;
    let mut last_contents = [read_optional(&toml_path)?, read_optional(&gor_path)?];

    // Reconcile edits made while the watcher was not running (and the small
    // race window between startup loading and watch installation).
    match reconcile_existing(&toml_path, &gor_path) {
        Ok(true) => {
            last_contents = [read_optional(&toml_path)?, read_optional(&gor_path)?];
            info!("reconciled config files on watcher start");
            cb();
        }
        Ok(false) => {}
        Err(err) => warn!(%err, "failed to reconcile config files on watcher start"),
    }

    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `buf` is valid for writes for its full length, and the
        // descriptor is an open inotify descriptor owned by `fd_guard`.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }

        let mut relevant = false;
        let mut offset = 0;
        let header_len = std::mem::size_of::<libc::inotify_event>();
        while offset < n as usize {
            if offset + header_len > n as usize {
                break;
            }
            // SAFETY: the bounds above ensure the header is fully inside the
            // buffer; `read_unaligned` permits the byte buffer's alignment.
            let event = unsafe {
                std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const libc::inotify_event)
            };
            let name_len = event.len as usize;
            let next = offset + header_len + name_len;
            if next > n as usize {
                break;
            }
            let name_bytes = &buf[offset + header_len..next];
            offset = next;

            if event.mask & libc::IN_Q_OVERFLOW != 0 {
                // Events were dropped; re-check both files against our cache.
                relevant = true;
                continue;
            }
            if event.wd != wd || event.mask & libc::IN_ISDIR != 0 {
                continue;
            }
            if event.mask & libc::IN_IGNORED != 0 {
                return Err(std::io::Error::other("inotify watch was removed"));
            }

            let name_bytes = name_bytes.split(|byte| *byte == 0).next().unwrap_or(&[]);
            let name = OsStr::from_bytes(name_bytes);
            if name == toml_name.as_os_str() || name == gor_name.as_os_str() {
                relevant = true;
            }
        }

        if !relevant {
            continue;
        }

        // Coalesce bursts of events (atomic saves, editor writes) before
        // comparing the final contents.
        thread::sleep(SETTLE_DELAY);

        let current = match (read_optional(&toml_path), read_optional(&gor_path)) {
            (Ok(toml), Ok(gor)) => [toml, gor],
            (Err(err), _) | (_, Err(err)) => {
                warn!(%err, "failed to read config files after change");
                continue;
            }
        };
        let changed = [
            current[0] != last_contents[0],
            current[1] != last_contents[1],
        ];
        if !changed[0] && !changed[1] {
            // Duplicate event or the watcher's own write to the sibling.
            continue;
        }

        if current[0].is_none() && current[1].is_none() {
            // Both files were removed; nothing can be synchronized.
            last_contents = current;
            continue;
        }

        let paths = [&toml_path, &gor_path];
        let (source, target, should_reload) = if current[0].is_some() && current[1].is_some() {
            if changed[0] && changed[1] {
                match choose_source(paths[0], paths[1]) {
                    Some(source) => (source, 1 - source, true),
                    None => {
                        warn!(
                            "both config files changed but neither is valid; leaving them untouched"
                        );
                        last_contents = current;
                        continue;
                    }
                }
            } else if changed[0] {
                (0, 1, true)
            } else {
                (1, 0, true)
            }
        } else if current[0].is_some() {
            // The sibling was deleted (or the primary was newly created).
            (0, 1, changed[0])
        } else {
            (1, 0, changed[1])
        };

        // Record the source as seen before trying to sync, so an invalid file
        // is reported once instead of being retried on every duplicate event.
        last_contents[source] = current[source].clone();

        if let Err(err) = sync_sibling(paths[source], paths[target]) {
            warn!(%err, path = ?paths[source], "failed to sync config files");
            continue;
        }
        match read_optional(paths[target]) {
            Ok(contents) => last_contents[target] = contents,
            Err(err) => {
                warn!(%err, path = ?paths[target], "failed to read synchronized config file");
            }
        }

        info!(path = ?paths[source], "config file changed, syncing");
        if should_reload {
            cb();
        }
    }

    Ok(())
}

/// Pick which of two changed files should be used as the synchronization
/// source. A valid file wins over an invalid one; if both are valid, the newer
/// one wins (with the primary as tie-breaker).
fn choose_source(primary: &Path, sibling: &Path) -> Option<usize> {
    let primary_valid = parse::load(primary).is_ok();
    let sibling_valid = parse::load(sibling).is_ok();
    match (primary_valid, sibling_valid) {
        (false, false) => None,
        (true, false) => Some(0),
        (false, true) => Some(1),
        (true, true) => {
            if modified_at(sibling) > modified_at(primary) {
                Some(1)
            } else {
                Some(0)
            }
        }
    }
}

fn modified_at(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn read_optional(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Add an inotify watch for `path`.
fn add_watch(fd: i32, path: &Path, mask: u32) -> std::io::Result<i32> {
    let cstr = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path contains a null byte",
        )
    })?;

    // SAFETY: `cstr` is a valid NUL-terminated path string and the descriptor
    // is an open inotify descriptor.
    let wd = unsafe { libc::inotify_add_watch(fd, cstr.as_ptr(), mask) };
    if wd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(wd)
}
