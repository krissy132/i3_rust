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

pub mod config;
mod font;
pub mod modules;
pub mod render;
pub mod strut;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use i3neu_wm_core::Rect;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as RandrConnectionExt, NotifyMask};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt, CreateWindowAux, EventMask, Gravity, PropMode, Property, StackMode, Window,
    WindowClass,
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

        let height = configured_height.min(u32::from(screen_height));
        let y = match position {
            "top" => 0i32,
            "bottom" => i32::from(screen_height) - height as i32,
            other => anyhow::bail!("unsupported bar position: {other}"),
        };
        let x = 0i16;
        let y = i16::try_from(y).context("bar y coordinate does not fit into X11")?;
        let height = u16::try_from(height).context("bar height does not fit into X11")?;

        Ok(Self {
            x,
            y,
            width: screen_width,
            height,
        })
    }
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
    /// Root property atom for EWMH's current workspace number.
    current_desktop_atom: u32,
    running: Arc<Mutex<bool>>,
    shutdown_signal: Option<Arc<std::sync::atomic::AtomicBool>>,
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

        // Create the bar window
        let window = conn.generate_id().context("generate window id")?;

        // The setup dimensions describe the server's initial screen and do not
        // change after RandR resizes it. Query the live root geometry instead.
        let (screen_width, screen_height) = Self::root_size(&conn, root)?;
        let geometry =
            BarGeometry::new(&config.position, screen_width, screen_height, config.height)?;

        // Create window as override-redirect dock
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY)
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
        strut_manager.apply(u32::from(geometry.width))?;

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

        // Initialize modules and their module-specific refresh deadlines.
        let modules = Self::create_modules(&config);
        let now = Instant::now();
        let module_next_updates = modules
            .iter()
            .filter_map(|module| {
                module
                    .refresh_interval()
                    .map(|interval| (module.name().to_string(), now + interval))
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
            current_desktop_atom,
            running: Arc::new(Mutex::new(true)),
            shutdown_signal,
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
        self.strut_manager.apply(u32::from(self.geometry.width))?;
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
                _ => {
                    tracing::warn!("Unknown module: {}", module_config.name);
                }
            }
        }
        modules
    }

    /// Map the bar window and start the event loop.
    pub fn run(mut self) -> Result<()> {
        // Map the window
        self.conn.map_window(self.window)?.check()?;
        self.conn.flush()?;

        // Initial render
        self.update_modules()?;
        self.renderer.render(&self.module_outputs)?;
        self.conn.flush()?;

        // Event loop
        let mut last_update = Instant::now();
        let update_interval = Duration::from_millis(self.config.update_interval_ms);

        loop {
            // Check if we should stop (internal flag or external shutdown signal)
            if !*self.running.lock().unwrap() {
                break;
            }
            if let Some(signal) = &self.shutdown_signal {
                if signal.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
            }

            // Process X11 events
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                self.handle_event(&event)?;
            }

            // Update modules that follow the bar's global cadence. Modules
            // with a dedicated cadence are handled independently below.
            if last_update.elapsed() >= update_interval {
                self.update_global_modules()?;
                self.renderer.render(&self.module_outputs)?;
                self.conn.flush()?;
                last_update = Instant::now();
            }

            // Update modules with a dedicated cadence, such as the battery's
            // sub-250-ms charge/charging-state check.
            if self.update_scheduled_modules()? {
                self.renderer.render(&self.module_outputs)?;
                self.conn.flush()?;
            }

            // Small sleep to avoid a busy loop. When a module-specific
            // deadline is closer, sleep only until that deadline so scheduler
            // jitter does not consume the battery detection margin.
            self.sleep_until_next_update();
        }

        Ok(())
    }

    /// Handle X11 events.
    fn handle_event(&mut self, event: &x11rb::protocol::Event) -> Result<()> {
        use x11rb::protocol::Event;
        match event {
            Event::Expose(ev) => {
                if ev.window == self.window {
                    self.renderer.render(&self.module_outputs)?;
                    self.conn.flush()?;
                }
            }
            Event::ConfigureNotify(ev) => {
                if ev.window == self.window {
                    // Window was resized/moved, re-render
                    self.renderer.handle_configure(ev)?;
                    self.renderer.render(&self.module_outputs)?;
                    self.conn.flush()?;
                }
            }
            Event::ClientMessage(ev) => {
                // Handle workspace switch clicks, etc.
                if ev.window == self.window && ev.format == 32 {
                    // Could handle button clicks on modules here
                }
            }
            Event::PropertyNotify(ev)
                if ev.window == self.root
                    && ev.atom == self.current_desktop_atom
                    && ev.state == Property::NEW_VALUE =>
            {
                // The WM changed the active workspace. Refresh only the
                // workspace module immediately; independently scheduled
                // modules keep their own cadence.
                if self.update_named_module("workspaces")? {
                    self.renderer.render(&self.module_outputs)?;
                    self.conn.flush()?;
                }
            }
            Event::RandrScreenChangeNotify(ev) if ev.root == self.root => {
                self.refresh_geometry()?;
                self.update_modules()?;
                self.renderer.render(&self.module_outputs)?;
                self.conn.flush()?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Update all modules and collect their outputs.
    fn update_modules(&mut self) -> Result<()> {
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };

        for module in &mut self.modules {
            match module.update(&ctx) {
                Ok(output) => {
                    self.module_outputs
                        .insert(module.name().to_string(), output);
                }
                Err(e) => {
                    tracing::warn!("Module {} update failed: {}", module.name(), e);
                    // Keep previous output or show error
                    self.module_outputs.insert(
                        module.name().to_string(),
                        ModuleOutput {
                            text: format!("⚠ {}", module.name()),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        Ok(())
    }

    /// Update modules that follow the bar's global refresh cadence.
    ///
    /// Modules with a dedicated cadence are deliberately skipped here; they
    /// are refreshed by [`Self::update_scheduled_modules`].
    fn update_global_modules(&mut self) -> Result<()> {
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };

        for module in &mut self.modules {
            if module.refresh_interval().is_some() {
                continue;
            }
            match module.update(&ctx) {
                Ok(output) => {
                    self.module_outputs
                        .insert(module.name().to_string(), output);
                }
                Err(e) => {
                    tracing::warn!("Module {} update failed: {}", module.name(), e);
                    self.module_outputs.insert(
                        module.name().to_string(),
                        ModuleOutput {
                            text: format!("⚠ {}", module.name()),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        Ok(())
    }

    /// Refresh modules that have their own cadence.
    ///
    /// Returns whether at least one module was refreshed.
    fn update_scheduled_modules(&mut self) -> Result<bool> {
        let ctx = ModuleContext {
            conn: &self.conn,
            root: self.root,
            screen_num: self.screen_num,
        };
        let now = Instant::now();
        let mut updated = false;

        for module in &mut self.modules {
            let Some(interval) = module.refresh_interval() else {
                continue;
            };
            let name = module.name().to_string();
            let deadline = self.module_next_updates.get(&name).copied().unwrap_or(now);
            if now < deadline {
                continue;
            }

            match module.update(&ctx) {
                Ok(output) => {
                    self.module_outputs.insert(name.clone(), output);
                }
                Err(e) => {
                    tracing::warn!("Module {name} update failed: {e}");
                    self.module_outputs.insert(
                        name.clone(),
                        ModuleOutput {
                            text: format!("⚠ {name}"),
                            ..Default::default()
                        },
                    );
                }
            }

            // Anchor the next deadline to the previous one instead of the
            // completion time. Update and render latency therefore does not
            // accumulate and shorten the effective polling period. If one
            // update overran a whole interval, fall back to a fresh deadline;
            // no scheduler can preserve a missed cadence in that case.
            let finished = Instant::now();
            let anchored = deadline.checked_add(interval);
            let next = match anchored {
                Some(next) if next > finished => next,
                _ => finished.checked_add(interval).unwrap_or(finished),
            };
            self.module_next_updates.insert(name, next);
            updated = true;
        }

        Ok(updated)
    }

    /// Sleep until the next module deadline, capped at the normal poll delay.
    fn sleep_until_next_update(&self) {
        const MAX_SLEEP: Duration = Duration::from_millis(10);

        let now = Instant::now();
        let until_deadline = self
            .module_next_updates
            .values()
            .filter(|deadline| **deadline > now)
            .map(|deadline| deadline.saturating_duration_since(now))
            .min();
        let sleep_for = until_deadline
            .unwrap_or(MAX_SLEEP)
            .min(MAX_SLEEP)
            .max(Duration::from_millis(1));
        thread::sleep(sleep_for);
    }

    /// Refresh one named module immediately.
    ///
    /// Returns whether a module with that name exists.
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
        match module.update(&ctx) {
            Ok(output) => {
                self.module_outputs.insert(module_name, output);
            }
            Err(e) => {
                tracing::warn!("Module {module_name} update failed: {e}");
                self.module_outputs.insert(
                    module_name.clone(),
                    ModuleOutput {
                        text: format!("⚠ {module_name}"),
                        ..Default::default()
                    },
                );
            }
        }
        Ok(true)
    }

    /// Signal the bar to stop running.
    pub fn stop(&self) {
        *self.running.lock().unwrap() = false;
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        // Clean up: remove struts, destroy window
        let _ = self.strut_manager.remove();
        let _ = (*self.conn).destroy_window(self.window);
        let _ = (*self.conn).flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
