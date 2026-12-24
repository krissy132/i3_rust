//! `i3neu` — the window manager binary.
//!
//! Default (no subcommand): run the WM. Subcommands act as client tools
//! against a running WM: `status`, `reload`, `config check`.

mod cli;

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use clap::Parser;

use cli::{Cli, Command, ConfigCommand};
use i3neu_protocol::{Reply, Request};
use i3neu_wm::client;
use i3neu_wm::state::resolve_config_path;

#[cfg(unix)]
use i3neu_bar::{Bar, BarConfig};
#[cfg(unix)]
use i3neu_wm::persist::resolve_state_path;
#[cfg(unix)]
use i3neu_wm::state::{ReloadSignal, WmState, resolve_socket_path};
#[cfg(unix)]
use i3neu_wm::x11::ConfigPaths;
use x11rb::rust_connection::RustConnection;

/// Convert the main config's BarConfig to the bar crate's BarConfig.
#[cfg(unix)]
fn convert_bar_config(main_config: &i3neu_config::model::BarConfig) -> BarConfig {
    // Use serde_json as intermediate to convert between similar structs
    let json = serde_json::to_value(main_config).unwrap_or_default();
    serde_json::from_value(json).unwrap_or_default()
}

/// Running bar thread plus the write side used to interrupt its blocking wait.
struct BarHandle {
    thread: thread::JoinHandle<()>,
    #[cfg(unix)]
    wakeup: Option<UnixStream>,
}

/// Run the status bar in a separate thread.
#[cfg(unix)]
fn run_bar(
    display: Option<&str>,
    bar_config: BarConfig,
    shutdown: Arc<AtomicBool>,
) -> Result<BarHandle, String> {
    if !bar_config.enabled {
        tracing::info!("status bar disabled in config");
        return Ok(BarHandle {
            thread: thread::spawn(|| {}),
            wakeup: None,
        });
    }

    let display_str = display.map(|s| s.to_string());
    let (wakeup_reader, wakeup_writer) =
        UnixStream::pair().map_err(|err| format!("failed to create bar shutdown wakeup: {err}"))?;
    let handle = thread::Builder::new()
        .name("i3neu-bar".to_owned())
        .spawn(move || {
            // Connect to X server for the bar
            let conn = match RustConnection::connect(display_str.as_deref()) {
                Ok((conn, _screen)) => conn,
                Err(err) => {
                    tracing::error!(%err, "failed to connect to X server for bar");
                    return;
                }
            };

            tracing::info!("starting status bar");
            match Bar::new(conn, 0, bar_config, Some(shutdown.clone())) {
                Ok(mut bar) => {
                    bar.set_shutdown_wakeup(wakeup_reader);
                    if let Err(err) = bar.run() {
                        tracing::error!(%err, "bar event loop error");
                    }
                }
                Err(err) => {
                    tracing::error!(%err, "failed to create bar");
                }
            }
            // Signal shutdown complete
            shutdown.store(true, Ordering::Relaxed);
        })
        .map_err(|err| format!("failed to spawn bar thread: {err}"))?;

    Ok(BarHandle {
        thread: handle,
        wakeup: Some(wakeup_writer),
    })
}

#[cfg(not(unix))]
fn run_bar(
    _display: Option<&str>,
    _bar_config: BarConfig,
    _shutdown: Arc<AtomicBool>,
) -> Result<BarHandle, String> {
    Ok(BarHandle {
        thread: thread::spawn(|| {}),
    })
}

/// Send a request to the running WM, mapping client errors to plain strings.
fn send(request: Request) -> Result<Reply, String> {
    client::send_request(&request).map_err(|err| err.to_string())
}

fn main() -> ExitCode {
    // Log into stderr by default; RUST_LOG overrides.
    init_logging();

    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging() {
    use tracing_subscriber::{EnvFilter, fmt};
    fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("i3neu_wm=info,i3neu=info")),
        )
        .init();
}

fn run(command: Option<Command>) -> Result<(), String> {
    match command {
        None => run_wm(cli::RunArgs::default()),
        Some(Command::Run(args)) => run_wm(args),
        Some(Command::Status) => status(),
        Some(Command::Reload) => reload(),
        Some(Command::Config(args)) => match args.command {
            ConfigCommand::Check(check_args) => config_check(check_args.config.as_deref()),
        },
    }
}

// ---------------------------------------------------------------------------
// run: the window manager itself
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn run_wm(args: cli::RunArgs) -> Result<(), String> {
    let config_path = resolve_config_path(args.config.as_deref())
        .ok_or("no config path could be determined (pass --config)")?;
    let socket_path = resolve_socket_path(args.socket.as_deref())
        .ok_or("no IPC socket path could be determined: set I3NEU_IPC_SOCKET or pass --socket")?;
    let state_path = resolve_state_path(args.state.as_deref());

    // The native-syntax sibling of the config file, always kept in sync.
    let gor_path = i3neu_config::watch::gor_sibling_path(&config_path);

    // Ensure both config files exist, creating the missing one from the other.
    // Synchronization failures are logged but never abort startup: the WM
    // must always start with the fallback chain even if a config file is
    // broken or the directory is not writable.
    let is_first_run = !config_path.exists() && !gor_path.exists();
    match (config_path.exists(), gor_path.exists()) {
        (false, true) => {
            // Only config.gor exists: create config.toml from it.
            if let Err(err) = i3neu_config::watch::sync_sibling(&gor_path, &config_path) {
                tracing::warn!(
                    %err,
                    "failed to create config.toml from config.gor; continuing with fallback"
                );
            }
        }
        (true, false) => {
            // Only config.toml exists: create config.gor from it.
            if let Err(err) = i3neu_config::watch::sync_sibling(&config_path, &gor_path) {
                tracing::warn!(
                    %err,
                    "failed to create config.gor from config.toml; continuing"
                );
            }
        }
        (false, false) => {
            // Neither exists: create config.toml with defaults (first run).
            tracing::info!(path = %config_path.display(), "first run detected — creating initial config");
            match i3neu_config::create_first_run_config(&config_path) {
                Ok(()) => {
                    if let Err(err) = i3neu_config::watch::sync_sibling(&config_path, &gor_path) {
                        tracing::warn!(
                            %err,
                            "failed to create config.gor from config.toml; continuing"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "failed to create first-run config; continuing with built-in defaults"
                    );
                }
            }
        }
        (true, true) => {
            // Both files exist: reconcile edits made while the WM was not
            // running (a valid/newer file wins over a stale or broken sibling).
            match i3neu_config::watch::reconcile_existing(&config_path, &gor_path) {
                Ok(true) => {
                    tracing::info!(
                        "reconciled diverging config files {} and {}",
                        config_path.display(),
                        gor_path.display()
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "failed to reconcile config files; continuing with the primary config"
                    );
                }
            }
        }
    }

    // Always starts: user config → backup → built-in default.
    let backup = i3neu_config::backup_path(&config_path);
    let (config, report) = i3neu_config::load_with_fallback(&config_path, Some(&backup));
    tracing::info!(
        path = %config_path.display(),
        source = ?report.source,
        "config loaded"
    );
    if let Some(err) = &report.primary_error {
        tracing::warn!(err, "primary config failed to load; using fallback");
    }

    // Log default keybindings on first run or when using built-in defaults
    if is_first_run || matches!(report.source, i3neu_config::ConfigSource::Builtin) {
        tracing::info!(
            "default keybindings: Mod4+Return=Terminal({}), Mod4+d=Rofi, Mod4+q=Kill, \
             Mod4+Shift+E=Exit, Mod4+Arrows=Focus, Mod4+1..9=Workspaces, \
             Mod4+Shift+1..9=MoveToWorkspace, Mod4+r=Reload",
            config.terminal.command
        );
    }

    // Connect and claim the display *before* starting the IPC server: a second
    // instance must fail here, before it can touch the running instance's
    // socket.
    let mut backend = i3neu_wm::x11::X11Backend::connect(args.display.as_deref())
        .map_err(|err| format!("X11 backend: {err}"))?;
    backend
        .claim_instance()
        .map_err(|err| format!("X11 backend: {err}"))?;

    // Grab the keybindings of the config the WM starts with, before the event
    // loop — the first key press must already be served. The reload signal is
    // shared with the IPC thread, so a reload from either side (keybinding or
    // IPC request) ends up re-grabbing the keys.
    let reload_signal = std::sync::Arc::new(ReloadSignal::new(config.clone()));
    let config_paths = ConfigPaths {
        path: config_path.clone(),
        backup: i3neu_config::backup_path(&config_path),
        socket: socket_path.clone(),
    };
    backend.set_config(
        config.clone(),
        Some(config_paths),
        Some(std::sync::Arc::clone(&reload_signal)),
    );

    // Get the wakeup sender for the IPC thread to wake up the event loop
    // after a config reload.
    let wakeup = backend.wakeup_sender();

    // Start the config file watcher: keeps config.toml and config.gor in sync
    // and triggers an immediate reload when either changes.
    {
        let wakeup_for_watcher = wakeup.clone();
        let reload_signal_for_watcher = Arc::clone(&reload_signal);
        let config_path_for_watcher = config_path.clone();
        let backup_for_watcher = backup.clone();
        if let Err(err) =
            i3neu_wm::config_watcher::start_watching(&config_path, &gor_path, move || {
                let result = i3neu_wm::state::reload_from_disk(
                    &config_path_for_watcher,
                    &backup_for_watcher,
                    &reload_signal_for_watcher,
                );
                if result.is_ok()
                    && let Some(wakeup) = &wakeup_for_watcher
                {
                    wakeup();
                }
            })
        {
            // The WM must always start; without a watcher automatic
            // sync/reload is unavailable, but manual reload still works.
            tracing::warn!(%err, "config watcher could not be started; continuing without it");
        }
    }

    // Install SubstructureRedirect *before* scanning the existing windows:
    // anything mapped concurrently is then either in the scan or arrives as a
    // MapRequest, never in neither.
    backend
        .subscribe()
        .map_err(|err| format!("subscribing to root events: {err}"))?;

    // Subscribe to RandR events for monitor hotplug detection
    backend
        .subscribe_randr()
        .map_err(|err| format!("subscribing to RandR events: {err}"))?;

    // Initialize EWMH root window properties (must be after subscribe)
    backend.init_ewmh();

    // Crash recovery: restore the persisted tree on this X server, then adopt
    // every still-existing window. A missing or unusable state file only
    // disables restoration; the windows are then tiled fresh.
    match state_path {
        Some(path) => backend.prepare_persistence(path),
        None => tracing::warn!("no state path could be determined; crash recovery is disabled"),
    }
    backend.adopt_existing_windows();

    // Start the status bar if enabled in config
    let main_bar_config = config.bar.clone().unwrap_or_default();
    let bar_config = convert_bar_config(&main_bar_config);
    let bar_shutdown = Arc::new(AtomicBool::new(false));
    let bar_handle = run_bar(args.display.as_deref(), bar_config, bar_shutdown.clone())
        .map_err(|err| format!("failed to start bar: {err}"))?;

    // The IPC server runs on a background thread and owns the state; the
    // X11 event loop owns the main thread. If the server thread fails to
    // bind, it logs the error and stops — the WM keeps running.
    let mut state = WmState::new(config, config_path)
        .with_session(backend.session_handle())
        .with_reload_signal(std::sync::Arc::clone(&reload_signal))
        .with_wakeup(wakeup);
    // Give the action receiver to the X11 backend so it can process actions
    // from the IPC thread on the X11 thread.
    if let Some(receiver) = state.take_action_receiver() {
        backend.set_action_receiver(receiver);
    }
    let ipc_shutdown = Arc::new(AtomicBool::new(false));
    let ipc_shutdown_thread = Arc::clone(&ipc_shutdown);
    let ipc_thread = std::thread::Builder::new()
        .name("i3neu-ipc".to_owned())
        .spawn(move || {
            if let Err(err) =
                i3neu_wm::server::serve_with_shutdown(state, &socket_path, ipc_shutdown_thread)
            {
                tracing::error!(%err, "IPC server stopped");
            }
        })
        .map_err(|err| format!("IPC server thread: {err}"))?;

    // Run the X11 event loop (this blocks until the WM exits)
    let result = backend
        .run()
        .map_err(|err| format!("X11 event loop: {err}"));

    // Controlled shutdown: stop and join the IPC server (its socket file is
    // removed by serve_with_shutdown), then stop the bar thread and join it.
    ipc_shutdown.store(true, Ordering::Release);
    let _ = ipc_thread.join();

    // Signal the bar and interrupt its blocking X11/deadline wait directly;
    // no shutdown-polling helper thread is needed.
    bar_shutdown.store(true, Ordering::Relaxed);
    #[cfg(unix)]
    if let Some(mut wakeup) = bar_handle.wakeup {
        let _ = wakeup.write(&[1]);
    }
    let _ = bar_handle.thread.join();

    result
}

#[cfg(not(unix))]
fn run_wm(_args: cli::RunArgs) -> Result<(), String> {
    Err("the i3neu window manager requires a Unix system with X11".to_string())
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

fn status() -> Result<(), String> {
    let version = send(Request::GetVersion)?;
    match version {
        Reply::Version { version } => println!("protocol version: {version}"),
        Reply::Error { code, message } => {
            return Err(format!("{code}: {message}"));
        }
        other => return Err(format!("unexpected reply: {other:?}")),
    }

    let workspaces = send(Request::GetWorkspaces)?;
    match workspaces {
        Reply::Workspaces { workspaces } => {
            if workspaces.is_empty() {
                println!("no workspaces (X11 backend not active?)");
            }
            for ws in &workspaces {
                println!(
                    "workspace {}{} ({} windows){}",
                    ws.name,
                    if ws.focused { " *" } else { "" },
                    ws.window_count,
                    if ws.urgent { " [urgent]" } else { "" },
                );
            }
        }
        Reply::Error { code, message } => {
            return Err(format!("{code}: {message}"));
        }
        other => return Err(format!("unexpected reply: {other:?}")),
    }

    let windows = send(Request::GetWindows { workspace: None })?;
    match windows {
        Reply::Windows { windows } => {
            if !windows.is_empty() {
                for win in &windows {
                    println!(
                        "  window {} '{}' on workspace {}{}{}",
                        win.window_id,
                        win.name,
                        win.workspace,
                        if win.focused { " (focused)" } else { "" },
                        if win.floating { " (floating)" } else { "" },
                    );
                }
            }
        }
        Reply::Error { code, message } => {
            return Err(format!("{code}: {message}"));
        }
        other => return Err(format!("unexpected reply: {other:?}")),
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// reload
// ---------------------------------------------------------------------------

fn reload() -> Result<(), String> {
    match send(Request::ReloadConfig)? {
        Reply::Ok => {
            println!("config reloaded");
            Ok(())
        }
        Reply::Error { code, message } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

// ---------------------------------------------------------------------------
// config check
// ---------------------------------------------------------------------------

fn config_check(explicit_path: Option<&Path>) -> Result<(), String> {
    let path = resolve_config_path(explicit_path).ok_or("no config path could be determined")?;
    match i3neu_config::parse::load(&path) {
        Ok(config) => match i3neu_config::validate_with_key_names(&config, |key_name| {
            i3neu_wm::keysym::keysym_from_name(key_name).is_some()
        }) {
            Ok(()) => {
                println!(
                    "OK: {} is valid ({} keybindings)",
                    path.display(),
                    config.keybindings.len()
                );
                Ok(())
            }
            Err(err) => Err(format!("{}: validation failed: {err}", path.display())),
        },
        Err(err) => {
            // The file exists but is broken: report and suggest the fallback.
            let backup = i3neu_config::backup_path(&path);
            let hint = if backup.exists() {
                format!(" A last-known-good backup exists at {}.", backup.display())
            } else {
                " No backup exists; the built-in default would be used.".to_string()
            };
            Err(format!("{}: parse failed: {err}.{hint}", path.display()))
        }
    }
}
