//! Workspaces module for the status bar.

use anyhow::Result;
use std::collections::HashMap;
use toml::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

use crate::modules::{Module, ModuleContext, ModuleOutput};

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
        // Get _NET_CURRENT_DESKTOP (0-indexed)
        let net_current_desktop = ctx
            .conn
            .intern_atom(true, b"_NET_CURRENT_DESKTOP")?
            .reply()?
            .atom;
        let current_desktop = if net_current_desktop != 0 {
            let reply = ctx
                .conn
                .get_property(
                    false,
                    ctx.root,
                    net_current_desktop,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )?
                .reply()?;
            if reply.format == 32 && reply.value.len() >= 4 {
                u32::from_ne_bytes(reply.value[0..4].try_into().unwrap()) + 1 // Convert to 1-indexed
            } else {
                1
            }
        } else {
            1
        };

        // Get _NET_NUMBER_OF_DESKTOPS
        let net_number_of_desktops = ctx
            .conn
            .intern_atom(true, b"_NET_NUMBER_OF_DESKTOPS")?
            .reply()?
            .atom;
        let num_desktops = if net_number_of_desktops != 0 {
            let reply = ctx
                .conn
                .get_property(
                    false,
                    ctx.root,
                    net_number_of_desktops,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )?
                .reply()?;
            if reply.format == 32 && reply.value.len() >= 4 {
                u32::from_ne_bytes(reply.value[0..4].try_into().unwrap()).max(1)
            } else {
                1
            }
        } else {
            1
        };

        // Get workspaces with windows by scanning _NET_WM_DESKTOP on all windows
        // This is a simplified approach - in reality we'd query the WM via IPC
        // For now, we'll just return all workspaces up to num_desktops
        let mut workspaces_with_windows = Vec::new();
        let mut urgent_workspaces = Vec::new();

        // Query all windows on root to find their desktops
        let children = ctx.conn.query_tree(ctx.root)?.reply()?.children;

        let net_wm_desktop = ctx
            .conn
            .intern_atom(true, b"_NET_WM_DESKTOP")?
            .reply()?
            .atom;

        let net_wm_state = ctx.conn.intern_atom(true, b"_NET_WM_STATE")?.reply()?.atom;

        let net_wm_state_demands_attention = ctx
            .conn
            .intern_atom(true, b"_NET_WM_STATE_DEMANDS_ATTENTION")?
            .reply()?
            .atom;

        for window in children {
            // Check _NET_WM_DESKTOP
            if net_wm_desktop != 0 {
                if let Ok(reply) =
                    ctx.conn
                        .get_property(false, window, net_wm_desktop, AtomEnum::CARDINAL, 0, 1)
                {
                    if let Ok(reply) = reply.reply() {
                        if reply.format == 32 && reply.value.len() >= 4 {
                            let desktop = u32::from_ne_bytes(reply.value[0..4].try_into().unwrap());
                            if desktop != 0xFFFFFFFF && desktop < num_desktops {
                                let ws_num = desktop + 1; // Convert to 1-indexed
                                if !workspaces_with_windows.contains(&ws_num) {
                                    workspaces_with_windows.push(ws_num);
                                }
                            }
                        }
                    }
                }
            }

            // Check for urgency (_NET_WM_STATE_DEMANDS_ATTENTION)
            if self.show_urgent && net_wm_state != 0 && net_wm_state_demands_attention != 0 {
                if let Ok(reply) =
                    ctx.conn
                        .get_property(false, window, net_wm_state, AtomEnum::ATOM, 0, 64)
                {
                    if let Ok(reply) = reply.reply() {
                        if reply.format == 32 {
                            for chunk in reply.value.as_chunks::<4>().0 {
                                let atom = u32::from_ne_bytes(*chunk);
                                if atom == net_wm_state_demands_attention {
                                    if net_wm_desktop != 0 {
                                        if let Ok(d_reply) = ctx.conn.get_property(
                                            false,
                                            window,
                                            net_wm_desktop,
                                            AtomEnum::CARDINAL,
                                            0,
                                            1,
                                        ) {
                                            if let Ok(d_reply) = d_reply.reply() {
                                                if d_reply.format == 32 && d_reply.value.len() >= 4
                                                {
                                                    let desktop = u32::from_ne_bytes(
                                                        d_reply.value[0..4].try_into().unwrap(),
                                                    );
                                                    if desktop != 0xFFFFFFFF
                                                        && desktop < num_desktops
                                                    {
                                                        let ws_num = desktop + 1;
                                                        if !urgent_workspaces.contains(&ws_num) {
                                                            urgent_workspaces.push(ws_num);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        workspaces_with_windows.sort();
        urgent_workspaces.sort();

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
