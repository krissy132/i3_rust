//! i3neu-bar — A configurable status bar for i3neu window manager.
//!
//! This crate implements an EWMH-compliant dock/panel that reserves screen
//! space via `_NET_WM_STRUT_PARTIAL`, displays workspace information, clock,
//! and battery status, and is fully configurable via TOML.
//
// Temporarily allow some clippy lints while the bar is under development
#![allow(clippy::needless_borrow)]
#![allow(clippy::unnecessary_cast)]
#![allow(clippy::collapsible_if)]
#![allow(dead_code)]
#![allow(clippy::manual_checked_ops)]
#![allow(unused_variables)]
#![allow(unused_imports)]

pub mod canvas;
pub mod config;
mod font;
pub mod modules;
pub mod render;
pub mod strut;

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use i3neu_wm_core::Rect;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as RandrConnectionExt, NotifyMask};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
    CreateWindowAux, Cursor, EventMask, GrabMode, GrabStatus, PropMode, Property, Timestamp,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

pub use crate::config::BarConfig;
use crate::config::MAX_BAR_HEIGHT;
use crate::modules::{Module, ModuleContext, ModuleOutput};
use crate::render::BarRenderer;
use crate::strut::StrutManager;

/// Geometry of the bar window in root-window coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BarGeometry {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

impl BarGeometry {
    /// Compute safe geometry for the current root screen.
    ///
    /// The configured height is bounded before it is converted to an X11
    /// dimension and is additionally capped to the screen height. This keeps
    /// every cast lossless and prevents an oversized bar from reserving more
    /// space than the screen contains.
    fn new(
        position: &str,
        screen_width: u16,
        screen_height: u16,
        configured_height: u32,
    ) -> Result<Self> {
        if configured_height == 0 || configured_height > MAX_BAR_HEIGHT {
            anyhow::bail!(
                "bar height must be between 1 and {MAX_BAR_HEIGHT} pixels, got {configured_height}"
            );
        }
        if screen_width == 0 || screen_height == 0 {
            anyhow::bail!("bar cannot be created on an empty screen");
        }

        let bar_thickness = configured_height.min(u32::from(screen_height));
        let (x, y, width, height) = match position {
            "top" => (0i32, 0i32, u32::from(screen_width), bar_thickness),
            "bottom" => (
                0i32,
                i32::from(screen_height) - bar_thickness as i32,
                u32::from(screen_width),
                bar_thickness,
            ),
            "left" => (0i32, 0i32, bar_thickness, u32::from(screen_height)),
            "right" => (
                i32::from(screen_width) - bar_thickness as i32,
                0i32,
                bar_thickness,
                u32::from(screen_height),
            ),
            other => anyhow::bail!("unsupported bar position: {other}"),
        };

        Ok(Self {
            x: i16::try_from(x).context("bar x coordinate does not fit into X11")?,
            y: i16::try_from(y).context("bar y coordinate does not fit into X11")?,
            width: u16::try_from(width).context("bar width does not fit into X11")?,
            height: u16::try_from(height).context("bar height does not fit into X11")?,
        })
    }
}

/// State of an in-progress mouse drag of the bar window.
#[derive(Clone, Copy, Debug, Default)]
struct DragState {
    active: bool,
    /// Bar window x when the drag started.
    start_x: i16,
    /// Bar window y when the drag started.
    start_y: i16,
    /// Root-window x of the pointer when the drag started.
    start_root_x: i16,
    /// Root-window y of the pointer when the drag started.
    start_root_y: i16,
}

/// The main status bar struct.
pub struct Bar {
    conn: Arc<RustConnection>,
    screen_num: usize,
    root: Window,
    config: BarConfig,
    window: Window,
    geometry: BarGeometry,
    renderer: BarRenderer,
    strut_manager: StrutManager,
    modules: Vec<Box<dyn Module>>,
    module_outputs: HashMap<String, ModuleOutput>,
    /// Next refresh deadline for modules with a dedicated cadence.
    module_next_updates: HashMap<String, Instant>,
    /// Whether any enabled module follows the bar-wide update interval.
    has_global_refresh: bool,
    /// Root property atom for EWMH's current workspace number.
    current_desktop_atom: u32,
    net_client_list_atom: u32,
    net_number_of_desktops_atom: u32,
    net_wm_desktop_atom: u32,
    net_wm_state_atom: u32,
    /// Managed client windows whose `_NET_WM_STATE`/`_NET_WM_DESKTOP`
    /// changes refresh the workspaces module without periodic polling.
    watched_clients: HashSet<Window>,
    running: Arc<Mutex<bool>>,
    shutdown_signal: Option<Arc<AtomicBool>>,
    /// Active pointer grab for dragging the bar window (`None` when idle).
    drag: Option<DragState>,
    /// Read side of the WM's shutdown wakeup socket. No helper thread or
    /// periodic atomic polling is needed when this is installed.
    #[cfg(unix)]
    shutdown_wakeup: Option<UnixStream>,
}

impl Bar {
    /// Create a new status bar instance.
    pub fn new(
        conn: RustConnection,
        screen_num: usize,
        config: BarConfig,
        shutdown_signal: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Self> {
        let conn = Arc::new(conn);
        let setup = conn.setup();
        let screen = setup
            .roots
            .get(screen_num)
            .context("invalid screen number")?;
        let root = screen.root;
        let depth = screen.root_depth;
        let visual = screen.root_visual;
        let default_colormap = screen.default_colormap;

        // Subscribe before creating any bar resources so a failure cannot leave
        // an orphaned dock window behind. RandR screen-change events keep the
        // bar aligned with the root window after a resolution change.
        conn.randr_select_input(root, NotifyMask::SCREEN_CHANGE)?
            .check()?;

        // Workspace changes are published as an EWMH root-property update.
        // Selecting PropertyChange on the root gives the bar an immediate,
        // event-driven refresh signal instead of waiting for the next poll.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        let current_desktop_atom = conn
            .intern_atom(false, b"_NET_CURRENT_DESKTOP")?
            .reply()?
            .atom;
        let net_client_list_atom = conn.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
        let net_number_of_desktops_atom = conn
            .intern_atom(false, b"_NET_NUMBER_OF_DESKTOPS")?
            .reply()?
            .atom;
        let net_wm_desktop_atom = conn.intern_atom(false, b"_NET_WM_DESKTOP")?.reply()?.atom;
        let net_wm_state_atom = conn.intern_atom(false, b"_NET_WM_STATE")?.reply()?.atom;

        // Create the bar window
        let window = conn.generate_id().context("generate window id")?;

        // The setup dimensions describe the server's initial screen and do not
        // change after RandR resizes it. Query the live root geometry instead.
        let (screen_width, screen_height) = Self::root_size(&conn, root)?;
        let geometry =
            BarGeometry::new(&config.position, screen_width, screen_height, config.height)?;

        // Select exposure, structure notify and pointer events on the bar
        // window so it can be dragged with button 1.
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION,
            )
            .background_pixel(0); // Will be set by renderer

        conn.create_window(
            depth,
            window,
            root,
            geometry.x,
            geometry.y,
            geometry.width,
            geometry.height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &aux,
        )?
        .check()?;

        // Set window type to DOCK
        let net_wm_window_type = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE")?
            .reply()?
            .atom;
        let net_wm_window_type_dock = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")?
            .reply()?
            .atom;
        conn.change_property(
            PropMode::REPLACE,
            window,
            net_wm_window_type,
            AtomEnum::ATOM,
            32,
            1,
            &net_wm_window_type_dock.to_ne_bytes(),
        )?
        .check()?;

        // Set struts to reserve screen space
        let strut_manager = StrutManager::new(
            conn.clone(),
            window,
            config.position.clone(),
            u32::from(geometry.height),
        );
        strut_manager.apply(u32::from(geometry.width), u32::from(screen_height))?;

        // NOTE (mouse trap fix): The bar deliberately does NOT grab the
        // pointer at startup. A previous version called `grab_pointer` here
        // with `confine_to` set to the bar window itself, which confined the
        // pointer to the bar area for the whole session and was never released
        // (`ungrab_pointer` was never called for it). That trapped the mouse
        // on the bar and made the rest of the desktop unreachable.
        //
        // Dragging the bar with button 1 still works: the ButtonPress handler
        // below grabs the pointer only for the duration of the drag, and the
        // ButtonRelease handler releases it again (`grab_pointer`/`ungrab_pointer`
        // with `confine_to = None`). That grab has a clear begin/end lifecycle
        // and never outlives the drag interaction.

        // Create renderer with initial geometry (window is created with known size)
        let initial_width = u32::from(geometry.width);
        let initial_height = u32::from(geometry.height);
        let renderer = BarRenderer::new(
            conn.clone(),
            window,
            default_colormap,
            visual,
            depth,
            config.clone(),
            initial_width,
            initial_height,
            screen_num,
        )?;

        // Initialize modules and their refresh deadlines. Modules with their
        // own cadence (clock, battery fallback) are scheduled individually;
        // event-driven modules (workspaces, battery on Linux with uevents) are
        // only updated on startup and on the events they subscribed to.
        let modules = Self::create_modules(&config);
        let has_global_refresh = modules
            .iter()
            .any(|module| !module.event_driven() && module.refresh_interval().is_none());
        let now = Instant::now();
        let module_next_updates = modules
            .iter()
            .filter(|module| !module.event_driven())
            .filter_map(|module| {
                module
                    .next_refresh(now)
                    .map(|deadline| (module.name().to_string(), deadline))
            })
            .collect();

        Ok(Self {
            conn,
            screen_num,
            root,
            config,
            window,
            geometry,
            renderer,
            strut_manager,
            modules,
            module_outputs: HashMap::new(),
            module_next_updates,
            has_global_refresh,
            current_desktop_atom,
            net_client_list_atom,
            net_number_of_desktops_atom,
            net_wm_desktop_atom,
            net_wm_state_atom,
            watched_clients: HashSet::new(),
            running: Arc::new(Mutex::new(true)),
            shutdown_signal,
            drag: None,
            #[cfg(unix)]
            shutdown_wakeup: None,
        })
    }

    /// Read the live size of the root window.
    fn root_size(conn: &RustConnection, root: Window) -> Result<(u16, u16)> {
        let geometry = conn.get_geometry(root)?.reply()?;
        if geometry.width == 0 || geometry.height == 0 {
            anyhow::bail!("root window has an empty geometry");
        }
        Ok((geometry.width, geometry.height))
    }

    /// Recompute the bar geometry and all size-dependent resources.
    fn refresh_geometry(&mut self) -> Result<()> {
        let (screen_width, screen_height) = Self::root_size(&self.conn, self.root)?;
        let geometry = BarGeometry::new(
            &self.config.position,
            screen_width,
            screen_height,
            self.config.height,
        )?;

        if geometry != self.geometry {
            // Allocate the new backing resources before changing the window.
            // A failed allocation therefore leaves the previous bar usable.
            self.renderer
                .resize(u32::from(geometry.width), u32::from(geometry.height))?;
            self.conn
                .configure_window(
                    self.window,
                    &ConfigureWindowAux::new()
                        .x(i32::from(geometry.x))
                        .y(i32::from(geometry.y))
                        .width(u32::from(geometry.width))
                        .height(u32::from(geometry.height)),
                )?
                .check()?;
            self.geometry = geometry;
        }

        // Struts depend on both the current root width and the effective bar
        // height, so refresh them even when the window geometry did not move.
        self.strut_manager
            .set_height(u32::from(self.geometry.height));
        self.strut_manager
            .apply(u32::from(self.geometry.width), u32::from(screen_height))?;
        self.conn.flush()?;
        Ok(())
    }

    /// Create module instances from configuration.
    fn create_modules(config: &BarConfig) -> Vec<Box<dyn Module>> {
        let mut modules: Vec<Box<dyn Module>> = Vec::new();

        for module_config in &config.modules {
            if !module_config.enabled {
                continue;
            }
            match module_config.name.as_str() {
                "clock" => modules.push(Box::new(modules::clock::ClockModule::new(module_config))),
                "workspaces" => modules.push(Box::new(modules::workspaces::WorkspacesModule::new(
                    module_config,
                ))),
                "battery" => modules.push(Box::new(modules::battery::BatteryModule::new(
                    module_config,
                ))),
                "cpu" => modules.push(Box::new(modules::cpu::CpuModule::new(module_config))),
                "ram" => modules.push(Box::new(modules::ram::RamModule::new(module_config))),
                "gpu" => modules.push(Box::new(modules::gpu::GpuModule::new(module_config))),
                "network" => modules.push(Box::new(modules::network::NetworkModule::new(
                    module_config,
                ))),
                _ => {
                    tracing::warn!("Unknown module: {}", module_config.name);
                }
            }
        }
        modules
    }

    /// Install the read side of a socket pair used to interrupt the event loop
    /// immediately when the WM shuts down. The caller keeps the write side.
    #[cfg(unix)]
    pub fn set_shutdown_wakeup(&mut self, wakeup: UnixStream) {
        self.shutdown_wakeup = Some(wakeup);
    }

    /// Map the bar window and start the event loop.
    pub fn run(mut self) -> Result<()> {
        // Map the window
        self.conn.map_window(self.window)?.check()?;
        self.conn.flush()?;

        // Watch the current managed clients before the first render so
        // urgency and desktop changes arrive without polling.
        if let Err(err) = self.sync_client_watch() {
            tracing::debug!(%err, "initial client watch failed; using root events only");
        }

        // Initial render
        self.update_modules()?;
        self.renderer.render(&self.module_outputs)?;
        self.conn.flush()?;

        // Event loop
        let mut last_update = Instant::now();
        let update_interval = Duration::from_millis(self.config.update_interval_ms);
        #[cfg(unix)]
        if let Some(wakeup) = &self.shutdown_wakeup {
            wakeup
                .set_nonblocking(true)
                .context("configure bar shutdown wakeup")?;
        }

        loop {
            // Check if we should stop (internal flag or external shutdown signal)
            if !*self.running.lock().unwrap() {
                break;
            }
            if let Some(signal) = &self.shutdown_signal {
                if signal.load(Ordering::Relaxed) {
                    break;
                }
            }

            // Coalesce every event and every deadline reached in this
            // iteration into one presentation. Expose/configure/RandR events
            // request a redraw even when the module values are unchanged.
            let mut needs_render = false;
            while let Some(event) = self.conn.poll_for_event()? {
                needs_render |= self.handle_event(&event)?;
            }

            // Update modules that follow the bar's global cadence. Modules
            // with a dedicated cadence or event-driven modules are handled
            // independently below.
            if self.has_global_refresh && last_update.elapsed() >= update_interval {
                needs_render |= self.update_global_modules()?;
                last_update = Instant::now();
            }

            // Update modules with a dedicated cadence, such as the battery's
            // 200 ms fallback or the clock's wall-clock-aligned deadline.
            needs_render |= self.update_scheduled_modules()?;

            if needs_render {
                self.renderer.render(&self.module_outputs)?;
                self.conn.flush()?;
            }

            let next_update = self.next_update_deadline(last_update, update_interval);
            #[cfg(unix)]
            {
                let ready_modules =
                    self.wait_for_update(next_update, self.shutdown_wakeup.as_ref())?;
                if self.handle_module_poll_events(&ready_modules)? {
                    self.renderer.render(&self.module_outputs)?;
                    self.conn.flush()?;
                }
            }
            #[cfg(not(unix))]
            self.wait_for_update_fallback(next_update);
        }

        // Shutdown/restart: never leave a pointer grab behind when the bar
        // stops, even if the drag was still active.
        self.abort_drag();
        Ok(())
    }

    /// Handle one X11 event and return whether this iteration must render.
    fn handle_event(&mut self, event: &x11rb::protocol::Event) -> Result<bool> {
        use x11rb::protocol::Event;
        match event {
            Event::Expose(ev) if ev.window == self.window => Ok(true),
            Event::ConfigureNotify(ev) if ev.window == self.window => {
                // Window was resized/moved, re-render even if its module output
                // did not change. resize() itself ignores identical dimensions.
                self.renderer.handle_configure(ev)?;
                Ok(true)
            }
            Event::ButtonPress(ev)
                if ev.event == self.window && ev.detail == 1 && self.config.draggable =>
            {
                // Never start a drag (and never keep a grab) unless the server
                // actually granted the pointer. `confine_to = 0` is mandatory:
                // passing the bar window here confined the pointer to the bar
                // area and trapped the desktop mouse.
                match self.conn.grab_pointer(
                    false,
                    self.window,
                    EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::BUTTON_MOTION,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    Window::from(0u32), // confine_to: none
                    Cursor::from(0u32), // no visible cursor change during the grab
                    ev.time,
                ) {
                    Ok(cookie) => match cookie.reply() {
                        Ok(reply) if reply.status == GrabStatus::SUCCESS => {
                            self.drag = Some(DragState {
                                active: true,
                                start_x: self.geometry.x,
                                start_y: self.geometry.y,
                                start_root_x: ev.root_x,
                                start_root_y: ev.root_y,
                            });
                        }
                        Ok(reply) => {
                            tracing::debug!(
                                status = ?reply.status,
                                "bar drag ignored: pointer grab was not granted"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(%err, "bar drag ignored: pointer grab failed");
                        }
                    },
                    Err(err) => {
                        tracing::warn!(%err, "bar drag ignored: could not request pointer grab");
                    }
                }
                Ok(false)
            }
            Event::MotionNotify(ev) if self.drag.is_some() => {
                // Drag the bar window to follow the pointer and update the
                // strut so the WM keeps reserving the right screen area.
                let Some(drag) = self.drag else {
                    return Ok(false);
                };
                let (screen_width, screen_height) = Self::root_size(&self.conn, self.root)?;
                let dx = i32::from(ev.root_x) - i32::from(drag.start_root_x);
                let dy = i32::from(ev.root_y) - i32::from(drag.start_root_y);
                let new_x = (i32::from(drag.start_x) + dx).clamp(
                    0,
                    i32::from(screen_width).saturating_sub(i32::from(self.geometry.width)),
                ) as i16;
                let new_y = (i32::from(drag.start_y) + dy).clamp(
                    0,
                    i32::from(screen_height).saturating_sub(i32::from(self.geometry.height)),
                ) as i16;

                if new_x != self.geometry.x || new_y != self.geometry.y {
                    self.conn
                        .configure_window(
                            self.window,
                            &ConfigureWindowAux::new()
                                .x(i32::from(new_x))
                                .y(i32::from(new_y)),
                        )?
                        .check()?;

                    // Recompute the strut from the dragged position so the WM
                    // reserves space at the new screen edge.
                    let bar_thickness = u32::from(self.geometry.height);
                    let (left, right, top, bottom) = if new_y < screen_height as i16 / 3 {
                        (0, 0, bar_thickness, 0)
                    } else if new_y > (screen_height as i16 * 2) / 3 {
                        (0, 0, 0, bar_thickness)
                    } else if new_x < screen_width as i16 / 3 {
                        (bar_thickness, 0, 0, 0)
                    } else if new_x > (screen_width as i16 * 2) / 3 {
                        (0, bar_thickness, 0, 0)
                    } else {
                        (0, 0, 0, 0)
                    };
                    self.strut_manager
                        .set_manual_strut(left, right, top, bottom);
                    self.strut_manager
                        .apply(u32::from(screen_width), u32::from(screen_height))?;
                    self.geometry.x = new_x;
                    self.geometry.y = new_y;
                }
                Ok(true)
            }
            Event::ButtonRelease(ev)
                if ev.event == self.window && ev.detail == 1 && self.drag.is_some() =>
            {
                // Release the active drag grab with the server timestamp from
                // the release event (CURRENT_TIME/0 can be ignored or race
                // with the original grab).
                self.end_drag(ev.time)?;

                // Dock the bar to the nearest screen edge and remember the
                // chosen position in the config, so it survives a reload.
                let (screen_width, screen_height) = Self::root_size(&self.conn, self.root)?;
                let bar_thickness = u32::from(self.geometry.height);
                let cx = i32::from(self.geometry.x) + i32::from(self.geometry.width) / 2;
                let cy = i32::from(self.geometry.y) + i32::from(self.geometry.height) / 2;
                let sw = i32::from(screen_width);
                let sh = i32::from(screen_height);

                let (new_position, new_x, new_y) = if cx < sw / 4 {
                    // Left edge
                    ("left", 0, cy.clamp(0, sh - bar_thickness as i32))
                } else if cx > sw * 3 / 4 {
                    // Right edge
                    (
                        "right",
                        sw - bar_thickness as i32,
                        cy.clamp(0, sh - bar_thickness as i32),
                    )
                } else if cy < sh / 4 {
                    // Top edge
                    ("top", cx.clamp(0, sw - bar_thickness as i32), 0)
                } else if cy > sh * 3 / 4 {
                    // Bottom edge
                    (
                        "bottom",
                        cx.clamp(0, sw - bar_thickness as i32),
                        sh - bar_thickness as i32,
                    )
                } else {
                    // Closest edge by distance
                    let dist_left = cx as u32;
                    let dist_right = (sw - cx) as u32;
                    let dist_top = cy as u32;
                    let dist_bottom = (sh - cy) as u32;
                    let min = dist_left.min(dist_right).min(dist_top).min(dist_bottom);
                    if min == dist_left {
                        ("left", 0, cy.clamp(0, sh - bar_thickness as i32))
                    } else if min == dist_right {
                        (
                            "right",
                            sw - bar_thickness as i32,
                            cy.clamp(0, sh - bar_thickness as i32),
                        )
                    } else if min == dist_top {
                        ("top", cx.clamp(0, sw - bar_thickness as i32), 0)
                    } else {
                        (
                            "bottom",
                            cx.clamp(0, sw - bar_thickness as i32),
                            sh - bar_thickness as i32,
                        )
                    }
                };

                if new_position != self.config.position {
                    self.config.position = new_position.to_string();
                }
                let new_x = i16::try_from(new_x).unwrap_or(0);
                let new_y = i16::try_from(new_y).unwrap_or(0);
                if new_x != self.geometry.x || new_y != self.geometry.y {
                    self.conn
                        .configure_window(
                            self.window,
                            &ConfigureWindowAux::new()
                                .x(i32::from(new_x))
                                .y(i32::from(new_y)),
                        )?
                        .check()?;
                    self.geometry.x = new_x;
                    self.geometry.y = new_y;
                }

                // Return to the position-derived strut now that the drag ended.
                self.strut_manager.clear_manual_strut();
                self.strut_manager
                    .apply(u32::from(self.geometry.width), u32::from(screen_height))?;
                Ok(false)
            }
            Event::ClientMessage(_ev) => {
                // Could handle button clicks on modules here.
                Ok(false)
            }
            Event::PropertyNotify(ev) if ev.state == Property::NEW_VALUE => {
                if ev.window == self.root {
                    if ev.atom == self.net_client_list_atom {
                        if let Err(err) = self.sync_client_watch() {
                            tracing::debug!(%err, "client watch update failed");
                        }
                    }
                    if ev.atom == self.current_desktop_atom
                        || ev.atom == self.net_number_of_desktops_atom
                        || ev.atom == self.net_client_list_atom
                    {
                        // The WM changed the active workspace or the managed
                        // client set. Refresh only the workspace module
                        // immediately; independently scheduled modules keep
                        // their own cadence.
                        return self.update_named_module("workspaces");
                    }
                    Ok(false)
                } else if self.watched_clients.contains(&ev.window)
                    && (ev.atom == self.net_wm_desktop_atom || ev.atom == self.net_wm_state_atom)
                {
                    // A managed window moved between workspaces or changed
                    // its urgency hint.
                    self.update_named_module("workspaces")
                } else {
                    Ok(false)
                }
            }
            Event::RandrScreenChangeNotify(ev) if ev.root == self.root => {
                // A screen change invalidates the bar's drag coordinates and
                // could leave a stale pointer grab behind: release it first.
                self.abort_drag();
                self.refresh_geometry()?;
                self.update_modules()?;
                // Geometry and server-side contents may have changed even when
                // every module produced exactly the same value as before.
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Release an active drag's pointer grab with `time`, clearing drag state.
    fn end_drag(&mut self, time: Timestamp) -> Result<()> {
        if self.drag.take().is_none() {
            return Ok(());
        }
        match self.conn.ungrab_pointer(time) {
            Ok(cookie) => {
                if let Err(err) = cookie.check() {
                    tracing::warn!(%err, "could not release the bar pointer grab");
                }
            }
            Err(err) => tracing::warn!(%err, "could not un-grab the bar pointer"),
        }
        self.conn
            .flush()
            .context("flush after releasing the bar pointer grab")?;
        Ok(())
    }

    /// Abort an in-progress drag, releasing the pointer grab immediately.
    fn abort_drag(&mut self) {
        if self.drag.take().is_none() {
            return;
        }
        match self.conn.ungrab_pointer(x11rb::CURRENT_TIME) {
            Ok(cookie) => {
                if let Err(err) = cookie.check() {
                    tracing::warn!(%err, "could not release the bar pointer grab during abort");
                }
            }
            Err(err) => tracing::warn!(%err, "could not un-grab the bar pointer during abort"),
        }
        let _ = self.conn.flush();
    }

    /// Store an output and report whether it differs from the previous value.
    fn store_module_output(
        outputs: &mut HashMap<String, ModuleOutput>,
        name: String,
        output: ModuleOutput,
    ) -> bool {
        if outputs.get(&name) == Some(&output) {
            return false;
        }
        outputs.insert(name, output);
        true
    }

    /// Subscribe to `_NET_WM_STATE` and `_NET_WM_DESKTOP` changes of every
    /// managed client currently published in `_NET_CLIENT_LIST`.
    ///
    /// Without this, urgency or a cross-workspace move of a non-focused window
    /// would only be noticed by periodic polling. Existing windows keep their
    /// selection; vanished windows leave the watch set and their server-side
    /// selection is cleaned up automatically when they are destroyed.
    fn sync_client_watch(&mut self) -> Result<()> {
        if self.net_client_list_atom == 0 {
            return Ok(());
        }
        let reply = self
            .conn
            .get_property(
                false,
                self.root,
                self.net_client_list_atom,
                AtomEnum::WINDOW,
                0,
                65_536,
            )?
            .reply()?;
        let clients: HashSet<Window> = if reply.format == 32 {
            reply
                .value
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| u32::from_ne_bytes(*bytes))
                .collect()
        } else {
            HashSet::new()
        };

        for &window in clients.difference(&self.watched_clients) {
            match self.conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            ) {
                Ok(cookie) => {
                    if let Err(err) = cookie.check() {
                        tracing::debug!(window, %err, "could not watch client properties");
                    }
                }
                Err(err) => {
                    tracing::debug!(window, %err, "could not watch client properties");
                }
            }
        }
        self.watched_clients = clients;
        Ok(())
    }

    /// Update all modules and collect their outputs.
    fn update_modules(&mut self) -> Result<bool> {
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };
        let mut changed = false;

        for module in &mut self.modules {
            let name = module.name().to_string();
            let output = match module.update(&ctx) {
                Ok(output) => output,
                Err(e) => {
                    tracing::warn!("Module {name} update failed: {e}");
                    ModuleOutput {
                        text: format!("⚠ {name}"),
                        ..Default::default()
                    }
                }
            };
            changed |= Self::store_module_output(&mut self.module_outputs, name, output);
        }
        Ok(changed)
    }

    /// Update modules that follow the bar's global refresh cadence.
    ///
    /// Modules with a dedicated cadence are deliberately skipped here; they
    /// are refreshed by [`Self::update_scheduled_modules`].
    fn update_global_modules(&mut self) -> Result<bool> {
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };
        let mut changed = false;

        for module in &mut self.modules {
            if module.event_driven() || module.refresh_interval().is_some() {
                continue;
            }
            let name = module.name().to_string();
            let output = match module.update(&ctx) {
                Ok(output) => output,
                Err(e) => {
                    tracing::warn!("Module {name} update failed: {e}");
                    ModuleOutput {
                        text: format!("⚠ {name}"),
                        ..Default::default()
                    }
                }
            };
            changed |= Self::store_module_output(&mut self.module_outputs, name, output);
        }
        Ok(changed)
    }

    /// Refresh modules that have their own cadence.
    ///
    /// Returns whether at least one module's output actually changed.
    fn update_scheduled_modules(&mut self) -> Result<bool> {
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };
        let now = Instant::now();
        let mut updated = false;

        for module in &mut self.modules {
            if module.event_driven() {
                continue;
            }
            if module.refresh_interval().is_none() {
                continue;
            }
            let name = module.name().to_string();
            let deadline = self.module_next_updates.get(&name).copied().unwrap_or(now);
            if now < deadline {
                continue;
            }

            let output = match module.update(&ctx) {
                Ok(output) => output,
                Err(e) => {
                    tracing::warn!("Module {name} update failed: {e}");
                    ModuleOutput {
                        text: format!("⚠ {name}"),
                        ..Default::default()
                    }
                }
            };
            updated |= Self::store_module_output(&mut self.module_outputs, name.clone(), output);

            // Anchor the next deadline to the previous one instead of the
            // completion time. Update and render latency therefore does not
            // accumulate and shorten the effective polling period. If one
            // update overran a whole interval, fall back to a fresh deadline;
            // no scheduler can preserve a missed cadence in that case.
            let finished = Instant::now();
            let next = module
                .next_refresh(deadline)
                .filter(|next| *next > finished)
                .or_else(|| module.next_refresh(finished))
                .unwrap_or(finished);
            self.module_next_updates.insert(name, next);
        }

        Ok(updated)
    }

    /// Update modules whose poll descriptor became readable.
    ///
    /// Returns whether at least one output changed and needs a redraw.
    #[cfg(unix)]
    fn handle_module_poll_events(&mut self, ready_indices: &[usize]) -> Result<bool> {
        let mut changed = false;
        for &index in ready_indices {
            let Some(module) = self.modules.get_mut(index) else {
                continue;
            };
            if !module.on_poll_ready() {
                continue;
            }
            let name = module.name().to_string();
            let ctx = ModuleContext {
                conn: &self.conn,
                root: self.root,
                screen_num: self.screen_num,
            };
            let output = match module.update(&ctx) {
                Ok(output) => output,
                Err(e) => {
                    tracing::warn!("Module {name} update failed: {e}");
                    ModuleOutput {
                        text: format!("⚠ {name}"),
                        ..Default::default()
                    }
                }
            };
            changed |= Self::store_module_output(&mut self.module_outputs, name.clone(), output);
            if !module.event_driven()
                && module.refresh_interval().is_some()
                && let Some(deadline) = module.next_refresh(Instant::now())
            {
                self.module_next_updates.insert(name, deadline);
            }
        }
        Ok(changed)
    }

    /// Return the earliest global or module-specific refresh deadline.
    fn next_update_deadline(
        &self,
        last_global_update: Instant,
        global_interval: Duration,
    ) -> Option<Instant> {
        let global = self
            .has_global_refresh
            .then(|| last_global_update.checked_add(global_interval))
            .flatten();
        global
            .into_iter()
            .chain(self.module_next_updates.values().copied())
            .min()
    }

    /// Wait for X11/shutdown/module readiness or the earliest refresh deadline.
    ///
    /// Returns the indices of modules whose poll descriptor became readable.
    #[cfg(unix)]
    fn wait_for_update(
        &self,
        deadline: Option<Instant>,
        wakeup: Option<&UnixStream>,
    ) -> Result<Vec<usize>> {
        let wakeup_fd = wakeup.map_or(-1, AsRawFd::as_raw_fd);
        let mut fds = Vec::with_capacity(2 + self.modules.len());
        fds.push(libc::pollfd {
            fd: self.conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        fds.push(libc::pollfd {
            fd: wakeup_fd,
            events: if wakeup_fd < 0 { 0 } else { libc::POLLIN },
            revents: 0,
        });
        let mut module_fds = Vec::new();
        for (index, module) in self.modules.iter().enumerate() {
            if let Some(fd) = module.poll_fd() {
                module_fds.push(index);
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }

        loop {
            for fd in &mut fds {
                fd.revents = 0;
            }
            let mut timeout = Self::poll_timeout(deadline);
            if wakeup.is_none() {
                // External callers that only provide the legacy AtomicBool
                // still stop promptly without an extra polling thread. The WM
                // installs a real wakeup and never uses this fallback.
                const SHUTDOWN_FALLBACK_MS: libc::c_int = 100;
                timeout = if timeout < 0 {
                    SHUTDOWN_FALLBACK_MS
                } else {
                    timeout.min(SHUTDOWN_FALLBACK_MS)
                };
            }
            // SAFETY: `fds` is a live, exclusively borrowed buffer for the
            // whole call, its length is exact, and none of the file
            // descriptors are closed while poll borrows them.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("wait for bar X11 events");
            }
            if ready == 0 {
                return Ok(Vec::new());
            }

            let x11_errors = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
            if fds[0].revents & x11_errors != 0 {
                anyhow::bail!("X11 connection failed while waiting for bar events");
            }
            if fds[1].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                anyhow::bail!("bar shutdown wakeup failed while waiting");
            }
            if fds[1].revents & libc::POLLHUP != 0 {
                *self
                    .running
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
                return Ok(Vec::new());
            }
            if fds[1].revents & libc::POLLIN != 0
                && let Some(wakeup) = wakeup
            {
                Self::drain_wakeup(wakeup)?;
            }
            let mut ready_modules = Vec::new();
            for (slot, &module_index) in module_fds.iter().enumerate() {
                let revents = fds[slot + 2].revents;
                if revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
                    ready_modules.push(module_index);
                }
            }
            return Ok(ready_modules);
        }
    }

    /// Convert a deadline to poll's millisecond timeout without truncating a
    /// positive sub-millisecond remainder to a busy zero-timeout wait.
    #[cfg(unix)]
    fn poll_timeout(deadline: Option<Instant>) -> libc::c_int {
        let Some(deadline) = deadline else {
            return -1;
        };
        Self::duration_to_poll_timeout(deadline.saturating_duration_since(Instant::now()))
    }

    #[cfg(unix)]
    fn duration_to_poll_timeout(remaining: Duration) -> libc::c_int {
        if remaining.is_zero() {
            return 0;
        }
        let millis = remaining.as_nanos().saturating_add(999_999) / 1_000_000;
        millis.min(libc::c_int::MAX as u128) as libc::c_int
    }

    #[cfg(unix)]
    fn drain_wakeup(wakeup: &UnixStream) -> Result<()> {
        let mut reader = wakeup;
        let mut buffer = [0_u8; 64];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).context("drain bar shutdown wakeup"),
            }
        }
    }

    /// X11 file-descriptor waiting is Unix-specific. Keep the old small sleep
    /// only as a fallback on unsupported platforms.
    #[cfg(not(unix))]
    fn wait_for_update_fallback(&self, deadline: Option<Instant>) {
        const FALLBACK_SHUTDOWN_CHECK: Duration = Duration::from_millis(10);
        let mut sleep_for = deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(FALLBACK_SHUTDOWN_CHECK);
        if self.shutdown_signal.is_some() {
            sleep_for = sleep_for.min(FALLBACK_SHUTDOWN_CHECK);
        }
        thread::sleep(sleep_for);
    }

    /// Refresh one named module immediately.
    ///
    /// Returns whether that module exists and produced a changed output.
    fn update_named_module(&mut self, name: &str) -> Result<bool> {
        let Some(index) = self.modules.iter().position(|module| module.name() == name) else {
            return Ok(false);
        };
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };
        let module = &mut self.modules[index];
        let module_name = module.name().to_string();
        let output = match module.update(&ctx) {
            Ok(output) => output,
            Err(e) => {
                tracing::warn!("Module {module_name} update failed: {e}");
                ModuleOutput {
                    text: format!("⚠ {module_name}"),
                    ..Default::default()
                }
            }
        };
        Ok(Self::store_module_output(
            &mut self.module_outputs,
            module_name,
            output,
        ))
    }

    /// Signal the bar to stop running.
    pub fn stop(&self) {
        *self.running.lock().unwrap() = false;
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        // Clean up: release any active pointer grab first, then remove struts
        // and destroy the bar window. This also covers an error/connection
        // abort where `run` returned before its normal cleanup path.
        self.abort_drag();
        let _ = self.strut_manager.remove();
        let _ = (*self.conn).destroy_window(self.window);
        let _ = (*self.conn).flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_module_output_does_not_request_a_render() {
        let mut outputs = HashMap::new();
        let output = ModuleOutput {
            text: "42%".to_string(),
            ..ModuleOutput::default()
        };
        assert!(Bar::store_module_output(
            &mut outputs,
            "battery".to_string(),
            output.clone()
        ));
        assert!(!Bar::store_module_output(
            &mut outputs,
            "battery".to_string(),
            output.clone()
        ));

        let changed = ModuleOutput {
            urgent: true,
            ..output
        };
        assert!(Bar::store_module_output(
            &mut outputs,
            "battery".to_string(),
            changed
        ));
    }

    #[cfg(unix)]
    #[test]
    fn poll_timeout_does_not_truncate_positive_durations_to_zero() {
        assert_eq!(Bar::duration_to_poll_timeout(Duration::ZERO), 0);
        assert_eq!(Bar::duration_to_poll_timeout(Duration::from_nanos(1)), 1);
        assert_eq!(Bar::poll_timeout(None), -1);
    }

    #[test]
    fn bar_geometry_rejects_oversized_height() {
        let err = BarGeometry::new("top", 1920, 1080, MAX_BAR_HEIGHT + 1).unwrap_err();
        assert!(err.to_string().contains("bar height"));
    }

    #[test]
    fn bar_geometry_caps_height_to_the_screen() {
        let geometry = BarGeometry::new("bottom", 1920, 200, 1024).unwrap();
        assert_eq!(geometry.width, 1920);
        assert_eq!(geometry.height, 200);
        assert_eq!(geometry.y, 0);
    }

    #[test]
    fn bottom_bar_geometry_uses_screen_coordinates() {
        let geometry = BarGeometry::new("bottom", 1920, 1080, 28).unwrap();
        assert_eq!(geometry.x, 0);
        assert_eq!(geometry.y, 1052);
        assert_eq!(geometry.height, 28);
    }

    #[test]
    fn left_bar_geometry_uses_screen_coordinates() {
        let geometry = BarGeometry::new("left", 1920, 1080, 28).unwrap();
        assert_eq!(geometry.x, 0);
        assert_eq!(geometry.y, 0);
        assert_eq!(geometry.width, 28);
        assert_eq!(geometry.height, 1080);
    }

    #[test]
    fn right_bar_geometry_uses_screen_coordinates() {
        let geometry = BarGeometry::new("right", 1920, 1080, 28).unwrap();
        assert_eq!(geometry.x, 1892);
        assert_eq!(geometry.y, 0);
        assert_eq!(geometry.width, 28);
        assert_eq!(geometry.height, 1080);
    }

    #[test]
    fn unsupported_bar_position_is_rejected() {
        let err = BarGeometry::new("center", 1920, 1080, 28).unwrap_err();
        assert!(err.to_string().contains("unsupported bar position"));
    }

    #[test]
    fn top_bar_occupies_only_the_top_strip_not_the_whole_screen() {
        // A top bar must cover the full width but only its configured height
        // at the top edge — never the entire screen, which would shadow the
        // desktop and could be mistaken for a pointer confinement.
        let geometry = BarGeometry::new("top", 1920, 1080, 28).unwrap();
        assert_eq!(geometry.x, 0);
        assert_eq!(geometry.y, 0);
        assert_eq!(geometry.width, 1920);
        assert_eq!(geometry.height, 28);
        assert!(
            geometry.height < 1080,
            "bar must not cover the full screen height"
        );
    }

    #[test]
    fn bar_geometry_never_covers_the_full_screen() {
        for position in ["top", "bottom", "left", "right"] {
            let geometry = BarGeometry::new(position, 1920, 1080, 28).unwrap();
            let area = u32::from(geometry.width) * u32::from(geometry.height);
            let screen = 1920u32 * 1080;
            // The bar is a thin strip, never a full-screen overlay.
            assert!(
                area < screen,
                "position {position}: bar area {area} must be smaller than the screen {screen}"
            );
        }
    }
}
