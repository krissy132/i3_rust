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

/// The tiling session state for one workspace.
#[derive(Debug, Clone)]
pub struct WorkspaceState {
    tree: Tree,
    /// Window id → title. Populated lazily by `manage`/`set_title`; a restored
    /// session starts with none because titles are not persisted.
    titles: HashMap<u32, String>,
    /// Orientation for the next `manage`: alternates so consecutive windows
    /// tile into a balanced binary tree (H, V, H, V, …).
    ///
    /// The very first window becomes the tree root — its orientation is
    /// irrelevant — so this starts at `Vertical`: the first *actual* split
    /// (when the second window arrives) is then `Horizontal`, and the
    /// orientation alternates from there.
    next_orientation: Orientation,
    /// Set of floating window ids on this workspace.
    floating: HashSet<u32>,
    /// Floating window geometries (position + size) for windows currently floating.
    /// This is persisted so floating windows restore to their position/size after restart.
    floating_geometry: HashMap<u32, Rect>,
    /// Set of fullscreen window ids on this workspace.
    fullscreen: HashSet<u32>,
    /// Saved geometry of windows before they entered fullscreen (for restoration).
    fullscreen_saved_geometry: HashMap<u32, Rect>,
    /// Reserved space for docks/panels (struts).
    struts: Struts,
    /// The currently focused window on this workspace (tiled, floating, or fullscreen).
    /// This is independent of the tree's internal focus, which only tracks tiled windows.
    focused: Option<u32>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new(Rect::default())
    }
}

impl WorkspaceState {
    /// A new workspace state tiling the given screen area, with no windows yet.
    pub(crate) fn new(screen: Rect) -> Self {
        Self {
            tree: Tree::with_screen(screen),
            titles: HashMap::new(),
            next_orientation: Orientation::Vertical,
            floating: HashSet::new(),
            floating_geometry: HashMap::new(),
            fullscreen: HashSet::new(),
            fullscreen_saved_geometry: HashMap::new(),
            struts: Struts::default(),
            focused: None,
        }
    }

    /// A workspace state around an already restored tree (crash recovery).
    pub fn restored(tree: Tree, next_orientation: Orientation) -> Self {
        let focused = tree.focused_window().map(|w| w.0);
        Self {
            tree,
            titles: HashMap::new(),
            next_orientation,
            floating: HashSet::new(),
            floating_geometry: HashMap::new(),
            fullscreen: HashSet::new(),
            fullscreen_saved_geometry: HashMap::new(),
            struts: Struts::default(),
            focused,
        }
    }

    /// Restore floating window state from persisted data.
    /// Only restores floating state for windows that exist in the tree.
    pub fn restore_floating(&mut self, floating_windows: HashMap<u32, Rect>) {
        for (window, rect) in floating_windows {
            if self.tree.contains_window(WindowId(window)) {
                self.floating.insert(window);
                self.floating_geometry.insert(window, rect);
            }
        }
    }

    /// Restore fullscreen window state from persisted data.
    /// Only restores fullscreen state for windows that exist in the tree.
    pub fn restore_fullscreen(&mut self, fullscreen_windows: HashMap<u32, Rect>) {
        for (window, rect) in fullscreen_windows {
            if self.tree.contains_window(WindowId(window)) {
                self.fullscreen.insert(window);
                self.fullscreen_saved_geometry.insert(window, rect);
            }
        }
    }

    /// The underlying tree, for snapshots.
    pub(crate) fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Orientation that the next window insertion will use.
    pub fn next_orientation(&self) -> Orientation {
        self.next_orientation
    }

    /// The screen area currently being tiled (without struts).
    pub fn screen(&self) -> Rect {
        self.tree.screen()
    }

    /// The available area for tiling (screen minus struts).
    pub fn tiling_area(&self) -> Rect {
        self.struts.apply(self.tree.screen())
    }

    /// Change the tiled screen area (e.g. after a resolution change).
    pub(crate) fn set_screen(&mut self, screen: Rect) {
        self.tree.set_screen(screen);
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

    /// Start managing a window: insert it into the layout and record its title.
    pub(crate) fn manage(&mut self, id: u32, title: impl Into<String>) -> Result<(), CoreError> {
        let title = title.into();
        if self.is_managed(id) {
            // Already managed: refresh the title and treat as success. This is
            // the normal startup path for a window that was restored from a
            // snapshot (the tree is canonical, titles are not persisted).
            self.titles.insert(id, title);
            return Ok(());
        }
        let orientation = self.next_orientation;
        self.next_orientation = match orientation {
            Orientation::Horizontal => Orientation::Vertical,
            Orientation::Vertical => Orientation::Horizontal,
        };
        self.tree.insert_window(WindowId(id), orientation)?;
        self.titles.insert(id, title);
        // New window becomes focused
        self.focused = Some(id);
        Ok(())
    }

    /// Stop managing a window: remove it from the layout and forget its title.
    pub(crate) fn unmanage(&mut self, id: u32) -> Result<(), CoreError> {
        self.titles.remove(&id);
        self.floating.remove(&id);
        self.floating_geometry.remove(&id);
        self.fullscreen.remove(&id);
        self.fullscreen_saved_geometry.remove(&id);
        // tree.close always moves focus to a sibling (if any), so sync our focus
        self.tree.close(WindowId(id))?;
        self.focused = self.tree.focused_window().map(|w| w.0);
        Ok(())
    }

    /// Update the title of a managed window. No-op if it is not managed.
    pub(crate) fn set_title(&mut self, id: u32, title: impl Into<String>) {
        if self.is_managed(id) {
            self.titles.insert(id, title.into());
        }
    }

    /// The title of a managed window, if any.
    pub fn title(&self, id: u32) -> Option<&str> {
        self.titles.get(&id).map(String::as_str)
    }

    /// True if the window is currently managed (tiled or floating).
    pub fn is_managed(&self, id: u32) -> bool {
        self.tree.contains_window(WindowId(id)) || self.floating.contains(&id)
    }

    /// True if the window is currently floating.
    pub fn is_floating(&self, id: u32) -> bool {
        self.floating.contains(&id)
    }

    /// Toggle the floating state of a managed window.
    /// Floating windows stay in the tiling tree but are excluded from layout.
    /// Their geometry is stored separately while floating.
    pub fn toggle_floating(&mut self, id: u32) -> Result<(), CoreError> {
        if !self.is_managed(id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        let becoming_floating = !self.floating.contains(&id);
        let was_focused = self.focused == Some(id);
        if becoming_floating {
            // Store current tiled geometry as floating geometry
            if let Ok(rect) = self.tree.rect_of(WindowId(id)) {
                self.floating_geometry.insert(id, rect);
            }
            // Remove from tree so it doesn't affect layout of other windows
            self.tree.close(WindowId(id))?;
            self.floating.insert(id);
            // Restore focus to this window (tree.close moves focus to sibling)
            if was_focused {
                self.focused = Some(id);
            }
        } else {
            // Becoming tiled: re-insert into tree at the end (next orientation)
            self.floating.remove(&id);
            self.floating_geometry.remove(&id);
            let orientation = self.next_orientation;
            self.next_orientation = match orientation {
                Orientation::Horizontal => Orientation::Vertical,
                Orientation::Vertical => Orientation::Horizontal,
            };
            self.tree.insert_window(WindowId(id), orientation)?;
            // The inserted window becomes focused in the tree
            if was_focused {
                self.focused = Some(id);
            }
        }
        Ok(())
    }

    /// Set the floating state of a managed window.
    pub fn set_floating(&mut self, id: u32, floating: bool) -> Result<(), CoreError> {
        if !self.is_managed(id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        let was_floating = self.floating.contains(&id);
        let was_focused = self.focused == Some(id);
        if floating && !was_floating {
            // Store current tiled geometry as floating geometry
            if let Ok(rect) = self.tree.rect_of(WindowId(id)) {
                self.floating_geometry.insert(id, rect);
            }
            // Remove from tree so it doesn't affect layout of other windows
            self.tree.close(WindowId(id))?;
            self.floating.insert(id);
            // Restore focus to this window
            if was_focused {
                self.focused = Some(id);
            }
        } else if !floating && was_floating {
            // Becoming tiled: re-insert into tree at the end
            self.floating.remove(&id);
            self.floating_geometry.remove(&id);
            let orientation = self.next_orientation;
            self.next_orientation = match orientation {
                Orientation::Horizontal => Orientation::Vertical,
                Orientation::Vertical => Orientation::Horizontal,
            };
            self.tree.insert_window(WindowId(id), orientation)?;
            if was_focused {
                self.focused = Some(id);
            }
        }
        Ok(())
    }

    /// True if the window is currently fullscreen.
    pub fn is_fullscreen(&self, id: u32) -> bool {
        self.fullscreen.contains(&id)
    }

    /// Toggle the fullscreen state of a managed window.
    /// When entering fullscreen, saves the current geometry and makes the window fill the screen.
    /// When exiting fullscreen, restores the saved geometry.
    pub fn toggle_fullscreen(&mut self, id: u32) -> Result<(), CoreError> {
        if !self.is_managed(id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        let becoming_fullscreen = !self.fullscreen.contains(&id);
        if becoming_fullscreen {
            // Save current geometry before fullscreen
            if let Some(rect) = self.rect(id) {
                self.fullscreen_saved_geometry.insert(id, rect);
            }
            self.fullscreen.insert(id);
        } else {
            // Exiting fullscreen: restore saved geometry
            self.fullscreen.remove(&id);
            self.fullscreen_saved_geometry.remove(&id);
        }
        Ok(())
    }

    /// Set the fullscreen state of a managed window.
    pub fn set_fullscreen(&mut self, id: u32, fullscreen: bool) -> Result<(), CoreError> {
        if !self.is_managed(id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        let was_fullscreen = self.fullscreen.contains(&id);
        if fullscreen && !was_fullscreen {
            // Save current geometry before fullscreen
            if let Some(rect) = self.rect(id) {
                self.fullscreen_saved_geometry.insert(id, rect);
            }
            self.fullscreen.insert(id);
        } else if !fullscreen && was_fullscreen {
            // Exiting fullscreen: restore saved geometry
            self.fullscreen.remove(&id);
            self.fullscreen_saved_geometry.remove(&id);
        }
        Ok(())
    }

    /// Get the saved geometry for a fullscreen window (if any).
    pub fn fullscreen_saved_geometry(&self, id: u32) -> Option<Rect> {
        self.fullscreen_saved_geometry.get(&id).copied()
    }

    /// The focused window, if any.
    pub fn focused(&self) -> Option<u32> {
        self.focused
    }

    /// Focus a managed window (tiled, floating, or fullscreen).
    pub(crate) fn focus(&mut self, id: u32) -> Result<(), CoreError> {
        if !self.is_managed(id) {
            return Err(CoreError::WindowNotFound(WindowId(id)));
        }
        // If the window is tiled, also update the tree's focus
        if self.tree.contains_window(WindowId(id)) {
            self.tree.focus_window(WindowId(id))?;
        }
        self.focused = Some(id);
        Ok(())
    }

    /// Move focus to the nearest window in the given direction.
    pub(crate) fn focus_direction(&mut self, direction: Direction) -> Result<(), CoreError> {
        self.tree.focus_direction(direction)?;
        if let Some(focused) = self.tree.focused_window() {
            self.focused = Some(focused.0);
        }
        Ok(())
    }

    /// Move a window towards the given direction (swaps it with the nearest
    /// window there). Focus follows the moved window.
    pub(crate) fn move_window(&mut self, id: u32, direction: Direction) -> Result<(), CoreError> {
        self.tree.move_window(WindowId(id), direction)
    }

    /// Resize the container holding the focused window by `delta`.
    pub(crate) fn resize(&mut self, direction: Direction, delta: f64) -> Result<(), CoreError> {
        self.tree.resize(direction, delta)
    }

    /// All managed window ids (tiled and floating), in tree order with floating windows appended.
    pub fn managed_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.tree.windows().into_iter().map(|w| w.0).collect();
        // Add floating window IDs that might not be in the tree (shouldn't happen now, but for safety)
        for id in &self.floating {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        ids
    }

    /// The layout to apply: `(window id, rect)` in tree order.
    /// Floating windows use their stored floating geometry instead of the tree's calculated rect.
    /// Fullscreen windows use the full screen area.
    pub fn layout(&self) -> Vec<(u32, Rect)> {
        let mut result = Vec::new();
        let screen = self.tree.screen();
        // Add tiled windows
        for (w, r) in self.tree.rects() {
            let id = w.0;
            if !self.floating.contains(&id) && !self.fullscreen.contains(&id) {
                result.push((id, r));
            }
        }
        // Add floating windows with their stored geometry
        for (window, &rect) in &self.floating_geometry {
            result.push((*window, rect));
        }
        // Add fullscreen windows with full screen geometry
        for id in &self.fullscreen {
            result.push((*id, screen));
        }
        result
    }

    /// The rect of a managed window (tiled, floating, or fullscreen).
    pub fn rect(&self, id: u32) -> Option<Rect> {
        // Check fullscreen first (fullscreen windows fill the screen)
        if self.fullscreen.contains(&id) {
            return Some(self.tree.screen());
        }
        // Check floating geometry
        if let Some(&rect) = self.floating_geometry.get(&id) {
            return Some(rect);
        }
        // Fall back to tiled rect
        self.tree.rect_of(WindowId(id)).ok()
    }

    /// Get the floating geometry of a window, if it's floating.
    pub fn floating_geometry(&self, id: u32) -> Option<Rect> {
        self.floating_geometry.get(&id).copied()
    }

    /// Get all floating windows with their geometries.
    pub fn floating_windows(&self) -> HashMap<u32, Rect> {
        self.floating
            .iter()
            .filter_map(|id| self.floating_geometry.get(id).map(|rect| (*id, *rect)))
            .collect()
    }

    /// Get all fullscreen windows with their saved geometries.
    pub fn fullscreen_windows(&self) -> HashMap<u32, Rect> {
        self.fullscreen
            .iter()
            .filter_map(|id| {
                self.fullscreen_saved_geometry
                    .get(id)
                    .map(|rect| (*id, *rect))
            })
            .collect()
    }

    /// Verify all layout invariants (no cycles, no duplicate/lost windows,
    /// focus valid). Cheap; safe to call after every mutation in debug builds.
    pub fn check_invariants(&self) -> Result<(), CoreError> {
        self.tree.check_invariants()
    }

    /// A snapshot of this workspace's tree.
    pub(crate) fn snapshot(&self) -> i3neu_wm_core::TreeSnapshot {
        self.tree.snapshot()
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
    /// None means the workspace uses the default screen.
    workspace_monitors: HashMap<u32, usize>,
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
        }
    }

    /// A session around already restored workspaces (crash recovery).
    pub fn restored(workspaces: HashMap<u32, WorkspaceState>, current_workspace: u32) -> Self {
        Self {
            workspaces,
            current_workspace,
            workspace_monitors: HashMap::new(),
        }
    }

    /// Get a mutable reference to the current workspace.
    fn current_mut(&mut self) -> &mut WorkspaceState {
        self.workspaces
            .entry(self.current_workspace)
            .or_insert_with(|| WorkspaceState::new(Rect::default()))
    }

    /// Get a reference to the current workspace.
    fn current(&self) -> &WorkspaceState {
        self.workspaces
            .get(&self.current_workspace)
            .expect("current_workspace invariant: workspace must exist")
    }

    /// Get a mutable reference to a workspace, creating it if it doesn't exist.
    fn workspace_mut(&mut self, number: u32) -> &mut WorkspaceState {
        // Use the default screen (first workspace's screen) as fallback
        let screen = self
            .workspaces
            .get(&1)
            .map(|ws| ws.screen())
            .unwrap_or_default();
        self.workspaces
            .entry(number)
            .or_insert_with(|| WorkspaceState::new(screen))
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
            .filter(|(num, ws)| !ws.tree().is_empty() || **num == self.current_workspace)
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

    /// Change the tiled screen area for all workspaces not assigned to a monitor.
    /// Workspaces with an explicit monitor assignment keep their monitor's rect.
    pub fn set_screen(&mut self, screen: Rect) {
        for (num, ws) in self.workspaces.iter_mut() {
            if !self.workspace_monitors.contains_key(num) {
                ws.set_screen(screen);
            }
        }
    }

    /// Set the screen rect for a specific workspace (for multi-monitor).
    /// This overrides the default screen for that workspace.
    pub fn set_workspace_screen(&mut self, number: u32, screen: Rect) {
        if let Some(ws) = self.workspaces.get_mut(&number) {
            ws.set_screen(screen);
        } else {
            // Create workspace with the given screen
            self.workspaces.insert(number, WorkspaceState::new(screen));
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
    /// The workspace will use the monitor's rect (set via `set_workspace_screen`).
    pub fn set_workspace_monitor(&mut self, number: u32, monitor_index: usize) {
        self.workspace_monitors.insert(number, monitor_index);
    }

    /// Get the monitor index assigned to a workspace, if any.
    pub fn workspace_monitor(&self, number: u32) -> Option<usize> {
        self.workspace_monitors.get(&number).copied()
    }

    /// Switch to a different workspace. Returns the number of the previously
    /// visible workspace.
    pub fn switch_workspace(&mut self, number: u32) -> u32 {
        let previous = self.current_workspace;
        if number != previous {
            // Ensure the workspace exists (created lazily on first access) using
            // the current screen size before we switch the current workspace.
            let _ = self.workspace_mut(number);
            self.current_workspace = number;
        }
        previous
    }

    // ------------------------------------------------------------------
    // Window lifecycle
    // ------------------------------------------------------------------

    /// Start managing a window: insert it into the current workspace's layout
    /// and record its title. If the window is already managed (on any workspace),
    /// only the title is refreshed on the current workspace.
    pub fn manage(&mut self, id: u32, title: impl Into<String>) -> Result<(), CoreError> {
        let title = title.into();
        if self.is_managed(id) {
            // Already managed somewhere: refresh the title on the current workspace.
            self.current_mut().set_title(id, title);
            return Ok(());
        }
        self.current_mut().manage(id, title)
    }

    /// Stop managing a window: remove it from whatever workspace it's in and
    /// forget its title.
    pub fn unmanage(&mut self, id: u32) -> Result<(), CoreError> {
        // Find which workspace the window is in
        if let Some(ws) = self.workspaces.values_mut().find(|ws| ws.is_managed(id)) {
            ws.unmanage(id)
        } else {
            Err(CoreError::WindowNotFound(WindowId(id)))
        }
    }

    /// Update the title of a managed window. No-op if it is not managed.
    pub fn set_title(&mut self, id: u32, title: impl Into<String>) {
        if let Some(ws) = self.workspaces.values_mut().find(|ws| ws.is_managed(id)) {
            ws.set_title(id, title);
        }
    }

    /// The title of a managed window, if any.
    pub fn title(&self, id: u32) -> Option<&str> {
        self.workspaces.values().find_map(|ws| ws.title(id))
    }

    /// True if the window is currently managed (in any workspace).
    pub fn is_managed(&self, id: u32) -> bool {
        self.workspaces.values().any(|ws| ws.is_managed(id))
    }

    /// True if the window is currently floating (in any workspace).
    pub fn is_floating(&self, id: u32) -> bool {
        self.workspaces.values().any(|ws| ws.is_floating(id))
    }

    /// Toggle the floating state of a managed window (on whatever workspace it is on).
    pub fn toggle_floating(&mut self, id: u32) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).toggle_floating(id)
    }

    /// Set the floating state of a managed window (on whatever workspace it is on).
    pub fn set_floating(&mut self, id: u32, floating: bool) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).set_floating(id, floating)
    }

    /// True if the window is currently fullscreen (in any workspace).
    pub fn is_fullscreen(&self, id: u32) -> bool {
        self.workspaces.values().any(|ws| ws.is_fullscreen(id))
    }

    /// Toggle the fullscreen state of a managed window (on whatever workspace it is on).
    pub fn toggle_fullscreen(&mut self, id: u32) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).toggle_fullscreen(id)
    }

    /// Set the fullscreen state of a managed window (on whatever workspace it is on).
    pub fn set_fullscreen(&mut self, id: u32, fullscreen: bool) -> Result<(), CoreError> {
        let ws_num = self
            .window_workspace(id)
            .ok_or(CoreError::WindowNotFound(WindowId(id)))?;
        self.workspace_mut(ws_num).set_fullscreen(id, fullscreen)
    }

    /// The workspace number a window is on, if managed.
    pub fn window_workspace(&self, id: u32) -> Option<u32> {
        self.workspaces
            .iter()
            .find(|(_, ws)| ws.is_managed(id))
            .map(|(num, _)| *num)
    }

    // ------------------------------------------------------------------
    // Focus and navigation
    // ------------------------------------------------------------------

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

    /// Move a window towards the given direction (swaps it with the nearest
    /// window there). Focus follows the moved window.
    pub fn move_window(&mut self, id: u32, direction: Direction) -> Result<(), CoreError> {
        self.current_mut().move_window(id, direction)
    }

    /// Resize the container holding the focused window by `delta`.
    pub fn resize(&mut self, direction: Direction, delta: f64) -> Result<(), CoreError> {
        self.current_mut().resize(direction, delta)
    }

    /// Move the focused window to a different workspace.
    pub fn move_window_to_workspace(&mut self, window: u32, target: u32) -> Result<(), CoreError> {
        // Find the source workspace
        let source_ws_num = self
            .workspaces
            .iter()
            .find(|(_, ws)| ws.is_managed(window))
            .map(|(num, _)| *num);
        let source_ws_num = match source_ws_num {
            Some(n) => n,
            None => return Err(CoreError::WindowNotFound(WindowId(window))),
        };

        // Get the window's title and floating state before removing it
        let title = self
            .workspaces
            .get(&source_ws_num)
            .expect("source workspace must exist")
            .title(window)
            .map(|s| s.to_owned());
        let was_floating = self
            .workspaces
            .get(&source_ws_num)
            .map(|ws| ws.is_floating(window))
            .unwrap_or(false);
        let floating_geom = self
            .workspaces
            .get(&source_ws_num)
            .and_then(|ws| ws.floating_geometry(window));

        // Remove from source workspace
        self.workspaces
            .get_mut(&source_ws_num)
            .expect("source workspace must exist")
            .unmanage(window)?;

        // Add to target workspace
        self.workspace_mut(target)
            .manage(window, title.unwrap_or_default())?;

        // Restore floating state if it was floating
        if was_floating && let Some(geom) = floating_geom {
            self.workspace_mut(target).set_floating(window, true)?;
            // Update the floating geometry to the preserved one
            if let Some(ws) = self.workspaces.get_mut(&target) {
                ws.floating_geometry.insert(window, geom);
            }
        }

        Ok(())
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    /// All managed window ids on the current workspace, in tree order.
    pub fn managed_ids(&self) -> Vec<u32> {
        self.current().managed_ids()
    }

    /// All managed window ids on a specific workspace, in tree order.
    pub fn managed_ids_on_workspace(&self, number: u32) -> Vec<u32> {
        self.workspace(number)
            .map(|ws| ws.managed_ids())
            .unwrap_or_default()
    }

    /// The layout to apply on the current workspace: `(window id, rect)` in tree order.
    pub fn layout(&self) -> Vec<(u32, Rect)> {
        self.current().layout()
    }

    /// The tiled rect of a single managed window on the current workspace, if any.
    pub fn rect(&self, id: u32) -> Option<Rect> {
        self.current().rect(id)
    }

    /// The tiled rect of a single managed window on any workspace, if any.
    pub fn rect_any(&self, id: u32) -> Option<Rect> {
        if let Some(ws) = self.workspaces.values().find(|ws| ws.is_managed(id)) {
            ws.rect(id)
        } else {
            None
        }
    }

    /// Verify all layout invariants for all workspaces.
    pub fn check_invariants(&self) -> Result<(), CoreError> {
        for ws in self.workspaces.values() {
            ws.check_invariants()?;
        }
        Ok(())
    }

    /// Get a snapshot of all workspaces for persistence.
    pub fn snapshot_all(&self) -> HashMap<u32, i3neu_wm_core::TreeSnapshot> {
        self.workspaces
            .iter()
            .map(|(num, ws)| (*num, ws.snapshot()))
            .collect()
    }

    /// Get the next_orientation for a specific workspace.
    pub fn next_orientation(&self, number: u32) -> Orientation {
        self.workspace(number)
            .map(|ws| ws.next_orientation())
            .unwrap_or(Orientation::Vertical)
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
    fn orientations_alternate_across_inserts() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap(); // horizontal split (1 | 2)
        s.manage(3, "c").unwrap(); // vertical split (below b)
        let layout = s.layout();
        assert_eq!(layout[0], (1, Rect::new(0, 0, 500, 800)));
        assert_eq!(layout[1], (2, Rect::new(500, 0, 500, 400)));
        assert_eq!(layout[2], (3, Rect::new(500, 400, 500, 400)));
        s.check_invariants().unwrap();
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
    fn restored_tree_is_managed_before_titles_are_read() {
        let mut original = session();
        original.manage(1, "a").unwrap();
        original.manage(2, "b").unwrap();
        let snapshot = original.current().snapshot();

        let tree = Tree::from_snapshot(&snapshot, Rect::new(0, 0, 1000, 800)).unwrap();
        let mut ws = WorkspaceState::restored(tree, Orientation::Horizontal);

        assert!(ws.is_managed(1));
        assert!(ws.is_managed(2));
        assert_eq!(ws.managed_ids(), vec![1, 2]);
        assert_eq!(ws.title(1), None);

        ws.manage(1, "a").unwrap();
        ws.manage(2, "b").unwrap();
        assert_eq!(ws.title(1), Some("a"));
        assert_eq!(ws.managed_ids(), vec![1, 2]);
        ws.check_invariants().unwrap();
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
        assert_eq!(layout[0], (2, Rect::new(0, 0, 500, 800)));
        assert_eq!(layout[1], (1, Rect::new(500, 0, 500, 800)));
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

    // New workspace tests
    #[test]
    fn switch_workspace_creates_new_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        let prev = s.switch_workspace(2);
        assert_eq!(prev, 1);
        assert_eq!(s.current_workspace(), 2);
        assert_eq!(s.workspace_numbers(), vec![1, 2]);
        assert!(s.managed_ids().is_empty()); // workspace 2 is empty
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
    fn move_window_to_workspace_moves_window() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.manage(3, "c").unwrap(); // on workspace 1

        s.move_window_to_workspace(2, 2).unwrap();

        assert_eq!(s.managed_ids_on_workspace(1), vec![1, 3]);
        assert_eq!(s.managed_ids_on_workspace(2), vec![2]);
        assert_eq!(s.window_workspace(2), Some(2));
        assert_eq!(s.window_workspace(1), Some(1));
        assert_eq!(s.window_workspace(3), Some(1));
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
    fn next_orientation_tracked_per_workspace() {
        let mut s = session();
        s.manage(1, "a").unwrap(); // ws1: next = Horizontal (was Vertical, flipped after insert)
        s.switch_workspace(2);
        s.manage(2, "b").unwrap(); // ws2: next = Horizontal (was Vertical, flipped after insert)
        s.switch_workspace(1);
        s.manage(3, "c").unwrap(); // ws1: next = Vertical (was Horizontal, flipped after insert)

        assert_eq!(s.next_orientation(1), Orientation::Vertical);
        assert_eq!(s.next_orientation(2), Orientation::Horizontal);
        assert_eq!(s.current_next_orientation(), Orientation::Vertical);
    }

    // Property tests using proptest
    #[cfg(test)]
    mod proptests {
        use super::*;
        use proptest::prelude::*;

        // Strategy for generating valid window IDs (non-zero u32)
        fn window_id() -> impl Strategy<Value = u32> {
            1u32..1000
        }

        // Strategy for workspace numbers (1-99)
        fn workspace_num() -> impl Strategy<Value = u32> {
            1u32..=99
        }

        // Strategy for directions
        fn direction() -> impl Strategy<Value = Direction> {
            prop_oneof![
                Just(Direction::Left),
                Just(Direction::Right),
                Just(Direction::Up),
                Just(Direction::Down),
            ]
        }

        // A sequence of operations to apply to a session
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
                            // manage() is idempotent: if the window was already managed,
                            // it stays on its original workspace and only the title is refreshed.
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
                    }
                    // Invariants must hold after every operation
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

                    // No empty non-current workspace persists
                    for ws_num in s.workspace_numbers() {
                        if ws_num != s.current_workspace()
                            && s.managed_ids_on_workspace(ws_num).is_empty()
                        {
                            prop_assert!(false, "empty non-current workspace persists");
                        }
                    }

                    // Valid focus per workspace: if current workspace has windows, focus is one of them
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
                    }
                    s1.check_invariants().unwrap();
                }

                let snapshots = s1.snapshot_all();
                let current_ws = s1.current_workspace();
                let policies: std::collections::HashMap<u32, Orientation> = s1.workspace_numbers()
                    .into_iter()
                    .map(|n| (n, s1.next_orientation(n)))
                    .collect();

                // Restore
                let mut workspaces = std::collections::HashMap::new();
                for (num, snap) in snapshots {
                    let tree = Tree::from_snapshot(&snap, Rect::new(0, 0, 1280, 720)).unwrap();
                    let next_orient = policies.get(&num).copied().unwrap_or(Orientation::Vertical);
                    workspaces.insert(num, WorkspaceState::restored(tree, next_orient));
                }
                let s2 = Session::restored(workspaces, current_ws);
                s2.check_invariants().unwrap();

                // Compare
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
