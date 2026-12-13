//! Strut management for reserving screen space for the bar.

use anyhow::Result;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;

/// Manages `_NET_WM_STRUT` and `_NET_WM_STRUT_PARTIAL` for the bar window.
pub struct StrutManager {
    conn: Arc<RustConnection>,
    window: Window,
    position: String,
    height: u32,
}

impl StrutManager {
    /// Create a new strut manager.
    pub fn new(conn: Arc<RustConnection>, window: Window, position: String, height: u32) -> Self {
        Self {
            conn,
            window,
            position,
            height,
        }
    }

    /// Update the effective bar height used for the next strut update.
    pub fn set_height(&mut self, height: u32) {
        self.height = height;
    }

    /// Apply struts to reserve screen space.
    ///
    /// `screen_width` is the live root-window width. The dimensions stored in
    /// the X11 connection setup are immutable and become stale after a RandR
    /// resolution change.
    pub fn apply(&self, screen_width: u32) -> Result<()> {
        // Calculate strut values
        let (left, right, top, bottom) = match self.position.as_str() {
            "top" => (0, 0, self.height, 0),
            "bottom" => (0, 0, 0, self.height),
            _ => (0, 0, self.height, 0),
        };

        // Partial struts: for top/bottom, span the full width
        let (
            left_start_y,
            left_end_y,
            right_start_y,
            right_end_y,
            top_start_x,
            top_end_x,
            bottom_start_x,
            bottom_end_x,
        ) = match self.position.as_str() {
            "top" | "bottom" => (0, 0, 0, 0, 0, screen_width, 0, screen_width),
            _ => (0, 0, 0, 0, 0, screen_width, 0, screen_width),
        };

        // Set _NET_WM_STRUT (4 values: left, right, top, bottom)
        let net_wm_strut = self
            .conn
            .intern_atom(false, b"_NET_WM_STRUT")?
            .reply()?
            .atom;
        if net_wm_strut != 0 {
            let strut_data = [left, right, top, bottom];
            let data: Vec<u8> = strut_data.iter().flat_map(|v| v.to_ne_bytes()).collect();
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    self.window,
                    net_wm_strut,
                    AtomEnum::CARDINAL,
                    32,
                    4,
                    &data,
                )?
                .check()?;
        }

        // Set _NET_WM_STRUT_PARTIAL (12 values)
        let net_wm_strut_partial = self
            .conn
            .intern_atom(false, b"_NET_WM_STRUT_PARTIAL")?
            .reply()?
            .atom;
        if net_wm_strut_partial != 0 {
            let strut_data = [
                left,
                right,
                top,
                bottom,
                left_start_y,
                left_end_y,
                right_start_y,
                right_end_y,
                top_start_x,
                top_end_x,
                bottom_start_x,
                bottom_end_x,
            ];
            let data: Vec<u8> = strut_data.iter().flat_map(|v| v.to_ne_bytes()).collect();
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    self.window,
                    net_wm_strut_partial,
                    AtomEnum::CARDINAL,
                    32,
                    12,
                    &data,
                )?
                .check()?;
        }

        // Also set _NET_WM_WINDOW_TYPE_DOCK on the window (already done in Bar::new)
        // But we can also set _NET_WM_DESKTOP to 0xFFFFFFFF (all desktops)
        let net_wm_desktop = self
            .conn
            .intern_atom(false, b"_NET_WM_DESKTOP")?
            .reply()?
            .atom;
        if net_wm_desktop != 0 {
            let all_desktops: u32 = 0xFFFFFFFF;
            let data = all_desktops.to_ne_bytes();
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    self.window,
                    net_wm_desktop,
                    AtomEnum::CARDINAL,
                    32,
                    1,
                    &data,
                )?
                .check()?;
        }

        self.conn.flush()?;
        Ok(())
    }

    /// Remove struts (cleanup on bar exit).
    pub fn remove(&self) -> Result<()> {
        // Clear _NET_WM_STRUT
        let net_wm_strut = self
            .conn
            .intern_atom(false, b"_NET_WM_STRUT")?
            .reply()?
            .atom;
        if net_wm_strut != 0 {
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    self.window,
                    net_wm_strut,
                    AtomEnum::CARDINAL,
                    32,
                    0,
                    &[],
                )?
                .check()?;
        }

        // Clear _NET_WM_STRUT_PARTIAL
        let net_wm_strut_partial = self
            .conn
            .intern_atom(false, b"_NET_WM_STRUT_PARTIAL")?
            .reply()?
            .atom;
        if net_wm_strut_partial != 0 {
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    self.window,
                    net_wm_strut_partial,
                    AtomEnum::CARDINAL,
                    32,
                    0,
                    &[],
                )?
                .check()?;
        }

        self.conn.flush()?;
        Ok(())
    }
}
