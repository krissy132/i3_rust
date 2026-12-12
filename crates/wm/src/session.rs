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
//!
//! It performs **no I/O** and knows **nothing about X11**, so the whole
//! manage/unmanage/focus/tiling logic is unit-testable on any platform. The
//! X11 backend (`x11.rs`) is a thin layer that calls these methods and applies
//! the returned rects to the real server.

use std::collections::HashMap;

use i3neu_wm_core::{CoreError, Direction, Orientation, Rect, Tree, WindowId};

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

/// The tiling session for the (single, Phase 1b) workspace.
#[derive(Debug, Clone)]
pub struct Session {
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
}

impl Default for Session {
    fn default() -> Self {
        Self::new(Rect::default())
    }
}

impl Session {
    /// A new session tiling the given screen area, with no windows yet.
    pub fn new(screen: Rect) -> Self {
        Self {
            tree: Tree::with_screen(screen),
            titles: HashMap::new(),
            next_orientation: Orientation::Vertical,
        }
    }

    /// A session around an already restored tree (crash recovery).
    ///
    /// `next_orientation` comes from the persisted session state so the
    /// alternating split rhythm continues where it stopped. Titles are not
    /// persisted: the caller reads them from the display server and calls
    /// [`Session::set_title`] for every managed window.
    pub fn restored(tree: Tree, next_orientation: Orientation) -> Self {
        Self {
            tree,
            titles: HashMap::new(),
            next_orientation,
        }
    }

    /// The underlying tree, for snapshots.
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Orientation that the next window insertion will use.
    pub fn next_orientation(&self) -> Orientation {
        self.next_orientation
    }

    /// The screen area currently being tiled.
    pub fn screen(&self) -> Rect {
        self.tree.screen()
    }

    /// Change the tiled screen area (e.g. after a resolution change).
    ///
    /// The tree structure and focus are preserved; only the derived geometry
    /// changes (rects are computed from the screen on demand).
    pub fn set_screen(&mut self, screen: Rect) {
        self.tree.set_screen(screen);
    }

    // ------------------------------------------------------------------
    // Window lifecycle
    // ------------------------------------------------------------------

    /// Start managing a window: insert it into the layout and record its title.
    ///
    /// Returns [`CoreError::DuplicateWindow`] if the window is already managed
    /// (callers should tolerate that — a stray `MapRequest` for a window we
    /// already track must not break the WM).
    pub fn manage(&mut self, id: u32, title: impl Into<String>) -> Result<(), CoreError> {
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
        Ok(())
    }

    /// Stop managing a window: remove it from the layout and forget its title.
    ///
    /// Returns [`CoreError::WindowNotFound`] if the window was not managed
    /// (callers should tolerate that — `UnmapNotify`/`DestroyNotify` can race
    /// with each other).
    pub fn unmanage(&mut self, id: u32) -> Result<(), CoreError> {
        self.titles.remove(&id);
        self.tree.close(WindowId(id))
    }

    /// Update the title of a managed window. No-op if it is not managed.
    pub fn set_title(&mut self, id: u32, title: impl Into<String>) {
        if self.is_managed(id) {
            self.titles.insert(id, title.into());
        }
    }

    /// The title of a managed window, if any.
    pub fn title(&self, id: u32) -> Option<&str> {
        self.titles.get(&id).map(String::as_str)
    }

    /// True if the window is currently managed.
    ///
    /// The tree is the source of truth: a restored session has no title map
    /// yet, but its windows are managed from the moment the snapshot is
    /// rebuilt.
    pub fn is_managed(&self, id: u32) -> bool {
        self.tree.contains_window(WindowId(id))
    }

    // ------------------------------------------------------------------
    // Focus and navigation
    // ------------------------------------------------------------------

    /// The focused window, if any.
    pub fn focused(&self) -> Option<u32> {
        self.tree.focused_window().map(|w| w.0)
    }

    /// Focus a managed window.
    pub fn focus(&mut self, id: u32) -> Result<(), CoreError> {
        self.tree.focus_window(WindowId(id))
    }

    /// Move focus to the nearest window in the given direction.
    pub fn focus_direction(&mut self, direction: Direction) -> Result<(), CoreError> {
        self.tree.focus_direction(direction)
    }

    /// Move a window towards the given direction (swaps it with the nearest
    /// window there). Focus follows the moved window.
    pub fn move_window(&mut self, id: u32, direction: Direction) -> Result<(), CoreError> {
        self.tree.move_window(WindowId(id), direction)
    }

    /// Resize the container holding the focused window by `delta`.
    pub fn resize(&mut self, direction: Direction, delta: f64) -> Result<(), CoreError> {
        self.tree.resize(direction, delta)
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    /// All managed window ids, in tree order.
    pub fn managed_ids(&self) -> Vec<u32> {
        self.tree.windows().into_iter().map(|w| w.0).collect()
    }

    /// The layout to apply: `(window id, rect)` in tree order.
    ///
    /// The backend feeds this straight to `configure_window` after every
    /// change; rects are always derived from the current structure, so they can
    /// never drift out of sync.
    pub fn layout(&self) -> Vec<(u32, Rect)> {
        self.tree
            .rects()
            .into_iter()
            .map(|(w, r)| (w.0, r))
            .collect()
    }

    /// The tiled rect of a single managed window, if any.
    pub fn rect(&self, id: u32) -> Option<Rect> {
        self.layout()
            .into_iter()
            .find(|(window, _)| *window == id)
            .map(|(_, rect)| rect)
    }

    /// Verify all layout invariants (no cycles, no duplicate/lost windows,
    /// focus valid). Cheap; safe to call after every mutation in debug builds.
    pub fn check_invariants(&self) -> Result<(), CoreError> {
        self.tree.check_invariants()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session::new(Rect::new(0, 0, 1000, 800))
    }

    #[test]
    fn new_session_is_empty() {
        let s = session();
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
        // The single window tiles the whole screen.
        assert_eq!(s.layout(), vec![(101, Rect::new(0, 0, 1000, 800))]);
        s.check_invariants().unwrap();
    }

    #[test]
    fn second_window_splits_and_steals_focus() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        assert_eq!(s.managed_ids(), vec![1, 2]);
        // Focus moves to the newest window.
        assert_eq!(s.focused(), Some(2));
        // First insert is horizontal: the two windows sit side by side.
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
        // a is the left half; b and c stack in the right half.
        assert_eq!(layout[0], (1, Rect::new(0, 0, 500, 800)));
        assert_eq!(layout[1], (2, Rect::new(500, 0, 500, 400)));
        assert_eq!(layout[2], (3, Rect::new(500, 400, 500, 400)));
        s.check_invariants().unwrap();
    }

    #[test]
    fn manage_is_idempotent_for_title_refresh() {
        let mut s = session();
        s.manage(1, "old").unwrap();
        // A stray duplicate MapRequest must not error or duplicate the window.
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
        let snapshot = original.tree().snapshot();

        let tree = Tree::from_snapshot(&snapshot, Rect::new(0, 0, 1000, 800)).unwrap();
        let mut restored = Session::restored(tree, Orientation::Horizontal);

        // The tree is canonical: both windows count as managed even though
        // titles are read from the display server afterwards.
        assert!(restored.is_managed(1));
        assert!(restored.is_managed(2));
        assert_eq!(restored.managed_ids(), vec![1, 2]);
        assert_eq!(restored.title(1), None);

        // The adoption path re-reports titles through manage/set_title.
        restored.manage(1, "a").unwrap();
        restored.manage(2, "b").unwrap();
        assert_eq!(restored.title(1), Some("a"));
        assert_eq!(restored.managed_ids(), vec![1, 2]);
        restored.check_invariants().unwrap();
    }

    #[test]
    fn unmanage_removes_window_and_moves_focus() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        s.manage(3, "c").unwrap();
        s.focus(2).unwrap();
        // Remove the focused window; focus moves to a remaining window.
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
        // Unmanaging an unknown window is an error from Session, but a benign
        // one the backend logs and ignores.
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
        // 1 is left, 2 is right. Move 1 right: they swap.
        s.move_window(1, Direction::Right).unwrap();
        let layout = s.layout();
        // The window ids keep their tree slots; 1 now occupies the right rect.
        assert_eq!(layout[0], (2, Rect::new(0, 0, 500, 800)));
        assert_eq!(layout[1], (1, Rect::new(500, 0, 500, 800)));
        s.check_invariants().unwrap();
    }

    #[test]
    fn resize_changes_split_percent() {
        let mut s = session();
        s.manage(1, "a").unwrap();
        s.manage(2, "b").unwrap();
        // Focus moves to 2 on manage; resize grows the focused window's side,
        // so focus the left window to grow its share.
        s.focus(1).unwrap();
        // Grow the left window's share.
        s.resize(Direction::Right, 0.2).unwrap();
        let layout = s.layout();
        // 50% + 20% = 70% of 1000 = 700 for the first window.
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
        // Total tiled area equals the screen area (no gaps, no overlaps).
        let total: u64 = layout.iter().map(|(_, r)| r.area()).sum();
        assert_eq!(total, s.screen().area());
    }

    #[test]
    fn deep_chains_never_produce_zero_sized_windows() {
        // Regression guard: focus follows the newest managed window, so a long
        // chain of manage() calls keeps splitting ever-smaller leaves. No
        // window may end up with a zero-sized (invisible) rect.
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
        // Rects now reflect the new screen.
        assert_eq!(s.layout()[0], (1, Rect::new(0, 0, 960, 1080)));
        s.check_invariants().unwrap();
    }
}
