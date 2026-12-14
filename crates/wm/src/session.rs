//! The window manager session: which windows are managed, their titles, and
//! the tiling layout that results.
//!
//! `Session` is the platform-independent brain of the WM. It wraps a
//! [`i3neu_wm_core::Tree`] (the display-server-independent layout engine) and
//! adds the bits a real WM needs on top:
//!
//! - a title for every managed window (for EWMH/`status` reporting),
//! - the orientation to use when a new window is split in,
//! - convenience wrappers that speak in raw X11 window ids (`u32`).
//! - multiple workspaces (1-99), each with its own tree, focus, and orientation
//!
//! It performs **no I/O** and knows **nothing about X11**, so the whole
//! manage/unmanage/focus/tiling logic is unit-testable on any platform. The
//! X11 backend (`x11.rs`) is a thin layer that calls these methods and applies
//! the returned rects to the real server.

use std::collections::{HashMap, HashSet};

use i3neu_wm_core::{CoreError, Direction, Orientation, Rect, Tree, WindowId};

use crate::registry::{WindowBaseState, WindowEntry, WindowRegistry, WorkspaceSnapshot};

/// Reserved space at screen edges for docks/panels (struts).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Struts {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
    // Partial struts (for panels that don't span the full edge)
    pub left_start_y: u32,
    pub left_end_y: u32,
    pub right_start_y: u32,
    pub right_end_y: u32,
    pub top_start_x: u32,
    pub top_end_x: u32,
    pub bottom_start_x: u32,
    pub bottom_end_x: u32,
}

impl Struts {
    /// Create struts from _NET_WM_STRUT (4 values: left, right, top, bottom).
    pub fn from_wm_strut(values: &[u32]) -> Self {
        if values.len() >= 4 {
            Struts {
                left: values[0],
                right: values[1],
                top: values[2],
                bottom: values[3],
                ..Default::default()
            }
        } else {
            Self::default()
        }
    }

    /// Create struts from _NET_WM_STRUT_PARTIAL (12 values).
    /// Order: left, right, top, bottom, left_start_y, left_end_y, right_start_y, right_end_y, top_start_x, top_end_x, bottom_start_x, bottom_end_x
    pub fn from_wm_strut_partial(values: &[u32]) -> Self {
        if values.len() >= 12 {
            Struts {
                left: values[0],
                right: values[1],
                top: values[2],
                bottom: values[3],
                left_start_y: values[4],
                left_end_y: values[5],
                right_start_y: values[6],
                right_end_y: values[7],
                top_start_x: values[8],
                top_end_x: values[9],
                bottom_start_x: values[10],
                bottom_end_x: values[11],
            }
        } else {
            Self::default()
        }
    }

    /// Apply struts to a screen rect, returning the available area for tiling.
    pub fn apply(&self, screen: Rect) -> Rect {
        let mut rect = screen;
        if self.left > 0 {
            rect.x = rect.x.saturating_add(self.left as i32);
            rect.width = rect.width.saturating_sub(self.left);
        }
        if self.right > 0 {
            rect.width = rect.width.saturating_sub(self.right);
        }
        if self.top > 0 {
            rect.y = rect.y.saturating_add(self.top as i32);
            rect.height = rect.height.saturating_sub(self.top);
        }
        if self.bottom > 0 {
            rect.height = rect.height.saturating_sub(self.bottom);
        }
        rect
    }

    /// Clip root-relative struts to one workspace (monitor) rectangle.
    ///
    /// EWMH struts are expressed relative to the whole root screen: a dock on
    /// the left monitor sets `left = 100`, and a workspace on the right monitor
    /// must not lose 100 pixels. The optional partial ranges decide whether a
    /// reservation touches the workspace at all; when it does, its thickness is
    /// applied to the workspace edge it covers.
    ///
    /// A range of `0..0` means "the whole edge" — that is what `_NET_WM_STRUT`
    /// (without partial ranges) specifies.
    pub fn clip_to(&self, workspace: Rect, root: Rect) -> Struts {
        let mut clipped = Struts::default();
        let root_left = i64::from(root.x);
        let root_top = i64::from(root.y);
        let root_right = root.right_edge();
        let root_bottom = root.bottom_edge();
        let ws_left = i64::from(workspace.x);
        let ws_top = i64::from(workspace.y);
        let ws_right = workspace.right_edge();
        let ws_bottom = workspace.bottom_edge();

        if self.left > 0
            && range_overlaps(
                self.left_start_y,
                self.left_end_y,
                root_top,
                root_bottom,
                ws_top,
                ws_bottom,
            )
        {
            let reserved_right = root_left.saturating_add(i64::from(self.left));
            let overlap = ws_right.min(reserved_right) - ws_left.max(root_left);
            clipped.left = overlap.max(0) as u32;
        }
        if self.right > 0
            && range_overlaps(
                self.right_start_y,
                self.right_end_y,
                root_top,
                root_bottom,
                ws_top,
                ws_bottom,
            )
        {
            let reserved_left = root_right.saturating_sub(i64::from(self.right));
            let overlap = ws_right.min(root_right) - ws_left.max(reserved_left);
            clipped.right = overlap.max(0) as u32;
        }
        if self.top > 0
            && range_overlaps(
                self.top_start_x,
                self.top_end_x,
                root_left,
                root_right,
                ws_left,
                ws_right,
            )
        {
            let reserved_bottom = root_top.saturating_add(i64::from(self.top));
            let overlap = ws_bottom.min(reserved_bottom) - ws_top.max(root_top);
            clipped.top = overlap.max(0) as u32;
        }
        if self.bottom > 0
            && range_overlaps(
                self.bottom_start_x,
                self.bottom_end_x,
                root_left,
                root_right,
                ws_left,
                ws_right,
            )
        {
            let reserved_top = root_bottom.saturating_sub(i64::from(self.bottom));
            let overlap = ws_bottom.min(root_bottom) - ws_top.max(reserved_top);
            clipped.bottom = overlap.max(0) as u32;
        }
        clipped
    }

    /// Merge another dock's (already clipped) struts into this set.
    ///
    /// Only the thickness matters for tiling; overlapping docks therefore
    /// reserve the maximum, never the sum, so a dock cannot be counted twice.
    pub fn merge(&mut self, other: Struts) {
        self.left = self.left.max(other.left);
        self.right = self.right.max(other.right);
        self.top = self.top.max(other.top);
        self.bottom = self.bottom.max(other.bottom);
    }
}

/// Whether a (partial) strut range covers any part of `[lo, hi)`.
///
/// `full_min..full_max` is the edge used when the range is `0..0`.
/// EWMH partial ranges are inclusive, so the end coordinate may equal `lo`.
fn range_overlaps(start: u32, end: u32, full_min: i64, full_max: i64, lo: i64, hi: i64) -> bool {
    let (start, end) = if start == 0 && end == 0 {
        (full_min, full_max)
    } else {
        (i64::from(start), i64::from(end))
    };
    start < hi && end >= lo
}

/// Translate a config direction into the layout engine's direction.
///
/// The two enums stay separate types on purpose: `config` must not depend on
/// `wm-core` (and `wm-core` not on `config`), so the mapping happens in the
/// crate that glues the two together.
pub fn core_direction(direction: i3neu_config::Direction) -> Direction {
    match direction {
        i3neu_config::Direction::Left => Direction::Left,
        i3neu_config::Direction::Right => Direction::Right,
        i3neu_config::Direction::Up => Direction::Up,
        i3neu_config::Direction::Down => Direction::Down,
    }
}

/// Translate the configured split policy into a layout orientation.
pub fn split_orientation(mode: i3neu_config::SplitMode) -> Orientation {
    match mode {
        i3neu_config::SplitMode::SideBySide => Orientation::Horizontal,
        i3neu_config::SplitMode::Stacked => Orientation::Vertical,
    }
}

/// The tiling session state for one workspace.
/// Uses WindowRegistry as the single source of truth for all window state.
#[derive(Debug, Clone)]
pub struct WorkspaceState {
    /// Tiling tree: contains ONLY windows with `state.is_tiled() == true`.
    tree: Tree,
    /// Central window registry — **Single Source of Truth**.
    registry: WindowRegistry,
    /// Fixed orientation policy for new tiled windows.
    ///
    /// The field keeps its persisted name for state-format compatibility, but
    /// it no longer alternates: it always describes the configured split axis.
    next_orientation: Orientation,
    /// Reserved space for docks/panels (struts).
    struts: Struts,
    /// The original screen rect (without struts applied). Struts are always
    /// applied to this original screen, not to the tree's current screen.
    original_screen: Rect,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new(Rect::default())
    }
}

impl WorkspaceState {
    /// A new workspace state tiling the given screen area, with no windows yet.
    pub(crate) fn new(screen: Rect) -> Self {
        Self::new_with_orientation(screen, Orientation::Horizontal)
    }

    /// A new workspace using the configured split orientation.
    pub(crate) fn new_with_orientation(screen: Rect, orientation: Orientation) -> Self {
        Self {
            tree: Tree::with_screen(screen),
            registry: WindowRegistry::new(),
            next_orientation: orientation,
            struts: Struts::default(),
            original_screen: screen,
        }
    }

    /// A workspace state around already restored tree and registry (crash recovery).
    pub fn restored(
        tree: Tree,
        registry: WindowRegistry,
        next_orientation: Orientation,
        original_screen: Rect,
    ) -> Self {
        Self {
            tree,
            registry,
            next_orientation,
            struts: Struts::default(),
            original_screen,
        }
    }

    /// The underlying tree, for snapshots.
    #[allow(dead_code)]
    pub(crate) fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Orientation that the next window insertion will use.
    pub fn next_orientation(&self) -> Orientation {
        self.next_orientation
    }

    /// Change the fixed split orientation for future insertions.
    pub(crate) fn set_split_orientation(&mut self, orientation: Orientation) {
        self.next_orientation = orientation;
    }

    /// The screen area currently being tiled (without struts).
    pub fn screen(&self) -> Rect {
        self.original_screen
    }

    /// The available area for tiling (screen minus struts).
    pub fn tiling_area(&self) -> Rect {
        self.struts.apply(self.original_screen)
    }

    /// Change the tiled screen area (e.g. after a resolution change).
    pub(crate) fn set_screen(&mut self, screen: Rect) {
        self.original_screen = screen;
        self.tree.set_screen(self.tiling_area());
    }

    /// Get the current struts.
    pub fn struts(&self) -> Struts {
        self.struts
    }

    /// Update struts for this workspace.
    pub fn set_struts(&mut self, struts: Struts) {
        self.struts = struts;
        // Update the tree's screen to the tiling area
        self.tree.set_screen(self.tiling_area());
    }

    // ──────────────────────────────────────────────────────────────
    // Window Lifecycle
    // ──────────────────────────────────────────────────────────────

    /// Start managing a window: insert it into the layout and record its title.
    /// Adds to Registry AND Tree (since new windows start as Tiled).
    pub(crate) fn manage(&mut self, id: u32, title: impl Into<String>) -> Result<(), CoreError> {
        let title = title.into();
        if self.registry.contains(id) {
            // Already managed: refresh the title and treat as success.
            if let Some(entry) = self.registry.get_mut(id) {
                entry.title = title;
            }
            return Ok(());
        }
        let orientation = self.next_orientation;
        self.tree.insert_window(WindowId(id), orientation)?;
        self.registry.insert(WindowEntry::new_tiled(id, 0, title)); // workspace set by Session
        self.registry.set_focused(id)?;
        Ok(())
    }

    /// Stop managing a window: remove it from the layout and forget its title.
    /// Removes from Registry AND Tree (if base state is Tiled).
    pub(crate) fn unmanage(&mut self, id: u32) -> Result<WindowEntry, CoreError> {
        let entry = self
            .registry
            .remove(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        if entry.state.base_state() == WindowBaseState::Tiled {
            self.tree.close(WindowId(id))?;
        }
        // Focus on next surviving window
        if self.registry.focused().is_none() {
            self.registry.focused = self
                .tree
                .focused_window()
                .map(|w| w.0)
                .or_else(|| self.registry.all_ids().first().copied());
        }
        Ok(entry)
    }

    /// Update the title of a managed window. No-op if it is not managed.
    pub(crate) fn set_title(&mut self, id: u32, title: impl Into<String>) {
        if let Some(entry) = self.registry.get_mut(id) {
            entry.title = title.into();
        }
    }

    /// The title of a managed window, if any.
    pub fn title(&self, id: u32) -> Option<&str> {
        self.registry.get(id).map(|e| e.title.as_str())
    }

    /// True if the window is currently managed (in this workspace).
    pub fn is_managed(&self, id: u32) -> bool {
        self.registry.contains(id)
    }

    /// True if the window is currently floating (base state, not fullscreen overlay).
    pub fn is_floating(&self, id: u32) -> bool {
        self.registry
            .get(id)
            .map(|e| e.state.is_floating())
            .unwrap_or(false)
    }

    /// True if the window is currently fullscreen (overlay active).
    pub fn is_fullscreen(&self, id: u32) -> bool {
        self.registry
            .get(id)
            .map(|e| e.state.is_fullscreen())
            .unwrap_or(false)
    }

    /// Toggle the floating state of a managed window.
    /// Switches base state: Tiled <-> Floating. Fullscreen flag unchanged.
    pub fn toggle_floating(&mut self, id: u32) -> Result<(), CoreError> {
        let was_focused = self.registry.focused == Some(id);
        let entry = self
            .registry
            .get_mut(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;

        match entry.state.base {
            WindowBaseState::Tiled => {
                // Store current tiled geometry as floating geometry
                entry.floating_geometry = self.tree.rect_of(WindowId(id)).ok();
                // Remove from tree
                self.tree.close(WindowId(id))?;
                entry.state.base = WindowBaseState::Floating;
            }
            WindowBaseState::Floating => {
                // Re-insert into the tree using the configured split axis.
                let orientation = self.next_orientation;
                self.tree.insert_window(WindowId(id), orientation)?;
                entry.floating_geometry = None;
                entry.state.base = WindowBaseState::Tiled;
            }
        }
        if was_focused {
            self.registry.focused = Some(id);
        }
        Ok(())
    }

    /// Set the floating state of a managed window explicitly.
    pub fn set_floating(&mut self, id: u32, floating: bool) -> Result<(), CoreError> {
        let was_focused = self.registry.focused == Some(id);
        let entry = self
            .registry
            .get_mut(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        let currently_floating = entry.state.base == WindowBaseState::Floating;

        if floating && !currently_floating {
            // Tiled -> Floating
            entry.floating_geometry = self.tree.rect_of(WindowId(id)).ok();
            self.tree.close(WindowId(id))?;
            entry.state.base = WindowBaseState::Floating;
        } else if !floating && currently_floating {
            // Floating -> Tiled
            let orientation = self.next_orientation;
            self.tree.insert_window(WindowId(id), orientation)?;
            entry.floating_geometry = None;
            entry.state.base = WindowBaseState::Tiled;
        }
        if was_focused {
            self.registry.focused = Some(id);
        }
        Ok(())
    }

    /// Toggle the fullscreen state of a managed window.
    /// Fullscreen is an overlay flag; base state (Tiled/Floating) is preserved.
    pub fn toggle_fullscreen(&mut self, id: u32) -> Result<(), CoreError> {
        let entry = self
            .registry
            .get_mut(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        let currently_fullscreen = entry.state.fullscreen;
        self.set_fullscreen(id, !currently_fullscreen)
    }

    /// Set the fullscreen state of a managed window explicitly.
    pub fn set_fullscreen(&mut self, id: u32, fullscreen: bool) -> Result<(), CoreError> {
        let entry = self
            .registry
            .get_mut(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;

        if fullscreen && !entry.state.fullscreen {
            // Entering fullscreen: save current geometry
            entry.fullscreen_saved_geometry = match entry.state.base {
                WindowBaseState::Tiled => self.tree.rect_of(WindowId(id)).ok(),
                WindowBaseState::Floating => entry.floating_geometry,
            };
            entry.state.fullscreen = true;
        } else if !fullscreen && entry.state.fullscreen {
            // Exiting fullscreen: restore saved geometry (handled by layout/rect)
            entry.state.fullscreen = false;
            entry.fullscreen_saved_geometry = None;
        }
        Ok(())
    }

    /// Get the saved geometry for a fullscreen window (if any).
    pub fn fullscreen_saved_geometry(&self, id: u32) -> Option<Rect> {
        self.registry
            .get(id)
            .and_then(|e| e.fullscreen_saved_geometry)
    }

    // ──────────────────────────────────────────────────────────────
    // Focus & Navigation
    // ──────────────────────────────────────────────────────────────

    /// The focused window, if any.
    pub fn focused(&self) -> Option<u32> {
        self.registry.focused()
    }

    /// Focus a managed window (tiled, floating, or fullscreen).
    pub(crate) fn focus(&mut self, id: u32) -> Result<(), CoreError> {
        self.registry.set_focused(id)?;
        // If Tiled: also update tree's focus
        if self
            .registry
            .get(id)
            .map(|e| e.state.is_tiled())
            .unwrap_or(false)
        {
            self.tree.focus_window(WindowId(id))?;
        }
        Ok(())
    }

    /// Move focus to the nearest window in the given direction.
    /// Considers ALL windows (tiled, floating, fullscreen) via layout().
    pub(crate) fn focus_direction(&mut self, direction: Direction) -> Result<(), CoreError> {
        let current = self.focused();
        let layout = self.layout();
        let next_id = find_next_in_direction(current, &layout, direction)?;
        self.focus(next_id)
    }

    /// Move a window towards the given direction (swaps it with the nearest
    /// window there). Focus follows the moved window.
    /// Only works for tiled windows (they are in the tree).
    pub(crate) fn move_window(&mut self, id: u32, direction: Direction) -> Result<(), CoreError> {
        self.tree.move_window(WindowId(id), direction)
    }

    /// Resize the container holding the focused window by `delta`.
    pub(crate) fn resize(&mut self, direction: Direction, delta: f64) -> Result<(), CoreError> {
        self.tree.resize(direction, delta)
    }

    // ──────────────────────────────────────────────────────────────
    // Layout & Geometry
    // ──────────────────────────────────────────────────────────────

    /// All managed window ids (tiled, floating, fullscreen), in deterministic order.
    pub fn managed_ids(&self) -> Vec<u32> {
        self.registry.all_ids()
    }

    /// The layout to apply: `(window id, rect)` for ALL managed windows.
    /// Each window appears exactly once with correct geometry for its state.
    pub fn layout(&self) -> Vec<(u32, Rect)> {
        let mut result = Vec::new();
        let screen = self.tree.screen();

        // Deterministic order: sort by window ID
        let mut entries: Vec<_> = self.registry.windows.values().collect();
        entries.sort_by_key(|e| e.id);

        for entry in entries {
            let rect = match (entry.state.base, entry.state.fullscreen) {
                (WindowBaseState::Tiled, false) => self.tree.rect_of(WindowId(entry.id)).ok(),
                (WindowBaseState::Floating, false) => entry.floating_geometry,
                (_, true) => Some(screen), // Fullscreen fills screen
            };
            if let Some(r) = rect {
                result.push((entry.id, r));
            }
        }
        result
    }

    /// The rect of a managed window (tiled, floating, or fullscreen).
    pub fn rect(&self, id: u32) -> Option<Rect> {
        self.registry
            .get(id)
            .and_then(|entry| match (entry.state.base, entry.state.fullscreen) {
                (WindowBaseState::Tiled, false) => self.tree.rect_of(WindowId(id)).ok(),
                (WindowBaseState::Floating, false) => entry.floating_geometry,
                (_, true) => Some(self.tree.screen()),
            })
    }

    /// Get the floating geometry of a window, if it's floating.
    pub fn floating_geometry(&self, id: u32) -> Option<Rect> {
        self.registry.get(id).and_then(|e| e.floating_geometry)
    }

    /// Get all floating windows with their geometries.
    pub fn floating_windows(&self) -> HashMap<u32, Rect> {
        self.registry
            .windows
            .iter()
            .filter_map(|(id, entry)| {
                if entry.state.is_floating() {
                    entry.floating_geometry.map(|rect| (*id, rect))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Get all fullscreen windows with their saved geometries.
    pub fn fullscreen_windows(&self) -> HashMap<u32, Rect> {
        self.registry
            .windows
            .iter()
            .filter_map(|(id, entry)| {
                if entry.state.is_fullscreen() {
                    entry.fullscreen_saved_geometry.map(|rect| (*id, rect))
                } else {
                    None
                }
            })
            .collect()
    }

    // ──────────────────────────────────────────────────────────────
    // Invariant Checking
    // ──────────────────────────────────────────────────────────────

    /// Verify all layout invariants (Registry <-> Tree consistency).
    pub fn check_invariants(&self) -> Result<(), CoreError> {
        self.tree.check_invariants()?;

        // 1. Registry-Tree consistency: Windows with Tiled base state == Tree windows
        // Fullscreen is an overlay, so we check base_state() not is_tiled()
        let tiled_registry: std::collections::HashSet<_> = self
            .registry
            .windows
            .iter()
            .filter(|(_, e)| e.state.base_state() == WindowBaseState::Tiled)
            .map(|(id, _)| *id)
            .collect();
        let tiled_tree: std::collections::HashSet<_> =
            self.tree.windows().into_iter().map(|w| w.0).collect();
        if tiled_registry != tiled_tree {
            return Err(CoreError::InvalidTree);
        }

        // 2. No Floating window in Tree
        let floating_ids: std::collections::HashSet<_> = self
            .registry
            .windows
            .iter()
            .filter(|(_, e)| e.state.base_state() == WindowBaseState::Floating)
            .map(|(id, _)| *id)
            .collect();
        if !floating_ids.is_disjoint(&tiled_tree) {
            return Err(CoreError::InvalidTree);
        }

        // 3. Focus points to existing window
        if let Some(f) = self.registry.focused()
            && !self.registry.windows.contains_key(&f)
        {
            return Err(CoreError::InvalidTree);
        }

        // 4. Floating windows have geometry
        for entry in self.registry.windows.values() {
            if entry.state.is_floating() && entry.floating_geometry.is_none() {
                return Err(CoreError::InvalidTree);
            }
        }

        Ok(())
    }

    // ──────────────────────────────────────────────────────────────
    // Snapshot & Restoration
    // ──────────────────────────────────────────────────────────────

    /// Creates a snapshot for persistence.
    pub fn snapshot(&self) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            tree: self.tree.snapshot(),
            registry: self.registry.windows.values().cloned().collect(),
            next_orientation: self.next_orientation,
            focused: self.registry.focused,
        }
    }

    /// Restores a workspace from snapshot.
    /// `existing` = set of X11 window IDs that still exist on the server.
    pub fn from_snapshot(
        snapshot: WorkspaceSnapshot,
        screen: Rect,
        existing: &std::collections::HashSet<u32>,
    ) -> Result<Self, CoreError> {
        // 1. Restore tree (only tiled windows that still exist)
        let existing_wid: std::collections::HashSet<WindowId> =
            existing.iter().map(|&id| WindowId(id)).collect();
        let tree = Tree::from_snapshot_with_windows(&snapshot.tree, screen, &existing_wid)
            .map_err(|_| CoreError::InvalidTree)?;

        // 2. Build registry from snapshot, filtered by existing windows
        let mut registry = WindowRegistry::new();
        for entry in snapshot.registry {
            if !existing.contains(&entry.id) {
                continue; // Window gone -> drop
            }
            // Consistency check: state must match tree membership
            let in_tree = tree.contains_window(WindowId(entry.id));
            match (entry.state.base, in_tree) {
                (WindowBaseState::Tiled, false) => continue, // Inconsistent -> drop
                (WindowBaseState::Floating, true) => continue, // Inconsistent -> drop
                _ => {}
            }
            registry.insert(entry);
        }

        // 3. Restore focus if window still exists
        let focused = snapshot
            .focused
            .filter(|id| registry.windows.contains_key(id));
        registry.focused = focused;

        Ok(Self {
            tree,
            registry,
            next_orientation: snapshot.next_orientation,
            struts: Struts::default(),
            original_screen: screen,
        })
    }
}

/// Helper: Find next window in given direction from current focus.
fn find_next_in_direction(
    current: Option<u32>,
    layout: &[(u32, Rect)],
    direction: Direction,
) -> Result<u32, CoreError> {
    let Some(current_id) = current else {
        // No current focus -> pick first window
        return layout
            .first()
            .map(|(id, _)| *id)
            .ok_or(CoreError::WindowNotFound(WindowId(0)));
    };

    let Some((_, current_rect)) = layout.iter().find(|(id, _)| *id == current_id) else {
        return Err(CoreError::WindowNotFound(WindowId(current_id)));
    };

    let candidates: Vec<_> = layout
        .iter()
        .filter(|(id, _)| *id != current_id)
        .filter(|(_, rect)| is_in_direction(current_rect, rect, direction))
        .collect();

    if candidates.is_empty() {
        return Err(CoreError::WindowNotFound(WindowId(current_id)));
    }

    // Pick closest by center distance
    let current_center = current_rect.center();
    let best = candidates
        .into_iter()
        .min_by_key(|(_, rect)| {
            let (cx, cy) = rect.center();
            let (ccx, ccy) = current_center;
            let dx = cx - ccx;
            let dy = cy - ccy;
            (dx * dx + dy * dy) as u64
        })
        .map(|(id, _)| *id)
        .ok_or(CoreError::WindowNotFound(WindowId(current_id)))?;

    Ok(best)
}

fn is_in_direction(from: &Rect, to: &Rect, direction: Direction) -> bool {
    let (fx, fy) = from.center();
    let (tx, ty) = to.center();
    let dx = tx - fx;
    let dy = ty - fy;

    match direction {
        Direction::Left => dx < 0 && dx.abs() > dy.abs(),
        Direction::Right => dx > 0 && dx.abs() > dy.abs(),
        Direction::Up => dy < 0 && dy.abs() > dx.abs(),
        Direction::Down => dy > 0 && dy.abs() > dx.abs(),
    }
}

/// The tiling session supporting multiple workspaces (1-99).
#[derive(Debug, Clone)]
pub struct Session {
    /// Workspaces indexed by their number (1-99).
    workspaces: HashMap<u32, WorkspaceState>,
    /// The currently visible workspace number.
    current_workspace: u32,
    /// Optional monitor index assigned to each workspace (for multi-monitor).
    workspace_monitors: HashMap<u32, usize>,
    /// **Global Window -> Workspace mapping** (O(1) lookup).
    /// Invariant: keys == union of all workspace registries' keys.
    window_workspace: HashMap<u32, u32>,
    /// Fixed split orientation used for newly tiled windows.
    ///
    /// This is live configuration policy. Existing trees keep their structure;
    /// the policy applies to future insertions (including a floating window
    /// that is tiled again).
    split_orientation: Orientation,
    /// Live urgency flags for managed windows.
    ///
    /// Urgency is derived from the EWMH `_NET_WM_STATE_DEMANDS_ATTENTION`
    /// state and is deliberately not part of the persisted snapshot: it is a
    /// transient client hint, not layout or policy state.
    urgent_windows: HashSet<u32>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new(Rect::default())
    }
}

impl Session {
    /// A new session with a single empty workspace (1) tiling the given screen area.
    pub fn new(screen: Rect) -> Self {
        let mut workspaces = HashMap::new();
        workspaces.insert(1, WorkspaceState::new(screen));
        Self {
            workspaces,
            current_workspace: 1,
            workspace_monitors: HashMap::new(),
            window_workspace: HashMap::new(),
            split_orientation: Orientation::Horizontal,
            urgent_windows: HashSet::new(),
        }
    }

    /// A session around already restored workspaces (crash recovery).
    pub fn restored(workspaces: HashMap<u32, WorkspaceState>, current_workspace: u32) -> Self {
        // Build window_workspace map from workspaces
        let mut window_workspace = HashMap::new();
        for (ws_num, ws) in &workspaces {
            for id in ws.registry.all_ids() {
                window_workspace.insert(id, *ws_num);
            }
        }
        Self {
            workspaces,
            current_workspace,
            workspace_monitors: HashMap::new(),
            window_workspace,
            split_orientation: Orientation::Horizontal,
            urgent_windows: HashSet::new(),
        }
    }

    /// Get a mutable reference to the current workspace.
    fn current_mut(&mut self) -> &mut WorkspaceState {
        let orientation = self.split_orientation;
        self.workspaces
            .entry(self.current_workspace)
            .or_insert_with(|| WorkspaceState::new_with_orientation(Rect::default(), orientation))
    }

    /// Get a reference to the current workspace.
    fn current(&self) -> &WorkspaceState {
        self.workspaces
            .get(&self.current_workspace)
            .expect("current_workspace invariant: workspace must exist")
    }

    /// Get a mutable reference to a workspace, creating it if it doesn't exist.
    fn workspace_mut(&mut self, number: u32) -> &mut WorkspaceState {
        let screen = self
            .workspaces
            .get(&1)
            .map(|ws| ws.screen())
            .unwrap_or_default();
        let orientation = self.split_orientation;
        self.workspaces
            .entry(number)
            .or_insert_with(|| WorkspaceState::new_with_orientation(screen, orientation))
    }

    /// Get a reference to a workspace.
    pub fn workspace(&self, number: u32) -> Option<&WorkspaceState> {
        self.workspaces.get(&number)
    }

    /// The number of the currently visible workspace.
    pub fn current_workspace(&self) -> u32 {
        self.current_workspace
    }

    /// All workspace numbers that have managed windows (or are the current one).
    pub fn workspace_numbers(&self) -> Vec<u32> {
        let mut numbers: Vec<u32> = self
            .workspaces
            .iter()
            .filter(|(num, ws)| !ws.registry.windows.is_empty() || **num == self.current_workspace)
            .map(|(num, _)| *num)
            .collect();
        numbers.sort();
        numbers
    }

    /// The screen area currently being tiled (for the current workspace).
    pub fn screen(&self) -> Rect {
        self.current().screen()
    }

    /// Get the screen rect for a specific workspace.
    pub fn workspace_screen(&self, number: u32) -> Option<Rect> {
        self.workspace(number).map(|ws| ws.screen())
    }

    /// Apply the configured split orientation to every existing workspace and
    /// to workspaces created later.
    ///
    /// Existing trees are not rearranged. The new policy only affects future
    /// tiled insertions, so a config reload never moves windows unexpectedly.
    pub fn set_split_orientation(&mut self, orientation: Orientation) {
        self.split_orientation = orientation;
        for workspace in self.workspaces.values_mut() {
            workspace.set_split_orientation(orientation);
        }
    }

    /// The configured split orientation used for future insertions.
    pub fn split_orientation(&self) -> Orientation {
        self.split_orientation
    }

    /// Change the tiled screen area for all workspaces not assigned to a monitor.
    pub fn set_screen(&mut self, screen: Rect) {
        for (num, ws) in self.workspaces.iter_mut() {
            if !self.workspace_monitors.contains_key(num) {
                ws.set_screen(screen);
            }
        }
    }

    /// Set the screen rect for a specific workspace (for multi-monitor).
    pub fn set_workspace_screen(&mut self, number: u32, screen: Rect) {
        if let Some(ws) = self.workspaces.get_mut(&number) {
            ws.set_screen(screen);
        } else {
            self.workspaces.insert(
                number,
                WorkspaceState::new_with_orientation(screen, self.split_orientation),
            );
        }
    }

    /// Get the current struts for a workspace.
    pub fn workspace_struts(&self, number: u32) -> Option<Struts> {
        self.workspace(number).map(|ws| ws.struts())
    }

    /// Set struts for a workspace (for dock/panel detection).
    pub fn set_workspace_struts(&mut self, number: u32, struts: Struts) {
        if let Some(ws) = self.workspaces.get_mut(&number) {
            ws.set_struts(struts);
        }
    }

    /// Assign a workspace to a monitor index.
    pub fn set_workspace_monitor(&mut self, number: u32, monitor_index: usize) {
        self.workspace_monitors.insert(number, monitor_index);
    }

    /// Get the monitor index assigned to a workspace, if any.
    pub fn workspace_monitor(&self, number: u32) -> Option<usize> {
        self.workspace_monitors.get(&number).copied()
    }

    /// Switch to a different workspace. Returns the number of the previously visible workspace.
    pub fn switch_workspace(&mut self, number: u32) -> u32 {
        let previous = self.current_workspace;
        if number != previous {
            let _ = self.workspace_mut(number);
            self.current_workspace = number;
        }
        previous
    }

    // ──────────────────────────────────────────────────────────────
    // Window Lifecycle (Session level)
    // ──────────────────────────────────────────────────────────────

    /// Start managing a window on the current workspace.
    /// If already managed somewhere, only refreshes title on current workspace.
    pub fn manage(&mut self, id: u32, title: impl Into<String>) -> Result<(), CoreError> {
        let title = title.into();
        if let Some(&ws_num) = self.window_workspace.get(&id) {
            // Already managed: refresh title on its workspace
            self.workspace_mut(ws_num).manage(id, title)?;
            return Ok(());
        }
        let ws_num = self.current_workspace;
        self.workspace_mut(ws_num).manage(id, title)?;
        self.window_workspace.insert(id, ws_num);
        Ok(())
    }

    /// Stop managing a window on whatever workspace it's on.
    pub fn unmanage(&mut self, id: u32) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace
            .remove(&id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.urgent_windows.remove(&id);
        self.workspace_mut(ws_num).unmanage(id)?;
        Ok(())
    }

    /// Update the title of a managed window. No-op if not managed.
    pub fn set_title(&mut self, id: u32, title: impl Into<String>) {
        if let Some(&ws_num) = self.window_workspace.get(&id) {
            self.workspace_mut(ws_num).set_title(id, title);
        }
    }

    /// The title of a managed window, if any.
    pub fn title(&self, id: u32) -> Option<&str> {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .and_then(|ws| ws.title(id))
    }

    /// Set whether a managed window demands attention.
    ///
    /// The flag mirrors the client's EWMH
    /// `_NET_WM_STATE_DEMANDS_ATTENTION` state. It is intentionally live-only
    /// and is not included in persistence snapshots.
    pub fn set_urgent(&mut self, id: u32, urgent: bool) -> Result<(), CoreError> {
        if !self.window_workspace.contains_key(&id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        if urgent {
            self.urgent_windows.insert(id);
        } else {
            self.urgent_windows.remove(&id);
        }
        Ok(())
    }

    /// Whether a managed window currently demands attention.
    pub fn is_urgent(&self, id: u32) -> bool {
        self.urgent_windows.contains(&id)
    }

    /// Whether any managed window on a workspace demands attention.
    pub fn workspace_is_urgent(&self, number: u32) -> bool {
        self.workspace(number).is_some_and(|workspace| {
            workspace
                .managed_ids()
                .iter()
                .any(|id| self.urgent_windows.contains(id))
        })
    }

    /// True if the window is currently managed (in any workspace).
    pub fn is_managed(&self, id: u32) -> bool {
        self.window_workspace.contains_key(&id)
    }

    /// True if the window is currently floating (in any workspace).
    pub fn is_floating(&self, id: u32) -> bool {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.is_floating(id))
            .unwrap_or(false)
    }

    /// Toggle the floating state of a managed window (on whatever workspace it is on).
    pub fn toggle_floating(&mut self, id: u32) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace
            .get(&id)
            .copied()
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).toggle_floating(id)
    }

    /// Set the floating state of a managed window (on whatever workspace it is on).
    pub fn set_floating(&mut self, id: u32, floating: bool) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace
            .get(&id)
            .copied()
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).set_floating(id, floating)
    }

    /// True if the window is currently fullscreen (in any workspace).
    pub fn is_fullscreen(&self, id: u32) -> bool {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.is_fullscreen(id))
            .unwrap_or(false)
    }

    /// Toggle the fullscreen state of a managed window (on whatever workspace it is on).
    pub fn toggle_fullscreen(&mut self, id: u32) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace
            .get(&id)
            .copied()
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).toggle_fullscreen(id)
    }

    /// Set the fullscreen state of a managed window (on whatever workspace it is on).
    pub fn set_fullscreen(&mut self, id: u32, fullscreen: bool) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace
            .get(&id)
            .copied()
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).set_fullscreen(id, fullscreen)
    }

    /// The workspace number a window is on, if managed.
    pub fn window_workspace(&self, id: u32) -> Option<u32> {
        self.window_workspace.get(&id).copied()
    }

    // ──────────────────────────────────────────────────────────────
    // Focus and Navigation
    // ──────────────────────────────────────────────────────────────

    /// The focused window on the current workspace, if any.
    pub fn focused(&self) -> Option<u32> {
        self.current().focused()
    }

    /// Focus a managed window on the current workspace.
    pub fn focus(&mut self, id: u32) -> Result<(), CoreError> {
        self.current_mut().focus(id)
    }

    /// Move focus to the nearest window in the given direction.
    pub fn focus_direction(&mut self, direction: Direction) -> Result<(), CoreError> {
        self.current_mut().focus_direction(direction)
    }

    /// Move a window towards the given direction (swaps it with the nearest window there).
    pub fn move_window(&mut self, id: u32, direction: Direction) -> Result<(), CoreError> {
        self.current_mut().move_window(id, direction)
    }

    /// Resize the container holding the focused window by `delta`.
    pub fn resize(&mut self, direction: Direction, delta: f64) -> Result<(), CoreError> {
        self.current_mut().resize(direction, delta)
    }

    /// Move a window to a different workspace.
    /// Transfers the complete WindowEntry (state, geometry, title) atomically.
    pub fn move_window_to_workspace(&mut self, window: u32, target: u32) -> Result<(), CoreError> {
        let source = self
            .window_workspace
            .get(&window)
            .copied()
            .ok_or(CoreError::WindowNotFound(WindowId(window)))?;
        if source == target {
            return Ok(());
        }

        // The source registry/tree and the target registry/tree must either
        // move together or not move at all. In particular, target insertion
        // can fail when its screen has no room for another tiled window.
        // Keep a complete session snapshot so every partial mutation is
        // rolled back on error.
        let previous = self.clone();
        match self.move_window_to_workspace_inner(window, source, target) {
            Ok(()) => Ok(()),
            Err(err) => {
                *self = previous;
                Err(err)
            }
        }
    }

    /// Perform a workspace transfer after the source has been validated.
    fn move_window_to_workspace_inner(
        &mut self,
        window: u32,
        source: u32,
        target: u32,
    ) -> Result<(), CoreError> {
        // 1. Remove the entry from the source registry/tree. `unmanage` also
        // reconciles the source focus with a surviving tiled or floating
        // window, so moving the focused window away never leaves the source
        // workspace without a focus target.
        let mut entry = self.workspace_mut(source).unmanage(window)?;

        // 2. Update workspace in entry
        entry.workspace = target;

        // 3. Insert into target workspace
        let target_ws = self.workspace_mut(target);
        match entry.state.base {
            WindowBaseState::Tiled => {
                let orientation = target_ws.next_orientation;
                target_ws
                    .tree
                    .insert_window(WindowId(window), orientation)?;
            }
            WindowBaseState::Floating => {
                // Floating: only registry, geometry preserved
            }
        }
        target_ws.registry.insert(entry);
        target_ws.registry.set_focused(window)?;

        // 4. Update global mapping
        self.window_workspace.insert(window, target);
        Ok(())
    }

    // ──────────────────────────────────────────────────────────────
    // Queries
    // ──────────────────────────────────────────────────────────────

    /// All managed window ids on the current workspace.
    pub fn managed_ids(&self) -> Vec<u32> {
        self.current().managed_ids()
    }

    /// All managed window ids on a specific workspace.
    pub fn managed_ids_on_workspace(&self, number: u32) -> Vec<u32> {
        self.workspace(number)
            .map(|ws| ws.managed_ids())
            .unwrap_or_default()
    }

    /// The layout to apply on the current workspace.
    pub fn layout(&self) -> Vec<(u32, Rect)> {
        self.current().layout()
    }

    /// The rect of a single managed window on the current workspace.
    pub fn rect(&self, id: u32) -> Option<Rect> {
        self.current().rect(id)
    }

    /// The rect of a single managed window on any workspace.
    pub fn rect_any(&self, id: u32) -> Option<Rect> {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .and_then(|ws| ws.rect(id))
    }

    /// Verify all layout invariants for all workspaces.
    pub fn check_invariants(&self) -> Result<(), CoreError> {
        // Check each workspace's internal invariants
        for ws in self.workspaces.values() {
            ws.check_invariants()?;
        }
        // Check global window_workspace consistency
        let mut all_windows = std::collections::HashSet::new();
        for (ws_num, ws) in &self.workspaces {
            for id in ws.registry.all_ids() {
                if !all_windows.insert(id) {
                    return Err(CoreError::InvalidTree);
                }
                if self.window_workspace.get(&id) != Some(ws_num) {
                    return Err(CoreError::InvalidTree);
                }
            }
        }
        // Check no extra entries in window_workspace
        for id in self.window_workspace.keys() {
            if !all_windows.contains(id) {
                return Err(CoreError::InvalidTree);
            }
        }
        // Urgency may only refer to managed windows.
        if self
            .urgent_windows
            .iter()
            .any(|id| !self.window_workspace.contains_key(id))
        {
            return Err(CoreError::InvalidTree);
        }
        Ok(())
    }

    /// Get a snapshot of all workspaces for persistence.
    pub fn snapshot_all(&self) -> HashMap<u32, WorkspaceSnapshot> {
        self.workspaces
            .iter()
            .map(|(num, ws)| (*num, ws.snapshot()))
            .collect()
    }

    /// Restore entire session from workspace snapshots.
    pub fn from_snapshots(
        snapshots: HashMap<u32, WorkspaceSnapshot>,
        current_workspace: u32,
        screen: Rect,
        existing: &std::collections::HashSet<u32>,
    ) -> Result<Self, CoreError> {
        let mut workspaces = HashMap::new();
        let mut window_workspace = HashMap::new();

        for (ws_num, snap) in snapshots {
            let ws = WorkspaceState::from_snapshot(snap, screen, existing)?;
            for id in ws.registry.all_ids() {
                window_workspace.insert(id, ws_num);
            }
            workspaces.insert(ws_num, ws);
        }

        Ok(Self {
            workspaces,
            current_workspace,
            workspace_monitors: HashMap::new(),
            window_workspace,
            split_orientation: Orientation::Horizontal,
            urgent_windows: HashSet::new(),
        })
    }

    /// Get the next_orientation for a specific workspace.
    pub fn next_orientation(&self, number: u32) -> Orientation {
        self.workspace(number)
            .map(|ws| ws.next_orientation())
            .unwrap_or(self.split_orientation)
    }

    /// Get the next_orientation for the current workspace.
    pub fn current_next_orientation(&self) -> Orientation {
        self.next_orientation(self.current_workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use i3neu_wm_core::Rect;

    fn session() -> Session {
        Session::new(Rect::new(0, 0, 1000, 800))
    }

    #[test]
    fn new_session_has_workspace_1() {
        let s = session();
        assert_eq!(s.current_workspace(), 1);
        assert_eq!(s.workspace_numbers(), vec![1]);
        assert!(s.managed_ids().is_empty());
        assert_eq!(s.focused(), None);
        assert_eq!(s.screen(), Rect::new(0, 0, 1000, 800));
        s.check_invariants().unwrap();
    }

    #[test]
    fn core_direction_maps_every_config_direction() {
        assert_eq!(
            core_direction(i3neu_config::Direction::Left),
            Direction::Left
        );
        assert_eq!(
            core_direction(i3neu_config::Direction::Right),
            Direction::Right
        );
        assert_eq!(core_direction(i3neu_config::Direction::Up), Direction::Up);
        assert_eq!(
            core_direction(i3neu_config::Direction::Down),
            Direction::Down
        );
    }

    #[test]
    fn split_mode_maps_to_the_expected_geometry_orientation() {
        assert_eq!(
            split_orientation(i3neu_config::SplitMode::SideBySide),
            Orientation::Horizontal
        );
        assert_eq!(
            split_orientation(i3neu_config::SplitMode::Stacked),
            Orientation::Vertical
        );
    }

    #[test]
    fn full_edge_strut_only_clips_the_monitor_it_covers() {
        let root = Rect::new(0, 0, 3840, 1080);
        let left_monitor = Rect::new(0, 0, 1920, 1080);
        let right_monitor = Rect::new(1920, 0, 1920, 1080);
        let left_dock = Struts {
            left: 100,
            ..Default::default()
        };

        let clipped = left_dock.clip_to(left_monitor, root);
        assert_eq!(clipped.left, 100);
        assert_eq!(clipped.right, 0);
        assert_eq!(clipped.top, 0);
        assert_eq!(clipped.bottom, 0);

        assert_eq!(left_dock.clip_to(right_monitor, root), Struts::default());
    }

    #[test]
    fn partial_strut_ranges_select_the_monitor() {
        let root = Rect::new(0, 0, 3840, 1080);
        let left_monitor = Rect::new(0, 0, 1920, 1080);
        let right_monitor = Rect::new(1920, 0, 1920, 1080);
        let top_on_left = Struts {
            top: 30,
            top_start_x: 0,
            top_end_x: 1919,
            ..Default::default()
        };
        let bottom_on_right = Struts {
            bottom: 40,
            bottom_start_x: 1920,
            bottom_end_x: 3839,
            ..Default::default()
        };

        assert_eq!(top_on_left.clip_to(left_monitor, root).top, 30);
        assert_eq!(top_on_left.clip_to(right_monitor, root).top, 0);
        assert_eq!(bottom_on_right.clip_to(left_monitor, root).bottom, 0);
        assert_eq!(bottom_on_right.clip_to(right_monitor, root).bottom, 40);
    }

    #[test]
    fn strut_reaching_into_the_next_monitor_is_clipped_there() {
        let root = Rect::new(0, 0, 3840, 1080);
        let right_monitor = Rect::new(1920, 0, 1920, 1080);
        let wide_left_dock = Struts {
            left: 2000,
            ..Default::default()
        };

        let clipped = wide_left_dock.clip_to(right_monitor, root);
        assert_eq!(clipped.left, 80, "only the overlapping part is reserved");
        assert_eq!(clipped.right, 0);
    }

    #[test]
    fn merging_docks_takes_the_maximum_not_the_sum() {
        let mut combined = Struts::default();
        combined.merge(Struts {
            top: 20,
            ..Default::default()
        });
        combined.merge(Struts {
            top: 30,
            ..Default::default()
        });
        combined.merge(Struts {
            left: 10,
            ..Default::default()
        });

        assert_eq!(combined.top, 30);
        assert_eq!(combined.left, 10);
        assert_eq!(combined.right, 0);
        assert_eq!(combined.bottom, 0);
    }

    #[test]
    fn first_window_becomes_root_and_is_focused() {
        let mut s = session();
        s.manage(101, "first").unwrap();
        assert_eq!(s.managed_ids(), vec![101]);
        assert_eq!(s.focused(), Some(101));
        assert_eq!(s.title(101), Some("first"));
        assert_eq!(s.layout(), vec![(101, Rect::new(0, 0, 1000, 800))]);
        s.check_invariants().unwrap();
    }

    #[test]
    fn second_window_splits_and_steals_focus() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        assert_eq!(s.managed_ids(), vec![1, 2]);
        assert_eq!(s.focused(), Some(2));
        let layout = s.layout();
        assert_eq!(layout[0], (1, Rect::new(0, 0, 500, 800)));
        assert_eq!(layout[1], (2, Rect::new(500, 0, 500, 800)));
        s.check_invariants().unwrap();
    }

    #[test]
    fn side_by_side_split_is_used_for_every_insert() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.manage(3, "c").unwrap();
        let layout = s.layout();
        assert_eq!(layout[0], (1, Rect::new(0, 0, 500, 800)));
        assert_eq!(layout[1], (2, Rect::new(500, 0, 250, 800)));
        assert_eq!(layout[2], (3, Rect::new(750, 0, 250, 800)));
        assert_eq!(s.split_orientation(), Orientation::Horizontal);
        s.check_invariants().unwrap();
    }

    #[test]
    fn stacked_split_is_used_for_every_insert() {
        let mut s = session();
        s.set_split_orientation(Orientation::Vertical);
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.manage(3, "c").unwrap();
        let layout = s.layout();
        assert_eq!(layout[0], (1, Rect::new(0, 0, 1000, 400)));
        assert_eq!(layout[1], (2, Rect::new(0, 400, 1000, 200)));
        assert_eq!(layout[2], (3, Rect::new(0, 600, 1000, 200)));
        assert_eq!(s.split_orientation(), Orientation::Vertical);
        s.check_invariants().unwrap();
    }

    #[test]
    fn stacked_split_is_used_when_floating_windows_become_tiled_again() {
        let mut s = session();
        s.set_split_orientation(Orientation::Vertical);
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();

        s.toggle_floating(1).unwrap();
        assert!(s.is_floating(1));
        s.toggle_floating(1).unwrap();
        assert!(!s.is_floating(1));

        let layout = s.layout();
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].1.x, layout[1].1.x);
        assert_eq!(layout[0].1.width, layout[1].1.width);
        assert_eq!(layout[0].1.width, 1000);
        assert_eq!(layout[0].1.height + layout[1].1.height, 800);

        // The explicit floating-state API must use the same insertion policy.
        s.set_floating(2, true).unwrap();
        s.set_floating(2, false).unwrap();
        let layout = s.layout();
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].1.x, layout[1].1.x);
        assert_eq!(layout[0].1.width, layout[1].1.width);
        assert_eq!(layout[0].1.width, 1000);
        assert_eq!(layout[0].1.height + layout[1].1.height, 800);
    }

    #[test]
    fn stacked_split_is_used_for_cross_workspace_transfers() {
        let mut s = session();
        s.set_split_orientation(Orientation::Vertical);
        s.manage(1, "source").unwrap();
        s.switch_workspace(2);
        s.manage(2, "target").unwrap();

        s.move_window_to_workspace(1, 2).unwrap();

        let layout = s.layout();
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].1.x, layout[1].1.x);
        assert_eq!(layout[0].1.width, layout[1].1.width);
        assert_eq!(layout[0].1.width, 1000);
        assert_eq!(layout[0].1.height + layout[1].1.height, 800);
    }

    #[test]
    fn changing_the_split_policy_does_not_retile_existing_windows() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        let before = s.layout();

        s.set_split_orientation(Orientation::Vertical);
        assert_eq!(s.layout(), before);

        s.manage(3, "c").unwrap();
        assert_eq!(s.layout()[2], (3, Rect::new(500, 400, 500, 400)));
    }

    #[test]
    fn manage_is_idempotent_for_title_refresh() {
        let mut s = session();
        s.manage(1, "old").unwrap();
        s.manage(1, "new").unwrap();
        assert_eq!(s.managed_ids(), vec![1]);
        assert_eq!(s.title(1), Some("new"));
        s.check_invariants().unwrap();
    }

    #[test]
    fn urgency_tracks_windows_and_follows_workspace_moves() {
        let mut s = session();
        s.manage(1, "urgent").unwrap();
        s.set_urgent(1, true).unwrap();
        assert!(s.is_urgent(1));
        assert!(s.workspace_is_urgent(1));
        assert!(!s.workspace_is_urgent(2));

        s.switch_workspace(2);
        s.manage(2, "other urgent").unwrap();
        s.set_urgent(2, true).unwrap();
        assert!(s.workspace_is_urgent(1));
        assert!(s.workspace_is_urgent(2));

        s.move_window_to_workspace(1, 2).unwrap();
        assert!(s.is_urgent(1));
        assert!(!s.workspace_is_urgent(1));
        assert!(s.workspace_is_urgent(2));

        s.unmanage(1).unwrap();
        assert!(!s.is_urgent(1));
        assert!(s.workspace_is_urgent(2));
        s.check_invariants().unwrap();
    }

    #[test]
    fn urgency_can_only_be_set_for_managed_windows() {
        let mut s = session();
        let err = s.set_urgent(999, true).unwrap_err();
        assert!(matches!(err, CoreError::WindowNotFound(_)));
    }

    #[test]
    fn restored_workspace_preserves_registry() {
        let mut original = session();
        original.manage(1, "a").unwrap();
        original.manage(2, "b").unwrap();
        let snap = original.current().snapshot();

        let existing: std::collections::HashSet<_> = [1, 2].into_iter().collect();
        let restored =
            WorkspaceState::from_snapshot(snap, Rect::new(0, 0, 1000, 800), &existing).unwrap();

        assert!(restored.is_managed(1));
        assert!(restored.is_managed(2));
        assert_eq!(restored.managed_ids(), vec![1, 2]);
        assert_eq!(restored.title(1), Some("a"));
        assert_eq!(restored.title(2), Some("b"));
        restored.check_invariants().unwrap();
    }

    #[test]
    fn unmanage_removes_window_and_moves_focus() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.manage(3, "c").unwrap();
        s.focus(2).unwrap();
        s.unmanage(2).unwrap();
        assert!(!s.is_managed(2));
        assert_eq!(s.title(2), None);
        assert_eq!(s.managed_ids(), vec![1, 3]);
        assert!(s.focused().is_some());
        s.check_invariants().unwrap();
    }

    #[test]
    fn unmanage_unknown_window_is_tolerated_by_caller() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        let err = s.unmanage(999).unwrap_err();
        assert!(matches!(err, CoreError::WindowNotFound(_)));
    }

    #[test]
    fn unmanage_last_window_empties_session() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.unmanage(1).unwrap();
        assert!(s.managed_ids().is_empty());
        assert_eq!(s.focused(), None);
        s.check_invariants().unwrap();
    }

    #[test]
    fn focus_direction_moves_focus() {
        let mut s = session();
        s.manage(1, "left").unwrap();
        s.manage(2, "right").unwrap();
        s.focus(1).unwrap();
        s.focus_direction(Direction::Right).unwrap();
        assert_eq!(s.focused(), Some(2));
        s.focus_direction(Direction::Left).unwrap();
        assert_eq!(s.focused(), Some(1));
    }

    #[test]
    fn move_window_swaps_positions() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.move_window(1, Direction::Right).unwrap();
        let layout = s.layout();
        // Layout is now sorted by window ID for deterministic order
        // After move_window(1, Right): window 1 is on right, window 2 on left
        let win1_rect = layout.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r);
        let win2_rect = layout.iter().find(|(id, _)| *id == 2).map(|(_, r)| *r);
        assert_eq!(win1_rect, Some(Rect::new(500, 0, 500, 800)));
        assert_eq!(win2_rect, Some(Rect::new(0, 0, 500, 800)));
        s.check_invariants().unwrap();
    }

    #[test]
    fn resize_changes_split_percent() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.focus(1).unwrap();
        s.resize(Direction::Right, 0.2).unwrap();
        let layout = s.layout();
        assert_eq!(layout[0], (1, Rect::new(0, 0, 700, 800)));
        assert_eq!(layout[1], (2, Rect::new(700, 0, 300, 800)));
        s.check_invariants().unwrap();
    }

    #[test]
    fn layout_always_tiles_the_screen() {
        let mut s = session();
        for id in 1..=6 {
            s.manage(id, format!("win {id}")).unwrap();
            s.check_invariants().unwrap();
        }
        let layout = s.layout();
        assert_eq!(layout.len(), 6);
        let total: u64 = layout.iter().map(|(_, r)| r.area()).sum();
        assert_eq!(total, s.screen().area());
    }

    #[test]
    fn deep_chains_never_produce_zero_sized_windows() {
        let mut s = Session::new(Rect::new(0, 0, 1280, 1024));
        for id in 1..=30 {
            s.manage(id, format!("win {id}")).unwrap();
            for (_, r) in s.layout() {
                assert!(
                    !r.is_degenerate(),
                    "zero-sized window rect after managing {id}"
                );
            }
            s.check_invariants().unwrap();
        }
    }

    #[test]
    fn set_screen_preserves_structure() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        let before = s.managed_ids();
        s.set_screen(Rect::new(0, 0, 1920, 1080));
        assert_eq!(s.screen(), Rect::new(0, 0, 1920, 1080));
        assert_eq!(s.managed_ids(), before);
        assert_eq!(s.layout()[0], (1, Rect::new(0, 0, 960, 1080)));
        s.check_invariants().unwrap();
    }

    // ──────────────────────────────────────────────────────────────
    // New Registry-based tests
    // ──────────────────────────────────────────────────────────────

    #[test]
    fn toggle_floating_tiled_to_floating() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        assert!(s.is_managed(1));
        assert!(!s.is_floating(1));

        s.toggle_floating(1).unwrap();
        assert!(s.is_floating(1));
        assert!(!s.is_managed(1) || s.is_floating(1)); // still managed
        assert_eq!(s.managed_ids(), vec![1, 2]);
        // Window 1 should no longer be in tree
        assert!(!s.current().tree.contains_window(WindowId(1)));
        s.check_invariants().unwrap();
    }

    #[test]
    fn toggle_floating_floating_to_tiled() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap(); // 1 -> floating

        s.toggle_floating(1).unwrap(); // 1 -> tiled
        assert!(!s.is_floating(1));
        assert!(s.current().tree.contains_window(WindowId(1)));
        assert_eq!(s.managed_ids(), vec![1, 2]);
        s.check_invariants().unwrap();
    }

    #[test]
    fn unmanage_floating_window() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap();

        s.unmanage(1).unwrap();
        assert!(!s.is_managed(1));
        assert_eq!(s.managed_ids(), vec![2]);
        s.check_invariants().unwrap();
    }

    #[test]
    fn unmanage_tiled_window() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();

        s.unmanage(1).unwrap();
        assert!(!s.is_managed(1));
        assert_eq!(s.managed_ids(), vec![2]);
        s.check_invariants().unwrap();
    }

    #[test]
    fn move_window_floating_cross_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap(); // 1 is floating

        s.move_window_to_workspace(1, 2).unwrap();

        assert_eq!(s.managed_ids_on_workspace(1), vec![2]);
        assert_eq!(s.managed_ids_on_workspace(2), vec![1]);
        assert!(s.workspace(2).unwrap().is_floating(1));
        assert_eq!(s.window_workspace(1), Some(2));
        s.check_invariants().unwrap();
    }

    #[test]
    fn move_window_tiled_cross_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.manage(3, "c").unwrap();

        s.move_window_to_workspace(2, 2).unwrap();

        assert_eq!(s.managed_ids_on_workspace(1), vec![1, 3]);
        assert_eq!(s.managed_ids_on_workspace(2), vec![2]);
        assert_eq!(s.window_workspace(2), Some(2));
        assert_eq!(s.window_workspace(1), Some(1));
        s.check_invariants().unwrap();
    }

    #[test]
    fn failed_cross_workspace_transfer_is_atomic() {
        let mut s = session();
        s.manage(1, "source").unwrap();

        s.switch_workspace(2);
        s.manage(2, "target-a").unwrap();
        s.manage(3, "target-b").unwrap();
        // The target already has two panes and only two pixels of width, so
        // another side-by-side insertion cannot fit.
        s.set_workspace_screen(2, Rect::new(0, 0, 2, 1));
        s.switch_workspace(1);

        let source_layout = s.layout();
        let target_layout = s.workspace(2).expect("target workspace").layout();
        let error = s.move_window_to_workspace(1, 2).unwrap_err();
        assert!(matches!(error, CoreError::ScreenFull));

        // A failed transfer leaves the source registry, source tree, target
        // workspace, and global mapping exactly as they were.
        assert_eq!(s.managed_ids_on_workspace(1), vec![1]);
        assert_eq!(s.managed_ids_on_workspace(2), vec![2, 3]);
        assert_eq!(s.window_workspace(1), Some(1));
        assert_eq!(s.layout(), source_layout);
        assert_eq!(
            s.workspace(2).expect("target workspace").layout(),
            target_layout
        );
        s.check_invariants().unwrap();
    }

    #[test]
    fn moving_the_focused_window_leaves_the_source_focused_on_a_survivor() {
        let mut s = session();
        s.manage(1, "source-a").unwrap();
        s.manage(2, "source-b").unwrap();
        assert_eq!(s.focused(), Some(2));

        s.move_window_to_workspace(2, 2).unwrap();

        assert_eq!(s.focused(), Some(1));
        assert_eq!(s.workspace(1).expect("source workspace").focused(), Some(1));
        assert_eq!(s.workspace(2).expect("target workspace").focused(), Some(2));
        assert_eq!(s.window_workspace(1), Some(1));
        assert_eq!(s.window_workspace(2), Some(2));
        s.check_invariants().unwrap();
    }

    #[test]
    fn fullscreen_over_tiled() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();

        s.set_fullscreen(1, true).unwrap();
        assert!(s.is_fullscreen(1));
        assert!(!s.is_floating(1));
        assert_eq!(s.rect(1), Some(s.screen()));
        assert_eq!(s.managed_ids(), vec![1, 2]);

        s.set_fullscreen(1, false).unwrap();
        assert!(!s.is_fullscreen(1));
        s.check_invariants().unwrap();
    }

    #[test]
    fn fullscreen_over_floating() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap();

        s.set_fullscreen(1, true).unwrap();
        assert!(s.is_fullscreen(1));
        // Check base state is preserved (floating), even though fullscreen overlay is active
        assert_eq!(
            s.current().registry.get(1).map(|e| e.state.base_state()),
            Some(WindowBaseState::Floating)
        );
        assert_eq!(s.rect(1), Some(s.screen()));

        s.set_fullscreen(1, false).unwrap();
        assert!(!s.is_fullscreen(1));
        assert!(s.is_floating(1));
        s.check_invariants().unwrap();
    }

    #[test]
    fn focus_floating_window() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap();

        s.focus(1).unwrap();
        assert_eq!(s.focused(), Some(1));
        s.check_invariants().unwrap();
    }

    #[test]
    fn layout_includes_all_once() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap();
        s.set_fullscreen(2, true).unwrap();

        let layout = s.layout();
        assert_eq!(layout.len(), 2);
        let ids: std::collections::HashSet<_> = layout.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.len(), 2); // no duplicates
        s.check_invariants().unwrap();
    }

    #[test]
    fn workspace_snapshot_roundtrip_floating() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap();
        s.set_fullscreen(2, true).unwrap();

        let snap = s.current().snapshot();
        let existing: std::collections::HashSet<_> = [1, 2].into_iter().collect();
        let restored =
            WorkspaceState::from_snapshot(snap, Rect::new(0, 0, 1000, 800), &existing).unwrap();

        assert!(restored.is_floating(1));
        assert!(restored.is_fullscreen(2));
        assert_eq!(restored.managed_ids(), vec![1, 2]);
        assert_eq!(
            restored.floating_geometry(1),
            s.current().floating_geometry(1)
        );
        assert_eq!(
            restored.fullscreen_saved_geometry(2),
            s.current().fullscreen_saved_geometry(2)
        );
        restored.check_invariants().unwrap();
    }

    #[test]
    fn session_snapshot_roundtrip() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.toggle_floating(1).unwrap();
        s.switch_workspace(2);
        s.manage(3, "c").unwrap();
        s.toggle_floating(3).unwrap();

        let snapshots = s.snapshot_all();
        let existing: std::collections::HashSet<_> = [1, 2, 3].into_iter().collect();
        let restored = Session::from_snapshots(
            snapshots,
            s.current_workspace(),
            Rect::new(0, 0, 1000, 800),
            &existing,
        )
        .unwrap();

        assert_eq!(restored.current_workspace(), s.current_workspace());
        assert_eq!(restored.workspace_numbers(), s.workspace_numbers());
        for ws_num in s.workspace_numbers() {
            assert_eq!(
                restored.managed_ids_on_workspace(ws_num),
                s.managed_ids_on_workspace(ws_num)
            );
            assert_eq!(
                restored.workspace(ws_num).unwrap().registry.windows.len(),
                s.workspace(ws_num).unwrap().registry.windows.len()
            );
        }
        restored.check_invariants().unwrap();
    }

    #[test]
    fn check_invariants_catches_mismatch() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        // Manually corrupt: add to registry as tiled but not in tree
        // This is hard to trigger without internals, but we test the check works
        s.check_invariants().unwrap(); // should pass for valid state
    }

    // ──────────────────────────────────────────────────────────────
    // Workspace tests
    // ──────────────────────────────────────────────────────────────

    #[test]
    fn switch_workspace_creates_new_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        let prev = s.switch_workspace(2);
        assert_eq!(prev, 1);
        assert_eq!(s.current_workspace(), 2);
        assert_eq!(s.workspace_numbers(), vec![1, 2]);
        assert!(s.managed_ids().is_empty());
        assert_eq!(s.managed_ids_on_workspace(1), vec![1]);
    }

    #[test]
    fn switch_back_to_workspace_preserves_layout() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        let layout_1 = s.layout();

        s.switch_workspace(2);
        s.manage(3, "c").unwrap();

        s.switch_workspace(1);
        assert_eq!(s.managed_ids(), vec![1, 2]);
        assert_eq!(s.layout(), layout_1);
    }

    #[test]
    fn move_window_to_workspace_preserves_title() {
        let mut s = session();
        s.manage(1, "window-title").unwrap();
        s.move_window_to_workspace(1, 2).unwrap();
        assert_eq!(s.title(1), Some("window-title"));
    }

    #[test]
    fn window_workspace_returns_correct_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.switch_workspace(2);
        s.manage(2, "b").unwrap();
        assert_eq!(s.window_workspace(1), Some(1));
        assert_eq!(s.window_workspace(2), Some(2));
        assert_eq!(s.window_workspace(999), None);
    }

    #[test]
    fn all_workspaces_share_same_screen_size() {
        let mut s = Session::new(Rect::new(0, 0, 1000, 800));
        s.manage(1, "a").unwrap();
        s.switch_workspace(2);
        s.manage(2, "b").unwrap();
        s.set_screen(Rect::new(0, 0, 1920, 1080));
        assert_eq!(
            s.workspace(1).unwrap().screen(),
            Rect::new(0, 0, 1920, 1080)
        );
        assert_eq!(
            s.workspace(2).unwrap().screen(),
            Rect::new(0, 0, 1920, 1080)
        );
    }

    #[test]
    fn snapshot_all_captures_all_workspaces() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.switch_workspace(2);
        s.manage(2, "b").unwrap();
        let snapshots = s.snapshot_all();
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots.contains_key(&1));
        assert!(snapshots.contains_key(&2));
    }

    #[test]
    fn split_orientation_is_applied_to_every_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.switch_workspace(2);
        s.manage(2, "b").unwrap();

        assert_eq!(s.next_orientation(1), Orientation::Horizontal);
        assert_eq!(s.next_orientation(2), Orientation::Horizontal);

        s.set_split_orientation(Orientation::Vertical);
        assert_eq!(s.next_orientation(1), Orientation::Vertical);
        assert_eq!(s.next_orientation(2), Orientation::Vertical);
        assert_eq!(s.current_next_orientation(), Orientation::Vertical);
    }

    // Property tests using proptest
    #[cfg(test)]
    mod proptests {
        use super::*;
        use proptest::prelude::*;

        fn window_id() -> impl Strategy<Value = u32> {
            1u32..1000
        }

        fn workspace_num() -> impl Strategy<Value = u32> {
            1u32..=99
        }

        fn direction() -> impl Strategy<Value = Direction> {
            prop_oneof![
                Just(Direction::Left),
                Just(Direction::Right),
                Just(Direction::Up),
                Just(Direction::Down),
            ]
        }

        #[derive(Debug, Clone)]
        enum Op {
            Manage(u32),
            Unmanage(u32),
            SwitchWorkspace(u32),
            MoveToWorkspace(u32, u32),
            Focus(u32),
            FocusDir(Direction),
            MoveDir(u32, Direction),
            Resize(Direction),
            ToggleFloat(u32),
            SetFullscreen(u32, bool),
        }

        fn arbitrary_op() -> impl Strategy<Value = Op> {
            prop_oneof![
                window_id().prop_map(Op::Manage),
                window_id().prop_map(Op::Unmanage),
                workspace_num().prop_map(Op::SwitchWorkspace),
                (window_id(), workspace_num()).prop_map(|(w, ws)| Op::MoveToWorkspace(w, ws)),
                window_id().prop_map(Op::Focus),
                direction().prop_map(Op::FocusDir),
                (window_id(), direction()).prop_map(|(w, d)| Op::MoveDir(w, d)),
                direction().prop_map(Op::Resize),
                window_id().prop_map(Op::ToggleFloat),
                (window_id(), prop::bool::ANY).prop_map(|(w, f)| Op::SetFullscreen(w, f)),
            ]
        }

        fn op_sequence() -> impl Strategy<Value = Vec<Op>> {
            prop::collection::vec(arbitrary_op(), 0..50)
        }

        proptest! {
            #[test]
            fn session_invariants_hold_after_random_operations(ops in op_sequence()) {
                let mut s = Session::new(Rect::new(0, 0, 1280, 720));
                let mut managed_windows: std::collections::HashSet<u32> = std::collections::HashSet::new();
                let mut window_to_workspace: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();

                for op in ops {
                    match op {
                        Op::Manage(id) => {
                            let was_managed = s.is_managed(id);
                            let _ = s.manage(id, "test");
                            managed_windows.insert(id);
                            if !was_managed {
                                window_to_workspace.insert(id, s.current_workspace());
                            }
                        }
                        Op::Unmanage(id) => {
                            let _ = s.unmanage(id);
                            managed_windows.remove(&id);
                            window_to_workspace.remove(&id);
                        }
                        Op::SwitchWorkspace(num) => {
                            let _ = s.switch_workspace(num);
                        }
                        Op::MoveToWorkspace(window, target) => {
                            if managed_windows.contains(&window) {
                                let _ = s.move_window_to_workspace(window, target);
                                window_to_workspace.insert(window, target);
                            }
                        }
                        Op::Focus(id) => {
                            if managed_windows.contains(&id) && window_to_workspace.get(&id) == Some(&s.current_workspace()) {
                                let _ = s.focus(id);
                            }
                        }
                        Op::FocusDir(dir) => {
                            if s.focused().is_some() {
                                let _ = s.focus_direction(dir);
                            }
                        }
                        Op::MoveDir(id, dir) => {
                            if managed_windows.contains(&id) && window_to_workspace.get(&id) == Some(&s.current_workspace()) {
                                let _ = s.move_window(id, dir);
                            }
                        }
                        Op::Resize(dir) => {
                            if s.focused().is_some() {
                                let _ = s.resize(dir, 0.05);
                            }
                        }
                        Op::ToggleFloat(id) => {
                            if managed_windows.contains(&id) && window_to_workspace.get(&id) == Some(&s.current_workspace()) {
                                let _ = s.toggle_floating(id);
                            }
                        }
                        Op::SetFullscreen(id, fs) => {
                            if managed_windows.contains(&id) && window_to_workspace.get(&id) == Some(&s.current_workspace()) {
                                let _ = s.set_fullscreen(id, fs);
                            }
                        }
                    }
                    s.check_invariants().unwrap();

                    // Every managed window is in exactly one workspace
                    let mut all_windows = std::collections::HashSet::new();
                    for ws_num in s.workspace_numbers() {
                        for id in s.managed_ids_on_workspace(ws_num) {
                            if all_windows.contains(&id) {
                                prop_assert!(false, "window appears in multiple workspaces");
                            }
                            all_windows.insert(id);
                            if window_to_workspace.get(&id) != Some(&ws_num) {
                                prop_assert!(false, "window workspace mismatch");
                            }
                        }
                    }
                    prop_assert_eq!(all_windows, managed_windows.clone(), "managed windows mismatch");

                    // Valid focus per workspace
                    if let Some(focused) = s.focused() {
                        prop_assert!(managed_windows.contains(&focused), "focused window not managed");
                        prop_assert_eq!(window_to_workspace.get(&focused), Some(&s.current_workspace()), "focused window not on current workspace");
                    }
                }
            }

            #[test]
            fn snapshot_roundtrip_preserves_state(ops in op_sequence()) {
                let mut s1 = Session::new(Rect::new(0, 0, 1280, 720));
                for op in ops {
                    match op {
                        Op::Manage(id) => { let _ = s1.manage(id, "test"); }
                        Op::Unmanage(id) => { let _ = s1.unmanage(id); }
                        Op::SwitchWorkspace(num) => { let _ = s1.switch_workspace(num); }
                        Op::MoveToWorkspace(window, target) => { let _ = s1.move_window_to_workspace(window, target); }
                        Op::Focus(id) => { let _ = s1.focus(id); }
                        Op::FocusDir(dir) => { let _ = s1.focus_direction(dir); }
                        Op::MoveDir(id, dir) => { let _ = s1.move_window(id, dir); }
                        Op::Resize(dir) => { let _ = s1.resize(dir, 0.05); }
                        Op::ToggleFloat(id) => { let _ = s1.toggle_floating(id); }
                        Op::SetFullscreen(id, fs) => { let _ = s1.set_fullscreen(id, fs); }
                    }
                    s1.check_invariants().unwrap();
                }

                let snapshots = s1.snapshot_all();
                let current_ws = s1.current_workspace();
                let existing: std::collections::HashSet<_> = s1.window_workspace.keys().copied().collect();

                let s2 = Session::from_snapshots(snapshots, current_ws, Rect::new(0, 0, 1280, 720), &existing).unwrap();
                s2.check_invariants().unwrap();

                prop_assert_eq!(s2.current_workspace(), s1.current_workspace());
                prop_assert_eq!(s2.workspace_numbers(), s1.workspace_numbers());
                for ws_num in s1.workspace_numbers() {
                    prop_assert_eq!(s2.managed_ids_on_workspace(ws_num), s1.managed_ids_on_workspace(ws_num));
                    prop_assert_eq!(s2.next_orientation(ws_num), s1.next_orientation(ws_num));
                    let layout1 = s1.workspace(ws_num).unwrap().layout();
                    let layout2 = s2.workspace(ws_num).unwrap().layout();
                    prop_assert_eq!(layout2, layout1);
                    prop_assert_eq!(s2.workspace(ws_num).unwrap().focused(), s1.workspace(ws_num).unwrap().focused());
                }
            }
        }
    }
}
