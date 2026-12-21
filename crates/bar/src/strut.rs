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
    /// Optional manual override of the strut edges, used while the bar is
    /// being dragged to a new position. When `None` the strut is derived from
    /// [`position`].
    manual_strut: Option<(u32, u32, u32, u32)>,
}

impl StrutManager {
    /// Create a new strut manager.
    pub fn new(conn: Arc<RustConnection>, window: Window, position: String, height: u32) -> Self {
        Self {
            conn,
            window,
            position,
            height,
            manual_strut: None,
        }
    }

    /// Update the effective bar height used for the next strut update.
    pub fn set_height(&mut self, height: u32) {
        self.height = height;
    }

    /// Override the strut edges directly (left, right, top, bottom in pixels).
    /// Call [`clear_manual_strut`] to return to position-derived struts.
    pub fn set_manual_strut(&mut self, left: u32, right: u32, top: u32, bottom: u32) {
        self.manual_strut = Some((left, right, top, bottom));
    }

    /// Clear the manual strut override so the position-derived strut applies
    /// again.
    pub fn clear_manual_strut(&mut self) {
        self.manual_strut = None;
    }

    /// Apply struts to reserve screen space.
    ///
    /// `screen_width` and `screen_height` are the live root-window dimensions.
    /// The dimensions stored in the X11 connection setup are immutable and
    /// become stale after a RandR resolution change.
    pub fn apply(&self, screen_width: u32, screen_height: u32) -> Result<()> {
        // Calculate strut values
        let bar_width = self.height;
        let (left, right, top, bottom) =
            self.manual_strut.unwrap_or(match self.position.as_str() {
                "top" => (0, 0, self.height, 0),
                "bottom" => (0, 0, 0, self.height),
                "left" => (self.height, 0, 0, 0),
                "right" => (0, self.height, 0, 0),
                _ => (0, 0, self.height, 0),
            });

        // Partial struts describe the exact screen area reserved on each edge.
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
            "top" => (0, 0, 0, 0, 0, screen_width, 0, screen_width),
            "bottom" => (0, 0, 0, 0, 0, screen_width, 0, screen_width),
            "left" => (0, screen_height, 0, 0, 0, bar_width, 0, bar_width),
            "right" => (
                0,
                0,
                0,
                screen_height,
                screen_width.saturating_sub(bar_width),
                screen_width,
                screen_width.saturating_sub(bar_width),
                screen_width,
            ),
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
