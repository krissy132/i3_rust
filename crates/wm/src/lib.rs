//! `i3neu` window manager library: state, IPC request handling, and CLI
//! client helpers.
//!
//! The binary (`main.rs`) wires this library to the command line; splitting
//! it out keeps the platform-independent logic (state, request handling)
//! public and directly testable, while the unix-only socket server and the
//! X11 backend (Phase 3) stay isolated.

pub mod client;
#[cfg(unix)]
pub mod config_watcher;
pub mod exit_dialog;
pub mod keysym;
pub mod persist;
pub mod power;
pub mod registry;
pub mod server;
pub mod session;
pub mod state;
pub mod x11;
