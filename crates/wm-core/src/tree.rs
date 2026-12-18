//! The window tree: an arena-based container tree with split layout.
//!
//! Design rules (see `AGENTS.md`):
//! - No X11 types, no I/O — pure data structures and functions.
//! - Index-based references: nodes live in a `Vec<Option<Node>>` arena and are
//!   referred to by `NodeId` (a `u32` index). No `Rc`/`RefCell`/lifetimes.
//! - Freed nodes become `None` tombstones; their indices are recycled from a
//!   free list.
//! - Rects are *derived* from the root on demand (`rects()`), never stored per
//!   node, so the layout can never drift out of sync with the structure.

use std::collections::HashSet;

use thiserror::Error;

use crate::rect::{
    Direction, MAX_PERCENT, MIN_PERCENT, Orientation, Rect, min_percent_for_first,
    min_split_extent, split_first_extent, split_rect,
};
use crate::snapshot::{SnapshotError, SnapshotNode, TreeSnapshot};

pub use crate::model::{NodeId, WindowId};

/// A node in the container tree.
#[derive(Debug, Clone)]
pub enum Node {
    /// A managed window (leaf).
    Leaf { window: WindowId },
    /// A split container with exactly two children. `percent` is the share of
    /// the first child (clamped to [MIN_PERCENT, MAX_PERCENT] on use).
    Split {
        orientation: Orientation,
        percent: f64,
        first: NodeId,
        second: NodeId,
    },
}

/// Errors produced by tree operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("window {} is not managed by this tree", .0.0)]
    WindowNotFound(WindowId),
    #[error("window {} is already managed", .0.0)]
    DuplicateWindow(WindowId),
    #[error("no window is focused")]
    NoFocus,
    #[error("no focus target in direction {0:?}")]
    NoFocusTarget(Direction),
    #[error("cannot resize: no split container above the focused window")]
    CannotResize,
    #[error("internal tree inconsistency")]
    InvalidTree,
    #[error("screen area exhausted: no room left for another window")]
    ScreenFull,
}

impl From<crate::container::ContainerError> for CoreError {
    fn from(error: crate::container::ContainerError) -> Self {
        use crate::container::ContainerError as C;
        use crate::layout::LayoutError;

        match error {
            C::NodeNotFound(_) => CoreError::InvalidTree,
            C::WindowNotFound(window) => CoreError::WindowNotFound(window),
            C::DuplicateWindow(window) => CoreError::DuplicateWindow(window),
            C::NoFocus => CoreError::NoFocus,
            C::NoParent | C::ShareTooSmall => CoreError::CannotResize,
            C::NotContainer(_) | C::InvalidTree => CoreError::InvalidTree,
            C::TooManyChildren { .. } | C::InsufficientShare { .. } => CoreError::ScreenFull,
            C::NoTarget(direction) => CoreError::NoFocusTarget(direction),
            C::Layout(LayoutError::AreaTooSmall) => CoreError::ScreenFull,
            C::Layout(_) => CoreError::InvalidTree,
        }
    }
}

/// The window tree for one workspace/screen.
#[derive(Debug, Clone)]
pub struct Tree {
    nodes: Vec<Option<Node>>,
    free: Vec<NodeId>,
    root: Option<NodeId>,
    focused: Option<WindowId>,
    screen: Rect,
}

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

impl Tree {
    /// An empty tree with a degenerate screen rect.
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            root: None,
            focused: None,
            screen: Rect::default(),
        }
    }

    /// An empty tree for the given screen area.
    pub fn with_screen(screen: Rect) -> Self {
        Self {
            screen,
            ..Self::new()
        }
    }

    /// The screen area being tiled.
    pub fn screen(&self) -> Rect {
        self.screen
    }

    /// Change the screen area being tiled (e.g. after a resolution change).
    ///
    /// The tree structure and focus are preserved; since rects are derived from
    /// the screen on demand, every window's geometry updates automatically.
    pub fn set_screen(&mut self, screen: Rect) {
        self.screen = screen;
    }

    /// True if no windows are managed.
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// Number of live nodes (leaves + splits).
    pub fn node_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.is_some()).count()
    }

    /// The currently focused window, if any.
    pub fn focused_window(&self) -> Option<WindowId> {
        self.focused
    }

    /// The rect of the focused window, if any.
    pub fn focused_rect(&self) -> Option<Rect> {
        let focused = self.focused?;
        self.rects()
            .into_iter()
            .find(|(w, _)| *w == focused)
            .map(|(_, r)| r)
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    /// All managed windows in tree order (depth-first, first child first).
    pub fn windows(&self) -> Vec<WindowId> {
        self.rects().into_iter().map(|(w, _)| w).collect()
    }

    /// All managed windows with their computed rects, in tree order.
    ///
    /// Rects are derived from the root and the screen area; they always match
    /// the current structure exactly.
    pub fn rects(&self) -> Vec<(WindowId, Rect)> {
        let mut out = Vec::new();
        if let Some(root) = self.root {
            self.collect_rects(root, self.screen, &mut out);
        }
        out
    }

    /// The rect of a managed window.
    pub fn rect_of(&self, window: WindowId) -> Result<Rect, CoreError> {
        self.rects()
            .into_iter()
            .find(|(w, _)| *w == window)
            .map(|(_, r)| r)
            .ok_or(CoreError::WindowNotFound(window))
    }

    fn collect_rects(&self, node: NodeId, rect: Rect, out: &mut Vec<(WindowId, Rect)>) {
        match &self.nodes[node as usize] {
            Some(Node::Leaf { window }) => out.push((*window, rect)),
            Some(Node::Split {
                orientation,
                percent,
                first,
                second,
            }) => {
                let (r1, r2) = split_rect(rect, *orientation, *percent);
                self.collect_rects(*first, r1, out);
                self.collect_rects(*second, r2, out);
            }
            None => debug_assert!(false, "rects() walked into a freed node"),
        }
    }

    // ------------------------------------------------------------------
    // Mutations
    // ------------------------------------------------------------------

    /// Insert a new window into the tree.
    ///
    /// - Empty tree: the window becomes the root.
    /// - Otherwise: the new window is placed by splitting the *focused* window
    ///   with the given orientation, so it ends up next to the focused window
    ///   and focus moves to it. If the focused window's area is too small to
    ///   split without producing a zero-pixel window, the insert walks up the
    ///   tree and splits the first ancestor that has enough room instead.
    ///
    /// The layout always tiles the screen exactly and no window ever receives a
    /// zero-sized rect.
    pub fn insert_window(
        &mut self,
        window: WindowId,
        orientation: Orientation,
    ) -> Result<(), CoreError> {
        if self.find_node(window).is_some() {
            return Err(CoreError::DuplicateWindow(window));
        }
        let Some(root) = self.root else {
            let leaf = self.alloc(Node::Leaf { window });
            self.root = Some(leaf);
            self.focused = Some(window);
            return Ok(());
        };

        // If there's no focused window (e.g., the focused window was made
        // floating and unfocused), split the root instead.
        let focused = match self.focused {
            Some(f) => f,
            None => {
                // No focused window: split the root.
                let leaf = self.alloc(Node::Leaf { window });
                self.root = Some(self.alloc(Node::Split {
                    orientation,
                    percent: 0.5,
                    first: root,
                    second: leaf,
                }));
                self.focused = Some(window);
                return Ok(());
            }
        };
        let focus_node = self.find_node(focused).ok_or(CoreError::NoFocus)?;

        // Find a node with room to host the new window: the focused leaf if it
        // is large enough, otherwise the first ancestor that can. Resolve all
        // fallible paths before allocating the new leaf so a failed insertion
        // cannot leave an unreachable node behind.
        let host = self
            .find_host(focus_node, orientation)
            .ok_or(CoreError::NoFocus)?;

        if host == focus_node {
            // Split the focused leaf in place.
            if root == focus_node {
                // Focus is the root leaf: the split becomes the new root.
                let leaf = self.alloc(Node::Leaf { window });
                self.root = Some(self.alloc(Node::Split {
                    orientation,
                    percent: 0.5,
                    first: focus_node,
                    second: leaf,
                }));
            } else {
                let parent = self.parent_of(focus_node).ok_or(CoreError::NoFocus)?;
                let leaf = self.alloc(Node::Leaf { window });
                let new_split = self.alloc(Node::Split {
                    orientation,
                    percent: 0.5,
                    first: focus_node,
                    second: leaf,
                });
                if let Err(err) = self.replace_slot(parent, focus_node, new_split) {
                    // `replace_slot` leaves the old slot untouched on error,
                    // so releasing both new nodes restores the exact tree.
                    self.dealloc(new_split);
                    self.dealloc(leaf);
                    return Err(err);
                }
            }
        } else {
            // The focused leaf is too small: restructure the host ancestor so
            // its existing content is wrapped and the new window takes the
            // other slot.
            let leaf = self.alloc(Node::Leaf { window });
            if let Err(err) = self.restructure_host(host, orientation, leaf) {
                self.dealloc(leaf);
                return Err(err);
            }
        }
        self.focused = Some(window);
        Ok(())
    }

    /// Find the node that should host a new window splitting along `orientation`.
    ///
    /// Returns the focused leaf when it is large enough to be split in place;
    /// otherwise the first ancestor (walking up) that can host the new window
    /// without starving its existing content. Falls back to the root as a last
    /// resort; if even the root has no room, the insert fails with
    /// [`CoreError::ScreenFull`] instead of producing a zero-pixel window.
    fn find_host(&self, focus_node: NodeId, orientation: Orientation) -> Option<NodeId> {
        if let Some(rect) = self.rect_of_node(focus_node)
            && rect.extent(orientation) >= 2
        {
            return Some(focus_node);
        }
        let mut node = focus_node;
        while let Some(parent) = self.parent_of(node) {
            if self.can_host(parent, orientation) {
                return Some(parent);
            }
            node = parent;
        }
        self.root
    }

    /// True if the split node `node` can host a new window splitting along
    /// `orientation`: the wrapped existing content takes one slot and the new
    /// window the other, and the content's slot must fit it without producing
    /// a zero-pixel window. The split percent may be widened to make this work,
    /// so the question is whether the *largest* first slot any allowed percent
    /// can give fits the wrapped content.
    fn can_host(&self, node: NodeId, orientation: Orientation) -> bool {
        let Some(rect) = self.rect_of_node(node) else {
            return false;
        };
        // A node with less than two pixels along the split orientation can
        // never give both children at least one pixel (split_rect's total==1
        // hole), no matter the percent.
        if rect.extent(orientation) < 2 {
            return false;
        }
        match &self.nodes[node as usize] {
            Some(Node::Split {
                orientation: o_a,
                percent,
                first,
                second,
            }) => {
                let max_first = split_first_extent(rect.extent(orientation), MAX_PERCENT);
                let (_, needed) = self.best_wrap(*first, *second, *o_a, *percent, orientation);
                needed <= max_first
            }
            _ => false,
        }
    }

    /// The split percent to give the wrapped content of a host, together with
    /// the minimum extent it needs along `orientation`.
    ///
    /// The host's current percent is preferred when it already keeps the needed
    /// extent small, so existing windows stay where they are. When it does not
    /// fit, the percent is chosen to minimize the needed extent: the side with
    /// the larger minimum gets the larger share. That matters because a 50/50
    /// wrap needs about `2 * max(m1, m2)` pixels — doubling the requirement at
    /// every level — while an adapted wrap needs only about `m1 + m2`.
    fn best_wrap(
        &self,
        first: NodeId,
        second: NodeId,
        o_a: Orientation,
        percent: f64,
        orientation: Orientation,
    ) -> (f64, u32) {
        let m1 = self.min_extent(first, orientation);
        let m2 = self.min_extent(second, orientation);
        if o_a != orientation {
            // The wrap splits across `orientation`: both children span the
            // full extent along it, so the percent is irrelevant.
            return (percent, m1.max(m2));
        }
        // Candidates: the stored percent (layout-preserving) plus the
        // analytically optimal share for the two minima, with rounding
        // neighbors in case float rounding favors a nearby percent.
        let p_opt = (m1 as f64) / ((m1 as u64 + m2 as u64) as f64);
        let step = 1.0 / ((m1 + m2) as f64);
        let mut best = (percent, min_split_extent(m1, m2, percent));
        for p in [p_opt - step, p_opt, p_opt + step] {
            let p = p.clamp(MIN_PERCENT, MAX_PERCENT);
            let needed = min_split_extent(m1, m2, p);
            if needed < best.1 {
                best = (p, needed);
            }
        }
        best
    }

    /// Minimum extent along `orientation` needed to tile this node's subtree
    /// without producing a zero-pixel window.
    fn min_extent(&self, node: NodeId, orientation: Orientation) -> u32 {
        match &self.nodes[node as usize] {
            Some(Node::Leaf { .. }) => 1,
            Some(Node::Split {
                orientation: o,
                percent,
                first,
                second,
            }) => {
                let m1 = self.min_extent(*first, orientation);
                let m2 = self.min_extent(*second, orientation);
                if *o == orientation {
                    min_split_extent(m1, m2, *percent)
                } else {
                    m1.max(m2)
                }
            }
            None => 1,
        }
    }

    /// Restructure a split node `host` so it can host a new window: its current
    /// children are wrapped into a new split (preserving their layout) that
    /// takes the first slot, and `leaf` becomes the second slot.
    ///
    /// A 50/50 split is preferred. When the wrapped content needs more room
    /// than half the host's area, the percent is widened just enough to fit it
    /// (the second child always keeps at least one pixel, see [`split_rect`]).
    /// The wrap itself may also get an adapted percent when the host's current
    /// one would starve the wrapped content (see [`Tree::best_wrap`]).
    fn restructure_host(
        &mut self,
        host: NodeId,
        orientation: Orientation,
        leaf: NodeId,
    ) -> Result<(), CoreError> {
        let (o_a, percent, first, second) = match &self.nodes[host as usize] {
            Some(Node::Split {
                orientation,
                percent,
                first,
                second,
            }) => (*orientation, *percent, *first, *second),
            _ => return Err(CoreError::InvalidTree),
        };
        let extent = self
            .rect_of_node(host)
            .map(|r| r.extent(orientation))
            .ok_or(CoreError::InvalidTree)?;
        if extent < 2 {
            // Both children need at least one pixel; impossible below two.
            return Err(CoreError::ScreenFull);
        }
        let (wrap_percent, needed) = self.best_wrap(first, second, o_a, percent, orientation);
        if needed > split_first_extent(extent, MAX_PERCENT) {
            // Even the most favorable wrap percent cannot fit the existing
            // content; the screen area is exhausted.
            return Err(CoreError::ScreenFull);
        }
        // Resolve the final percentage before allocating the wrapper. Once the
        // wrapper exists, this operation cannot fail and leave it orphaned.
        let new_percent = if split_first_extent(extent, 0.5) >= needed {
            0.5
        } else {
            min_percent_for_first(extent, needed).ok_or(CoreError::ScreenFull)?
        };
        let wrap = self.alloc(Node::Split {
            orientation: o_a,
            percent: wrap_percent,
            first,
            second,
        });
        self.nodes[host as usize] = Some(Node::Split {
            orientation,
            percent: new_percent,
            first: wrap,
            second: leaf,
        });
        Ok(())
    }

    /// The rect of a specific node, derived from the root and the screen area.
    fn rect_of_node(&self, node: NodeId) -> Option<Rect> {
        let root = self.root?;
        let mut found = None;
        self.find_rect(root, self.screen, node, &mut found);
        found
    }

    fn find_rect(&self, node: NodeId, rect: Rect, target: NodeId, found: &mut Option<Rect>) {
        if found.is_some() {
            return;
        }
        if node == target {
            *found = Some(rect);
            return;
        }
        if let Some(Node::Split {
            orientation,
            percent,
            first,
            second,
        }) = &self.nodes[node as usize]
        {
            let (r1, r2) = split_rect(rect, *orientation, *percent);
            self.find_rect(*first, r1, target, found);
            self.find_rect(*second, r2, target, found);
        }
    }

    /// Remove a window from the tree.
    ///
    /// The window's sibling (or the remainder of its sibling subtree) takes
    /// over its space, exactly like i3. Focus moves to the first window of the
    /// remaining subtree. Closing the last window empties the tree.
    pub fn close(&mut self, window: WindowId) -> Result<(), CoreError> {
        let node = self
            .find_node(window)
            .ok_or(CoreError::WindowNotFound(window))?;

        let Some(parent) = self.parent_of(node) else {
            // Root leaf: the tree becomes empty.
            self.root = None;
            self.focused = None;
            self.dealloc(node);
            return Ok(());
        };

        let sibling = self.sibling_of(parent, node)?;
        let next_focus = self.first_window(sibling)?;

        match self.parent_of(parent) {
            None => self.root = Some(sibling),
            Some(grandparent) => self.replace_slot(grandparent, parent, sibling)?,
        }

        self.dealloc(node);
        self.dealloc(parent);
        self.focused = Some(next_focus);
        Ok(())
    }

    /// Focus the given window (must be managed).
    pub fn focus_window(&mut self, window: WindowId) -> Result<(), CoreError> {
        if self.find_node(window).is_none() {
            return Err(CoreError::WindowNotFound(window));
        }
        self.focused = Some(window);
        Ok(())
    }

    /// Clear the focused window.
    pub fn unfocus(&mut self) {
        self.focused = None;
    }

    /// Move focus to the nearest window in the given direction (geometric
    /// neighbor, i3-style). Fails if there is no window in that direction.
    pub fn focus_direction(&mut self, direction: Direction) -> Result<(), CoreError> {
        let focused = self.focused.ok_or(CoreError::NoFocus)?;
        let target = self
            .focus_target(focused, direction)
            .ok_or(CoreError::NoFocusTarget(direction))?;
        self.focused = Some(target);
        Ok(())
    }

    /// Move a window towards the given direction: it swaps places with the
    /// nearest window in that direction, so the window ends up at the target's
    /// position while the tree structure stays valid. Focus follows the
    /// window.
    pub fn move_window(&mut self, window: WindowId, direction: Direction) -> Result<(), CoreError> {
        let from = self
            .find_node(window)
            .ok_or(CoreError::WindowNotFound(window))?;
        let target_window = self
            .focus_target(window, direction)
            .ok_or(CoreError::NoFocusTarget(direction))?;
        let target = self
            .find_node(target_window)
            .ok_or(CoreError::WindowNotFound(target_window))?;
        self.swap_leaf_windows(from, target)?;
        self.focused = Some(window);
        Ok(())
    }

    /// Resize the container containing the focused window by `delta`
    /// (typically 0.05) in the given direction: the side holding the focused
    /// window grows for Right/Down and shrinks for Left/Up.
    pub fn resize(&mut self, direction: Direction, delta: f64) -> Result<(), CoreError> {
        let focused = self.focused.ok_or(CoreError::NoFocus)?;
        let node = self.find_node(focused).ok_or(CoreError::NoFocus)?;
        let (split_id, is_first_child) = self.nearest_split(node).ok_or(CoreError::CannotResize)?;

        let grow = matches!(direction, Direction::Right | Direction::Down);
        let adjustment = if grow { delta } else { -delta };
        let adjustment = if is_first_child {
            adjustment
        } else {
            -adjustment
        };

        match &mut self.nodes[split_id as usize] {
            Some(Node::Split { percent, .. }) => {
                *percent = (*percent + adjustment)
                    .clamp(crate::rect::MIN_PERCENT, crate::rect::MAX_PERCENT);
                Ok(())
            }
            _ => Err(CoreError::InvalidTree),
        }
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn alloc(&mut self, node: Node) -> NodeId {
        if let Some(id) = self.free.pop() {
            self.nodes[id as usize] = Some(node);
            id
        } else {
            self.nodes.push(Some(node));
            (self.nodes.len() - 1) as NodeId
        }
    }

    /// Release a node: it becomes a `None` tombstone (invisible to counts and
    /// traversal) and its index returns to the free list.
    fn dealloc(&mut self, node: NodeId) {
        self.nodes[node as usize] = None;
        self.free.push(node);
    }

    /// True if `window` is currently in the tree.
    pub fn contains_window(&self, window: WindowId) -> bool {
        self.find_node(window).is_some()
    }

    /// The node index for a window, if it is managed.
    fn find_node(&self, window: WindowId) -> Option<NodeId> {
        self.nodes
            .iter()
            .position(|n| matches!(n, Some(Node::Leaf { window: w }) if *w == window))
            .map(|i| i as NodeId)
    }

    fn parent_of(&self, node: NodeId) -> Option<NodeId> {
        (0..self.nodes.len())
            .find(|&id| {
                matches!(
                    &self.nodes[id],
                    Some(Node::Split { first, second, .. })
                        if *first == node || *second == node
                )
            })
            .map(|i| i as NodeId)
    }

    fn sibling_of(&self, split: NodeId, child: NodeId) -> Result<NodeId, CoreError> {
        match &self.nodes[split as usize] {
            Some(Node::Split { first, second, .. }) => {
                if *first == child {
                    Ok(*second)
                } else if *second == child {
                    Ok(*first)
                } else {
                    Err(CoreError::InvalidTree)
                }
            }
            _ => Err(CoreError::InvalidTree),
        }
    }

    fn replace_slot(&mut self, parent: NodeId, old: NodeId, new: NodeId) -> Result<(), CoreError> {
        match &mut self.nodes[parent as usize] {
            Some(Node::Split { first, second, .. }) => {
                if *first == old {
                    *first = new;
                    Ok(())
                } else if *second == old {
                    *second = new;
                    Ok(())
                } else {
                    Err(CoreError::InvalidTree)
                }
            }
            _ => Err(CoreError::InvalidTree),
        }
    }

    fn first_window(&self, node: NodeId) -> Result<WindowId, CoreError> {
        match &self.nodes[node as usize] {
            Some(Node::Leaf { window }) => Ok(*window),
            Some(Node::Split { first, .. }) => self.first_window(*first),
            None => Err(CoreError::InvalidTree),
        }
    }

    fn nearest_split(&self, node: NodeId) -> Option<(NodeId, bool)> {
        let mut current = node;
        while let Some(parent) = self.parent_of(current) {
            if let Some(Node::Split { first, .. }) = &self.nodes[parent as usize] {
                return Some((parent, *first == current));
            }
            current = parent;
        }
        None
    }

    fn focus_target(&self, from: WindowId, direction: Direction) -> Option<WindowId> {
        let rects = self.rects();
        let (_, focused_rect) = rects.iter().find(|(w, _)| *w == from)?;
        let (fx, fy) = focused_rect.center();

        let mut best: Option<(i64, WindowId)> = None;
        for (window, rect) in &rects {
            if *window == from {
                continue;
            }
            let (cx, cy) = rect.center();
            let dx = cx - fx;
            let dy = cy - fy;

            // Check if the target is primarily in the given direction.
            // Use the same logic as session::is_in_direction: the primary
            // axis distance must be larger than the perpendicular distance.
            let (primary, secondary, in_direction) = match direction {
                Direction::Right => (dx, dy.abs(), dx > 0 && dx > dy.abs()),
                Direction::Left => (-dx, dy.abs(), dx < 0 && (-dx) > dy.abs()),
                Direction::Down => (dy, dx.abs(), dy > 0 && dy > dx.abs()),
                Direction::Up => (-dy, dx.abs(), dy < 0 && (-dy) > dx.abs()),
            };
            if !in_direction {
                continue;
            }
            // Lexicographic score: primary distance dominates, perpendicular
            // distance breaks ties. Deterministic for equal scores because
            // iteration order is tree order and we keep the first best.
            let score = primary * 1000 + secondary;
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, *window));
            }
        }
        best.map(|(_, window)| window)
    }

    fn swap_leaf_windows(&mut self, a: NodeId, b: NodeId) -> Result<(), CoreError> {
        let wa = self.leaf_window(a)?;
        let wb = self.leaf_window(b)?;
        self.set_leaf_window(a, wb);
        self.set_leaf_window(b, wa);
        Ok(())
    }

    fn leaf_window(&self, node: NodeId) -> Result<WindowId, CoreError> {
        match &self.nodes[node as usize] {
            Some(Node::Leaf { window }) => Ok(*window),
            _ => Err(CoreError::InvalidTree),
        }
    }

    fn set_leaf_window(&mut self, node: NodeId, window: WindowId) {
        if let Some(Node::Leaf { window: w }) = &mut self.nodes[node as usize] {
            *w = window;
        }
    }

    // ------------------------------------------------------------------
    // Snapshots (persistence)
    // ------------------------------------------------------------------

    /// A versioned structural snapshot of this tree.
    ///
    /// Rects and the screen area are **not** part of the snapshot: both are
    /// derived from the current screen when the snapshot is restored. The
    /// snapshot is compact (tombstones and free slots are dropped) and
    /// deterministic: the same tree always produces the same snapshot.
    pub fn snapshot(&self) -> TreeSnapshot {
        // Two passes: arena indices may point forwards (a wrap node is
        // allocated after the split that references it), so every live node
        // needs a new index before any child reference can be translated.
        let mut mapped: Vec<Option<NodeId>> = vec![None; self.nodes.len()];
        let mut count = 0usize;
        for (old, slot) in self.nodes.iter().enumerate() {
            if slot.is_some() {
                mapped[old] = Some(count as NodeId);
                count += 1;
            }
        }

        let mut nodes = Vec::with_capacity(count);
        for slot in self.nodes.iter().flatten() {
            nodes.push(match slot {
                Node::Leaf { window } => SnapshotNode::Leaf { window: *window },
                Node::Split {
                    orientation,
                    percent,
                    first,
                    second,
                } => SnapshotNode::Split {
                    orientation: *orientation,
                    percent: *percent,
                    first: mapped.get(*first as usize).copied().flatten().unwrap_or(0),
                    second: mapped.get(*second as usize).copied().flatten().unwrap_or(0),
                },
            });
        }

        TreeSnapshot {
            version: crate::snapshot::SNAPSHOT_VERSION,
            nodes,
            root: self
                .root
                .and_then(|root| mapped.get(root as usize).copied().flatten()),
            focused: self.focused,
        }
    }

    /// Rebuild a tree from a validated snapshot on the given screen.
    ///
    /// The snapshot is rejected (never panics) for unknown versions, cycles,
    /// dangling indices, duplicate windows, out-of-range ratios, an invalid
    /// focus or absurd sizes. See [`TreeSnapshot::validate`].
    pub fn from_snapshot(snapshot: &TreeSnapshot, screen: Rect) -> Result<Self, SnapshotError> {
        Self::from_snapshot_filtered(snapshot, screen, None)
    }

    /// Rebuild a tree, dropping every snapshot window that is not in
    /// `existing`.
    ///
    /// This is the crash-recovery path: windows closed while the WM was down
    /// disappear cleanly (their parent split collapses), and the focus falls
    /// back to the first remaining window. The result is verified with
    /// [`Tree::check_invariants`] before it is returned.
    pub fn from_snapshot_with_windows(
        snapshot: &TreeSnapshot,
        screen: Rect,
        existing: &HashSet<WindowId>,
    ) -> Result<Self, SnapshotError> {
        Self::from_snapshot_filtered(snapshot, screen, Some(existing))
    }

    pub fn from_snapshot_filtered(
        snapshot: &TreeSnapshot,
        screen: Rect,
        existing: Option<&HashSet<WindowId>>,
    ) -> Result<Self, SnapshotError> {
        snapshot.validate()?;

        let mut tree = Self::with_screen(screen);
        if let Some(root) = snapshot.root {
            // Memoised: `None` = not built yet, `Some(None)` = dropped
            // because its whole subtree consists of dead windows.
            let mut memo: Vec<Option<Option<NodeId>>> = vec![None; snapshot.nodes.len()];
            tree.root = tree.build_snapshot_node(snapshot, root, existing, &mut memo);
            let focused = snapshot
                .focused
                .filter(|window| tree.find_node(*window).is_some())
                .or_else(|| tree.root.and_then(|root| tree.first_window(root).ok()));
            tree.focused = focused;
        }

        tree.check_invariants()
            .map_err(|_| SnapshotError::InvalidTree)?;
        Ok(tree)
    }

    /// Recursively rebuild one snapshot node, dropping leaves whose window no
    /// longer exists and collapsing splits left with a single child.
    ///
    /// The snapshot was validated first, so every index is in bounds and the
    /// walk cannot loop; the depth is bounded by [`crate::MAX_SNAPSHOT_DEPTH`].
    fn build_snapshot_node(
        &mut self,
        snapshot: &TreeSnapshot,
        index: NodeId,
        existing: Option<&HashSet<WindowId>>,
        memo: &mut Vec<Option<Option<NodeId>>>,
    ) -> Option<NodeId> {
        if let Some(built) = memo.get(index as usize).copied().flatten() {
            return built;
        }
        let Some(node) = snapshot.nodes.get(index as usize) else {
            // Validation guarantees this cannot happen; treat it as a dropped
            // subtree instead of panicking.
            return None;
        };
        let built = match node {
            SnapshotNode::Leaf { window } => {
                let keep = existing.is_none_or(|windows| windows.contains(window));
                if keep {
                    Some(self.alloc(Node::Leaf { window: *window }))
                } else {
                    None
                }
            }
            SnapshotNode::Split {
                orientation,
                percent,
                first,
                second,
            } => {
                let first = self.build_snapshot_node(snapshot, *first, existing, memo);
                let second = self.build_snapshot_node(snapshot, *second, existing, memo);
                match (first, second) {
                    (Some(first), Some(second)) => Some(self.alloc(Node::Split {
                        orientation: *orientation,
                        percent: *percent,
                        first,
                        second,
                    })),
                    // One side is gone: its subtree takes the split's place.
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        };
        if let Some(slot) = memo.get_mut(index as usize) {
            *slot = Some(built);
        }
        built
    }

    // ------------------------------------------------------------------
    // Verification
    // ------------------------------------------------------------------

    /// Verify all tree invariants. Used by tests (and available for the WM to
    /// assert after every operation in debug builds):
    ///
    /// - every live node is reachable from the root exactly once (no cycles,
    ///   no orphans, no dangling references)
    /// - no window is managed twice
    /// - the focused window (if any) is managed
    pub fn check_invariants(&self) -> Result<(), CoreError> {
        let live = self.node_count();
        let mut seen = HashSet::new();
        let mut windows = HashSet::new();

        match self.root {
            Some(root) => self.check_walk(root, &mut seen, &mut windows)?,
            None => {
                if live != 0 {
                    return Err(CoreError::InvalidTree);
                }
            }
        }

        if seen.len() != live {
            return Err(CoreError::InvalidTree);
        }
        if windows.len() != self.windows().len() {
            return Err(CoreError::InvalidTree);
        }
        if let Some(focused) = self.focused
            && self.find_node(focused).is_none()
        {
            return Err(CoreError::InvalidTree);
        }
        Ok(())
    }

    fn check_walk(
        &self,
        node: NodeId,
        seen: &mut HashSet<NodeId>,
        windows: &mut HashSet<WindowId>,
    ) -> Result<(), CoreError> {
        if !seen.insert(node) {
            return Err(CoreError::InvalidTree); // cycle
        }
        match &self.nodes[node as usize] {
            Some(Node::Leaf { window }) => {
                if !windows.insert(*window) {
                    return Err(CoreError::InvalidTree); // duplicate window
                }
                Ok(())
            }
            Some(Node::Split { first, second, .. }) => {
                self.check_walk(*first, seen, windows)?;
                self.check_walk(*second, seen, windows)?;
                Ok(())
            }
            None => Err(CoreError::InvalidTree),
        }
    }
}
