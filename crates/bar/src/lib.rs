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
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent, ConnectionExt,
    CreateWindowAux, EventMask, Gravity, PropMode, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

pub use crate::config::BarConfig;
use crate::modules::{Module, ModuleContext, ModuleOutput};
use crate::render::BarRenderer;
use crate::strut::StrutManager;

/// The main status bar struct.
pub struct Bar {
    conn: Arc<RustConnection>,
    screen_num: usize,
    root: Window,
    config: BarConfig,
    window: Window,
    renderer: BarRenderer,
    strut_manager: StrutManager,
    modules: Vec<Box<dyn Module>>,
    module_outputs: HashMap<String, ModuleOutput>,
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

        // Create the bar window
        let window = conn.generate_id().context("generate window id")?;

        // Calculate initial geometry
        let screen_width = screen.width_in_pixels;
        let screen_height = screen.height_in_pixels as i16;
        let bar_height = config.height as u16;
        let (x, y, width) = match config.position.as_str() {
            "top" => (0i16, 0i16, screen_width),
            "bottom" => (0i16, screen_height - bar_height as i16, screen_width),
            _ => (0i16, 0i16, screen_width),
        };

        // Create window as override-redirect dock
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY)
            .background_pixel(0); // Will be set by renderer

        conn.create_window(
            depth,
            window,
            root,
            x,
            y,
            width,
            bar_height,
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
            root,
            config.position.clone(),
            u32::from(bar_height),
        );
        strut_manager.apply()?;

        // Create renderer with initial geometry (window is created with known size)
        let initial_width = screen_width as u32;
        let initial_height = config.height;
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

        // Initialize modules
        let modules = Self::create_modules(&config);

        Ok(Self {
            conn,
            screen_num,
            root,
            config,
            window,
            renderer,
            strut_manager,
            modules,
            module_outputs: HashMap::new(),
            running: Arc::new(Mutex::new(true)),
            shutdown_signal,
        })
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

            // Update modules periodically
            if last_update.elapsed() >= update_interval {
                self.update_modules()?;
                self.renderer.render(&self.module_outputs)?;
                self.conn.flush()?;
                last_update = Instant::now();
            }

            // Small sleep to avoid busy loop
            thread::sleep(Duration::from_millis(10));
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
