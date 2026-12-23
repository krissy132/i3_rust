//! Workspaces module for the status bar.

use anyhow::Result;
use std::collections::HashMap;
use toml::Value;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, GetPropertyReply, Window};
use x11rb::rust_connection::RustConnection;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// EWMH atoms used by the workspaces module.
///
/// Atoms are server-global and never change, so they are interned once on the
/// first update instead of issuing six blocking roundtrips on every tick.
#[derive(Clone, Copy)]
struct WorkspaceAtoms {
    current_desktop: u32,
    number_of_desktops: u32,
    client_list: u32,
    wm_desktop: u32,
    wm_state: u32,
    demands_attention: u32,
}

fn intern_atoms(ctx: &ModuleContext<'_>) -> Result<WorkspaceAtoms> {
    let names: [&[u8]; 6] = [
        b"_NET_CURRENT_DESKTOP",
        b"_NET_NUMBER_OF_DESKTOPS",
        b"_NET_CLIENT_LIST",
        b"_NET_WM_DESKTOP",
        b"_NET_WM_STATE",
        b"_NET_WM_STATE_DEMANDS_ATTENTION",
    ];
    let mut cookies = Vec::with_capacity(names.len());
    for name in names {
        // Create the atom if it does not exist yet: a WM may publish
        // `_NET_WM_STATE_DEMANDS_ATTENTION` only after the bar started, and a
        // cached zero atom would otherwise disable urgency permanently.
        cookies.push(ctx.conn.intern_atom(false, name)?);
    }
    let mut atoms = [0u32; 6];
    for (slot, cookie) in atoms.iter_mut().zip(cookies) {
        *slot = cookie.reply()?.atom;
    }
    Ok(WorkspaceAtoms {
        current_desktop: atoms[0],
        number_of_desktops: atoms[1],
        client_list: atoms[2],
        wm_desktop: atoms[3],
        wm_state: atoms[4],
        demands_attention: atoms[5],
    })
}

fn read_cardinal_reply(reply: Option<GetPropertyReply>) -> Option<u32> {
    let reply = reply?;
    if reply.format != 32 {
        return None;
    }
    let bytes = reply.value.get(..4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
}

fn parse_window_list_reply(reply: Option<GetPropertyReply>) -> Vec<Window> {
    let Some(reply) = reply else {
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

/// Workspaces module displaying workspace numbers and status.
pub struct WorkspacesModule {
    show_empty: bool,
    show_urgent: bool,
    format_active: String,
    format_inactive: String,
    format_urgent: String,
    format_empty: String,
    atoms: Option<WorkspaceAtoms>,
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
            atoms: None,
        }
    }

    fn atoms(&mut self, ctx: &ModuleContext<'_>) -> Result<WorkspaceAtoms> {
        if let Some(atoms) = self.atoms {
            return Ok(atoms);
        }
        let atoms = intern_atoms(ctx)?;
        self.atoms = Some(atoms);
        Ok(atoms)
    }

    /// Get workspace info from EWMH atoms.
    ///
    /// All root-property requests and all per-client requests are pipelined
    /// before their replies are awaited, so one update needs at most two
    /// blocking X roundtrips regardless of the number of managed windows.
    fn get_workspace_info(&mut self, ctx: &ModuleContext) -> Result<(u32, Vec<u32>, Vec<u32>)> {
        let atoms = self.atoms(ctx)?;

        let current_desktop_cookie = ctx
            .conn
            .get_property(
                false,
                ctx.root,
                atoms.current_desktop,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok();
        let number_of_desktops_cookie = ctx
            .conn
            .get_property(
                false,
                ctx.root,
                atoms.number_of_desktops,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok();
        let client_list_cookie = ctx
            .conn
            .get_property(
                false,
                ctx.root,
                atoms.client_list,
                AtomEnum::WINDOW,
                0,
                65_536,
            )
            .ok();

        let current_desktop =
            read_cardinal_reply(current_desktop_cookie.and_then(|c| c.reply().ok()))
                .filter(|desktop| *desktop != u32::MAX)
                .map(|desktop| desktop + 1)
                .unwrap_or(1);
        let num_desktops =
            read_cardinal_reply(number_of_desktops_cookie.and_then(|c| c.reply().ok()))
                .unwrap_or(1)
                .max(1);
        let clients = parse_window_list_reply(client_list_cookie.and_then(|c| c.reply().ok()));

        let mut workspaces_with_windows = Vec::new();
        let mut urgent_workspaces = Vec::new();

        if atoms.wm_desktop == 0 {
            return Ok((current_desktop, workspaces_with_windows, urgent_workspaces));
        }

        // Only windows published in _NET_CLIENT_LIST are managed by the WM.
        // Root children that the WM does not manage must not make a workspace
        // appear occupied. Issue every client query before awaiting any reply.
        let mut client_queries = Vec::with_capacity(clients.len());
        let urgent_enabled =
            self.show_urgent && atoms.wm_state != 0 && atoms.demands_attention != 0;
        for window in clients {
            let desktop = ctx
                .conn
                .get_property(false, window, atoms.wm_desktop, AtomEnum::CARDINAL, 0, 1)
                .ok();
            let state = if urgent_enabled {
                ctx.conn
                    .get_property(false, window, atoms.wm_state, AtomEnum::ATOM, 0, 1_024)
                    .ok()
            } else {
                None
            };
            client_queries.push((window, desktop, state));
        }

        for (_window, desktop_cookie, state_cookie) in client_queries {
            let Some(desktop) = read_cardinal_reply(desktop_cookie.and_then(|c| c.reply().ok()))
            else {
                continue;
            };
            if desktop == u32::MAX || desktop >= num_desktops {
                continue;
            }
            let workspace = desktop + 1;
            if !workspaces_with_windows.contains(&workspace) {
                workspaces_with_windows.push(workspace);
            }

            if urgent_enabled
                && state_cookie
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|reply| {
                        reply.format == 32
                            && reply
                                .value
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .any(|bytes| u32::from_ne_bytes(*bytes) == atoms.demands_attention)
                    })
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

    fn event_driven(&self) -> bool {
        true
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
