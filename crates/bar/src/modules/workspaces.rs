//! Workspaces module for the status bar.

use anyhow::Result;
use std::collections::HashMap;
use toml::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

use crate::modules::{Module, ModuleContext, ModuleOutput};

fn intern_atom(ctx: &ModuleContext<'_>, name: &[u8]) -> Result<u32> {
    Ok(ctx.conn.intern_atom(true, name)?.reply()?.atom)
}

fn read_cardinal(conn: &RustConnection, window: Window, property: u32) -> Option<u32> {
    if property == 0 {
        return None;
    }
    let reply = conn
        .get_property(false, window, property, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    if reply.format != 32 {
        return None;
    }
    let bytes = reply.value.get(..4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
}

fn read_window_list(conn: &RustConnection, root: Window, property: u32) -> Vec<Window> {
    if property == 0 {
        return Vec::new();
    }
    let Ok(cookie) = conn.get_property(false, root, property, AtomEnum::WINDOW, 0, 65_536) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    if reply.format != 32 {
        return Vec::new();
    }
    reply
        .value
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_ne_bytes(*bytes))
        .collect()
}

fn window_has_state(
    conn: &RustConnection,
    window: Window,
    state_property: u32,
    state: u32,
) -> bool {
    let Ok(cookie) = conn.get_property(false, window, state_property, AtomEnum::ATOM, 0, 1_024)
    else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    reply.format == 32
        && reply
            .value
            .as_chunks::<4>()
            .0
            .iter()
            .any(|bytes| u32::from_ne_bytes(*bytes) == state)
}

/// Workspaces module displaying workspace numbers and status.
pub struct WorkspacesModule {
    show_empty: bool,
    show_urgent: bool,
    format_active: String,
    format_inactive: String,
    format_urgent: String,
    format_empty: String,
}

impl WorkspacesModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let show_empty = config
            .config
            .get("show_empty")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let show_urgent = config
            .config
            .get("show_urgent")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let format_active = config
            .config
            .get("format_active")
            .and_then(|v| v.as_str())
            .unwrap_or("[{num}]")
            .to_string();
        let format_inactive = config
            .config
            .get("format_inactive")
            .and_then(|v| v.as_str())
            .unwrap_or(" {num} ")
            .to_string();
        let format_urgent = config
            .config
            .get("format_urgent")
            .and_then(|v| v.as_str())
            .unwrap_or("*{num}*")
            .to_string();
        let format_empty = config
            .config
            .get("format_empty")
            .and_then(|v| v.as_str())
            .unwrap_or(" {num} ")
            .to_string();

        Self {
            show_empty,
            show_urgent,
            format_active,
            format_inactive,
            format_urgent,
            format_empty,
        }
    }

    /// Get workspace info from EWMH atoms.
    fn get_workspace_info(&self, ctx: &ModuleContext) -> Result<(u32, Vec<u32>, Vec<u32>)> {
        let net_current_desktop = intern_atom(ctx, b"_NET_CURRENT_DESKTOP")?;
        let current_desktop = read_cardinal(ctx.conn, ctx.root, net_current_desktop)
            .filter(|desktop| *desktop != u32::MAX)
            .map(|desktop| desktop + 1)
            .unwrap_or(1);

        let net_number_of_desktops = intern_atom(ctx, b"_NET_NUMBER_OF_DESKTOPS")?;
        let num_desktops = read_cardinal(ctx.conn, ctx.root, net_number_of_desktops)
            .unwrap_or(1)
            .max(1);

        let net_client_list = intern_atom(ctx, b"_NET_CLIENT_LIST")?;
        let clients = read_window_list(ctx.conn, ctx.root, net_client_list);

        let net_wm_desktop = intern_atom(ctx, b"_NET_WM_DESKTOP")?;
        let net_wm_state = intern_atom(ctx, b"_NET_WM_STATE")?;
        let net_wm_state_demands_attention = intern_atom(ctx, b"_NET_WM_STATE_DEMANDS_ATTENTION")?;

        let mut workspaces_with_windows = Vec::new();
        let mut urgent_workspaces = Vec::new();

        // Only windows published in _NET_CLIENT_LIST are managed by the WM.
        // Root children that the WM does not manage must not make a workspace
        // appear occupied.
        for window in clients {
            let Some(desktop) = read_cardinal(ctx.conn, window, net_wm_desktop) else {
                continue;
            };
            if desktop == u32::MAX || desktop >= num_desktops {
                continue;
            }
            let workspace = desktop + 1;
            if !workspaces_with_windows.contains(&workspace) {
                workspaces_with_windows.push(workspace);
            }

            if self.show_urgent
                && net_wm_state != 0
                && net_wm_state_demands_attention != 0
                && window_has_state(
                    ctx.conn,
                    window,
                    net_wm_state,
                    net_wm_state_demands_attention,
                )
                && !urgent_workspaces.contains(&workspace)
            {
                urgent_workspaces.push(workspace);
            }
        }

        workspaces_with_windows.sort_unstable();
        urgent_workspaces.sort_unstable();

        Ok((current_desktop, workspaces_with_windows, urgent_workspaces))
    }
}

impl Module for WorkspacesModule {
    fn name(&self) -> &str {
        "workspaces"
    }

    fn update(&mut self, ctx: &ModuleContext) -> Result<ModuleOutput> {
        let (current, with_windows, urgent) = self.get_workspace_info(ctx)?;

        let mut parts = Vec::new();
        // Show workspaces 1 to max(current, highest with windows, 1)
        let max_ws = current.max(*with_windows.last().unwrap_or(&1));

        for ws in 1..=max_ws {
            let has_windows = with_windows.contains(&ws);
            let is_urgent = urgent.contains(&ws);
            let is_active = ws == current;

            let text = if is_active {
                self.format_active.replace("{num}", &ws.to_string())
            } else if is_urgent && self.show_urgent {
                self.format_urgent.replace("{num}", &ws.to_string())
            } else if has_windows {
                self.format_inactive.replace("{num}", &ws.to_string())
            } else if self.show_empty {
                self.format_empty.replace("{num}", &ws.to_string())
            } else {
                continue; // Skip empty workspaces
            };
            parts.push(text);
        }

        let text = parts.join("");

        Ok(ModuleOutput {
            text,
            ..Default::default()
        })
    }
}
