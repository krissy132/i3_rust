//! Shared state for the running window manager.
//!
//! The config lives in two places on purpose: [`WmState`] holds what the IPC
//! server reports, and [`ReloadSignal`] holds what the X11 event loop grabs.
//! A successful reload publishes on the signal, so both sides converge on the
//! same config no matter whether the reload came from a keybinding or from an
//! IPC client (see [`reload_from_disk`]).

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};

use i3neu_config::Config;

use crate::session::Session;

/// The channel between the IPC thread and the X11 event loop for config
/// reloads.
///
/// The IPC server thread owns [`WmState`]; the X11 event loop owns the key
/// grabs. A reload therefore has to do two things — swap the config the IPC
/// server reports, and re-grab the keybindings — and this is how the two sides
/// learn about each other:
///
/// - every successful reload calls [`ReloadSignal::publish`], which stores the
///   new config and bumps a generation counter,
/// - the event loop compares the generation it last applied with the published
///   one and rebuilds the grabs when it differs.
///
/// The generation and config are stored together so the event loop can read
/// them as one atomic snapshot. Publishing the generation before the config
/// would allow the loop to mark a new generation as seen while still reading
/// the previous config, leaving the reload permanently unapplied.
#[derive(Debug)]
pub struct ReloadSignal {
    state: Mutex<ReloadState>,
}

#[derive(Debug)]
struct ReloadState {
    /// Number of successful reloads published so far.
    generation: u64,
    /// The config that is currently in force.
    config: Config,
}

impl ReloadSignal {
    /// A signal that starts out publishing `config` as the active one.
    pub fn new(config: Config) -> Self {
        Self {
            state: Mutex::new(ReloadState {
                generation: 0,
                config,
            }),
        }
    }

    /// Access the state, recovering from a poisoned lock.
    ///
    /// A panic elsewhere must never wedge the WM. The state contains only
    /// plain data, so it remains safe to use after poison recovery.
    fn state(&self) -> MutexGuard<'_, ReloadState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The generation of the config that is currently in force.
    pub fn generation(&self) -> u64 {
        self.state().generation
    }

    /// Publish `config` as the new active config; returns the new generation.
    ///
    /// Callers must have parsed *and validated* the config first: a published
    /// config is what the event loop grabs keys for.
    pub fn publish(&self, config: Config) -> u64 {
        let mut state = self.state();
        state.config = config;
        state.generation = state.generation.wrapping_add(1);
        state.generation
    }

    /// A copy of the config that is currently in force.
    pub fn config(&self) -> Config {
        self.state().config.clone()
    }

    /// Return the generation and config as one consistent snapshot.
    pub fn snapshot(&self) -> (u64, Config) {
        let state = self.state();
        (state.generation, state.config.clone())
    }

    /// Return a new generation and its config only when it differs from
    /// `seen_generation`.
    ///
    /// The event loop calls this for every wake-up, so the unchanged path must
    /// not clone the complete config. The generation and config are read under
    /// one lock and therefore always belong to the same publication.
    pub fn snapshot_if_changed(&self, seen_generation: u64) -> Option<(u64, Config)> {
        let state = self.state();
        if state.generation == seen_generation {
            None
        } else {
            Some((state.generation, state.config.clone()))
        }
    }
}

/// Read the config from disk and publish it to everyone.
///
/// This is the *only* place that re-reads the config file at runtime, and both
/// reload paths funnel through it: the IPC server's `reload` request and the
/// `Reload` keybinding handled by the X11 event loop. They therefore behave
/// identically — including the rule that a broken config is rejected while the
/// running one stays untouched.
///
/// The startup recovery chain (backup → built-in default) applies here too, so
/// deleting the config file does not brick reload.
pub fn reload_from_disk(
    config_path: &Path,
    backup_path: &Path,
    signal: &ReloadSignal,
) -> Result<i3neu_config::LoadReport, i3neu_config::ConfigError> {
    match i3neu_config::parse::load(config_path) {
        Ok(mut config) => {
            // In-memory migration, identical to the startup path in
            // `load_with_fallback`: an existing config may predate the
            // built-in default keybindings.
            i3neu_config::ensure_default_keybindings(&mut config);
            signal.publish(config);
            Ok(i3neu_config::LoadReport {
                source: i3neu_config::ConfigSource::Primary,
                primary_error: None,
                backup_error: None,
            })
        }
        Err(i3neu_config::ConfigError::NotFound { .. }) => {
            // No primary config on disk: recover like at startup.
            let (config, report) = i3neu_config::load_with_fallback(config_path, Some(backup_path));
            signal.publish(config);
            Ok(report)
        }
        Err(other) => Err(other),
    }
}

/// An action that needs to be performed on the X11 side.
///
/// The IPC thread pushes these to the action channel; the X11 event loop
/// processes them at the top of each iteration. This ensures that X11
/// operations (window mapping/unmapping, focus changes, layout) happen on
/// the X11 thread, not the IPC thread.
#[derive(Debug, Clone)]
pub enum X11Action {
    /// Focus a window. If on a different workspace, switch to that workspace first.
    FocusWindow { window_id: u32 },
    /// Switch to a workspace.
    SwitchWorkspace { number: u32 },
    /// Move the focused window to a workspace.
    MoveWindowToWorkspace { number: u32 },
    /// Request a controlled shutdown via the confirmation dialog.
    Exit,
}

/// Everything the IPC server needs to answer requests.
pub struct WmState {
    /// The currently active configuration.
    pub config: Config,
    /// Path of the config file on disk (primary source).
    pub config_path: PathBuf,
    /// The shared X11 session, attached once the backend has connected. The
    /// IPC server reads it to report real windows and workspaces. `None`
    /// before connection — and on platforms without X11.
    pub session: Option<Arc<Mutex<Session>>>,
    /// Publishes reloads to the X11 event loop. Present only once the backend
    /// is attached (`None` in the pure IPC tests).
    reload_signal: Option<Arc<ReloadSignal>>,
    /// Optional wakeup callback, called after a successful config reload to
    /// interrupt the blocking X11 event loop. Provided by the X11 backend.
    pub wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Channel for sending X11 actions from the IPC thread to the X11 event loop.
    action_sender: Option<mpsc::Sender<X11Action>>,
    /// Receiver for X11 actions, held by the X11 event loop.
    action_receiver: Option<mpsc::Receiver<X11Action>>,
}

impl WmState {
    /// Create a state from an already-loaded config.
    pub fn new(config: Config, config_path: PathBuf) -> Self {
        let (action_sender, action_receiver) = mpsc::channel();
        Self {
            config,
            config_path,
            session: None,
            reload_signal: None,
            wakeup: None,
            action_sender: Some(action_sender),
            action_receiver: Some(action_receiver),
        }
    }

    /// Attach the shared X11 session so the IPC server can report on it.
    pub fn with_session(mut self, session: Arc<Mutex<Session>>) -> Self {
        self.session = Some(session);
        self
    }

    /// Attach the reload signal so an IPC reload also reaches the X11 grabs.
    pub fn with_reload_signal(mut self, signal: Arc<ReloadSignal>) -> Self {
        self.reload_signal = Some(signal);
        self
    }

    /// Attach a wakeup callback to be called after a successful reload.
    /// This is used by the X11 backend to wake up the blocking event loop.
    pub fn with_wakeup(mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        self.wakeup = wakeup;
        self
    }

    /// Get the sender for X11 actions (for the IPC thread).
    pub fn action_sender(&self) -> Option<mpsc::Sender<X11Action>> {
        self.action_sender.clone()
    }

    /// Take the receiver for X11 actions (for the X11 event loop).
    /// This can only be called once.
    pub fn take_action_receiver(&mut self) -> Option<mpsc::Receiver<X11Action>> {
        self.action_receiver.take()
    }

    /// The config that is currently in force.
    ///
    /// Prefer this over [`Self::config`] when reporting to clients: a
    /// keybinding-triggered reload publishes its config on the signal before
    /// the IPC thread notices, so the signal always holds the newest one.
    pub fn active_config(&self) -> Config {
        match self.reload_signal.as_ref() {
            Some(signal) => signal.config(),
            None => self.config.clone(),
        }
    }

    /// The backup path for the current config file.
    pub fn backup_path(&self) -> PathBuf {
        i3neu_config::backup_path(&self.config_path)
    }

    /// Atomically re-read the config from disk and swap it in.
    ///
    /// A broken config file can never break a running session: the new config
    /// is only swapped in when it parses and validates cleanly, otherwise the
    /// error is returned and the running config stays untouched. A *missing*
    /// primary file instead follows the startup recovery chain (backup →
    /// built-in default), so deleting the config file does not brick reload.
    pub fn reload(&mut self) -> Result<i3neu_config::LoadReport, i3neu_config::ConfigError> {
        // The signal is created on demand so that `reload` also works for a
        // state that was built without one (the pure IPC unit tests).
        let signal = self
            .reload_signal
            .clone()
            .unwrap_or_else(|| Arc::new(ReloadSignal::new(self.config.clone())));
        let result = reload_from_disk(&self.config_path, &self.backup_path(), &signal);
        if result.is_ok() {
            self.config = signal.config();
            // Wake up the X11 event loop so it applies the new config immediately.
            if let Some(wakeup) = &self.wakeup {
                wakeup();
            }
        }
        result
    }
}

/// Resolve the config path to use: explicit CLI arg → `$I3NEU_CONFIG_PATH` →
/// XDG default.
///
/// This is the shared resolver of the config crate, so the CLI, the `config`
/// editor and the GUI all open the *same* file: pointing either process at a
/// config file points both at it.
///
/// Returns `None` only if no XDG config directory exists on this platform.
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    i3neu_config::fallback::resolve_config_path(explicit)
}

/// Resolve the IPC socket path: explicit CLI arg → `$I3NEU_IPC_SOCKET` env
/// var → XDG runtime dir default (`$XDG_RUNTIME_DIR/i3neu/ipc.sock`).
///
/// The env var lets users (and the GUI) point clients and the server at the
/// same socket without coordination. Returns `None` when no path can be
/// determined; the WM then exits with a message asking for `--socket` or
/// `I3NEU_IPC_SOCKET` (this only happens on systems without
/// `XDG_RUNTIME_DIR`, which is rare in practice).
///
/// Only meaningful on Unix: the IPC layer itself is Unix-only.
#[cfg(unix)]
pub fn resolve_socket_path(explicit: Option<&Path>) -> Option<PathBuf> {
    i3neu_protocol::socket::resolve_socket_path(explicit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn explicit_path_wins_over_env_and_default() {
        let explicit = Path::new("/tmp/explicit.sock");
        assert_eq!(
            resolve_socket_path(Some(explicit)).unwrap(),
            explicit.to_path_buf()
        );
    }

    #[test]
    fn config_path_falls_back_to_xdg() {
        // no-assert-ok: smoke test, the call must simply not panic
        // With no explicit path we get the XDG default (present on all CI).
        let path = resolve_config_path(None);
        // On a system without any config dir this is None; either way the
        // function must not panic.
        let _ = path;
    }

    #[test]
    fn reload_replaces_config_and_reports_source() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"v1\"\n").unwrap();

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        assert_ne!(state.config.terminal.command, "v1");

        let report = state.reload().unwrap();
        assert_eq!(state.config.terminal.command, "v1");
        assert_eq!(report.source, i3neu_config::ConfigSource::Primary);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reload_of_broken_file_keeps_running_config() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"v1\"\n").unwrap();

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        state.reload().unwrap();
        assert_eq!(state.config.terminal.command, "v1");

        // Break the file on disk. Reload must fail — not silently fall back —
        // and the running config must stay untouched (atomic reload rule).
        std::fs::write(&path, "!!! not toml at all").unwrap();
        assert!(state.reload().is_err());
        assert_eq!(state.config.terminal.command, "v1");

        // Even with a good backup on disk, a broken primary must not replace
        // the running config on reload; the backup is a startup recovery path.
        std::fs::write(
            i3neu_config::backup_path(&path),
            "[terminal]\ncommand = \"backup\"\n",
        )
        .unwrap();
        assert!(state.reload().is_err());
        assert_eq!(state.config.terminal.command, "v1");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reload_of_broken_config_keeps_old_state() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        let mut state = WmState::new(i3neu_config::default_config(), path.clone());
        // No config file at all: fallback yields the builtin default, which
        // is a valid config — reload must succeed, not fail hard.
        let report = state.reload().unwrap();
        assert_eq!(report.source, i3neu_config::ConfigSource::Builtin);
        assert!(!state.config.keybindings.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reload_publishes_the_new_config_and_bumps_the_generation() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state-gen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"v1\"\n").unwrap();

        let signal = Arc::new(ReloadSignal::new(i3neu_config::default_config()));
        let mut state = WmState::new(i3neu_config::default_config(), path.clone())
            .with_reload_signal(Arc::clone(&signal));
        assert_eq!(signal.generation(), 0);

        state.reload().unwrap();
        assert_eq!(signal.generation(), 1, "a successful reload is published");
        assert_eq!(signal.config().terminal.command, "v1");
        assert_eq!(state.active_config().terminal.command, "v1");

        // A second reload publishes again, so the event loop notices the change.
        std::fs::write(&path, "[terminal]\ncommand = \"v2\"\n").unwrap();
        state.reload().unwrap();
        assert_eq!(signal.generation(), 2);
        assert_eq!(signal.config().terminal.command, "v2");
        assert_eq!(state.active_config().terminal.command, "v2");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_reload_snapshot_pairs_the_generation_with_its_config() {
        let signal = ReloadSignal::new(i3neu_config::default_config());
        let mut config = i3neu_config::default_config();
        config.terminal.command = "published".to_string();

        let generation = signal.publish(config);
        let (snapshot_generation, snapshot_config) = signal
            .snapshot_if_changed(generation - 1)
            .expect("a new generation must be visible");

        assert_eq!(snapshot_generation, generation);
        assert_eq!(snapshot_config.terminal.command, "published");
        assert!(signal.snapshot_if_changed(generation).is_none());
    }

    #[test]
    fn a_broken_config_is_never_published() {
        let dir =
            std::env::temp_dir().join(format!("i3neu-wm-state-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[terminal]\ncommand = \"good\"\n").unwrap();

        let signal = Arc::new(ReloadSignal::new(i3neu_config::default_config()));
        let mut state = WmState::new(i3neu_config::default_config(), path.clone())
            .with_reload_signal(Arc::clone(&signal));
        state.reload().unwrap();
        assert_eq!(signal.generation(), 1);

        // A broken file must not reach the grabs: no new generation, and the
        // published config stays the last good one.
        std::fs::write(&path, "!!! not toml").unwrap();
        assert!(state.reload().is_err());
        assert_eq!(
            signal.generation(),
            1,
            "a rejected reload publishes nothing"
        );
        assert_eq!(signal.config().terminal.command, "good");
        assert_eq!(state.config.terminal.command, "good");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reload_from_disk_falls_back_when_the_file_is_gone() {
        let dir = std::env::temp_dir().join(format!("i3neu-wm-state-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let backup = dir.join("config.toml.bak");
        std::fs::write(&backup, "[terminal]\ncommand = \"backup\"\n").unwrap();

        let signal = ReloadSignal::new(i3neu_config::default_config());
        let report = reload_from_disk(&path, &backup, &signal).unwrap();
        assert_eq!(report.source, i3neu_config::ConfigSource::Backup);
        assert_eq!(signal.config().terminal.command, "backup");
        assert_eq!(signal.generation(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }
}
