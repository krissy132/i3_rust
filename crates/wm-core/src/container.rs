//! The n-ary container tree used by the new layout model.
//!
//! The tree is an arena of index-addressed nodes. A container can have any
//! number of children, keeps a geometric child order independently from an
//! MRU focus order, and stores each child's share relative to its parent.
//!
//! Pixel geometry is not stored here. [`ContainerTree::render`] delegates to
//! the pure layout calculator in [`crate::layout`].

use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::layout::{LayoutFrame, LayoutMetrics, calculate_layout, directional_score};
use crate::model::{ContainerNode, Layout, NodeId, NodeKind, WindowId};
use crate::rect::{Direction, Orientation, Rect};

/// Smallest relative share a child may have.
pub const MIN_CHILD_PERCENT: f64 = 0.01;

/// Largest relative share a child may have.
pub const MAX_CHILD_PERCENT: f64 = 1.0;

/// Maximum number of direct children in one container.
///
/// The minimum relative share is one percent, so 100 children is the largest
/// set that can always be represented without violating the percentage
/// invariant.
pub const MAX_CONTAINER_CHILDREN: usize = 100;

/// Tolerance used when checking that sibling shares sum to one.
const PERCENT_EPSILON: f64 = 1e-9;

/// Errors produced by container-tree operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ContainerError {
    /// The referenced node does not exist.
    #[error("node {0} does not exist")]
    NodeNotFound(NodeId),
    /// The referenced window does not exist.
    #[error("window {} is not managed", .0.0)]
    WindowNotFound(WindowId),
    /// The window is already present in the tree.
    #[error("window {} is already managed", .0.0)]
    DuplicateWindow(WindowId),
    /// No node is focused.
    #[error("no node is focused")]
    NoFocus,
    /// The focused node has no parent.
    #[error("the focused node has no parent")]
    NoParent,
    /// The operation requires a container node.
    #[error("node {0} is not a container")]
    NotContainer(NodeId),
    /// A container cannot hold another child without violating its share limit.
    #[error("container {parent} cannot hold more than {limit} children")]
    TooManyChildren { parent: NodeId, limit: usize },
    /// A resize would give a sibling less than the minimum relative share.
    #[error("resize would reduce a sibling below the minimum relative share")]
    ShareTooSmall,
    /// A container cannot fit another child while preserving minimum shares.
    #[error("container {parent} has no room for another child at the minimum share")]
    InsufficientShare { parent: NodeId },
    /// There is no target in the requested direction.
    #[error("no target in direction {0:?}")]
    NoTarget(Direction),
    /// The tree contains an invalid reference, cycle or percentage sum.
    #[error("internal tree inconsistency")]
    InvalidTree,
    /// The requested layout could not be calculated.
    #[error(transparent)]
    Layout(#[from] crate::layout::LayoutError),
}

/// An n-ary tree of clients and layout containers.
#[derive(Debug, Clone)]
pub struct ContainerTree {
    pub(crate) nodes: Vec<Option<ContainerNode>>,
    free: Vec<NodeId>,
    pub(crate) root: Option<NodeId>,
    pub(crate) focused: Option<NodeId>,
    screen: Rect,
}

impl Default for ContainerTree {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainerTree {
    /// Create an empty tree with a degenerate screen rectangle.
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            root: None,
            focused: None,
            screen: Rect::default(),
        }
    }

    /// Create an empty tree for the given screen area.
    pub fn with_screen(screen: Rect) -> Self {
        Self {
            screen,
            ..Self::new()
        }
    }

    /// The screen area used by [`ContainerTree::render`].
    pub fn screen(&self) -> Rect {
        self.screen
    }

    /// Change the screen area used by future renders.
    pub fn set_screen(&mut self, screen: Rect) {
        self.screen = screen;
    }

    /// Whether the tree has no clients.
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// Number of live nodes, including containers.
    pub fn node_count(&self) -> usize {
        self.nodes.iter().filter(|node| node.is_some()).count()
    }

    /// The root node, if any.
    pub fn root_node(&self) -> Option<NodeId> {
        self.root
    }

    /// The currently focused node, if any.
    pub fn focused_node(&self) -> Option<NodeId> {
        self.focused
    }

    /// Borrow a node by arena index.
    pub fn node(&self, node: NodeId) -> Option<&ContainerNode> {
        self.nodes.get(node as usize).and_then(Option::as_ref)
    }

    /// Find the node representing a client.
    pub fn node_for_window(&self, window: WindowId) -> Option<NodeId> {
        self.nodes.iter().enumerate().find_map(|(index, node)| {
            node.as_ref()
                .filter(|node| node.client == Some(window))
                .map(|_| index as NodeId)
        })
    }

    /// Find a node's parent.
    pub fn parent_of(&self, node: NodeId) -> Option<NodeId> {
        self.nodes.iter().enumerate().find_map(|(index, slot)| {
            slot.as_ref()
                .filter(|candidate| candidate.children.contains(&node))
                .map(|_| index as NodeId)
        })
    }

    /// Return `child` when it is the focused child of its parent.
    pub fn focused_child(&self, child: NodeId) -> Option<NodeId> {
        let parent = self.parent_of(child)?;
        let model = self.node(parent)?;
        (model.focus_order.first().copied() == Some(child)).then_some(child)
    }

    /// All clients in geometric depth-first order.
    pub fn windows(&self) -> Vec<WindowId> {
        let Some(root) = self.root else {
            return Vec::new();
        };
        let mut result = Vec::new();
        self.collect_windows(root, &mut result);
        result
    }

    /// All clients below a node in geometric depth-first order.
    pub fn windows_below(&self, node: NodeId) -> Vec<WindowId> {
        let mut result = Vec::new();
        self.collect_windows(node, &mut result);
        result
    }

    /// The focused leaf, descending through the MRU focus order.
    pub fn focused_leaf(&self) -> Option<NodeId> {
        let focused = self.focused?;
        self.descend_focused(focused)
    }

    /// The focused client window.
    pub fn focused_window(&self) -> Option<WindowId> {
        let leaf = self.focused_leaf()?;
        self.node(leaf)?.client
    }

    /// Focus a node and move it to the head of every ancestor's focus order.
    pub fn focus_node(&mut self, node: NodeId) -> Result<(), ContainerError> {
        if self.node(node).is_none() {
            return Err(ContainerError::NodeNotFound(node));
        }
        self.focused = Some(node);
        self.promote_in_focus_order(node);
        Ok(())
    }

    /// Focus the client representing `window`.
    pub fn focus_window(&mut self, window: WindowId) -> Result<(), ContainerError> {
        let node = self
            .node_for_window(window)
            .ok_or(ContainerError::WindowNotFound(window))?;
        self.focus_node(node)
    }

    /// Focus the parent of the current node.
    pub fn focus_parent(&mut self) -> Result<NodeId, ContainerError> {
        let focused = self.focused.ok_or(ContainerError::NoFocus)?;
        let parent = self.parent_of(focused).ok_or(ContainerError::NoParent)?;
        self.focus_node(parent)?;
        Ok(parent)
    }

    /// Focus the most recently focused child of the current container.
    pub fn focus_child(&mut self) -> Result<NodeId, ContainerError> {
        let focused = self.focused.ok_or(ContainerError::NoFocus)?;
        let child = self
            .required_node(focused)?
            .focus_order
            .first()
            .copied()
            .ok_or(ContainerError::InvalidTree)?;
        self.focus_node(child)?;
        Ok(child)
    }

    /// Focus the nearest client in a geometric direction.
    pub fn focus_direction(&mut self, direction: Direction) -> Result<WindowId, ContainerError> {
        let root = self.root.ok_or(ContainerError::InvalidTree)?;
        let frame = self.render(root, self.screen, LayoutMetrics::NONE)?;
        let source = self
            .focused_window()
            .and_then(|window| frame.window_rect(window))
            .ok_or(ContainerError::NoFocus)?;
        let mut best: Option<(i64, WindowId)> = None;
        for (window, rect) in &frame.window_rects {
            if Some(*window) == self.focused_window() {
                continue;
            }
            if let Some(score) = directional_score(source, *rect, direction)
                && best.is_none_or(|(best_score, _)| score < best_score)
            {
                best = Some((score, *window));
            }
        }
        let window = best
            .map(|(_, window)| window)
            .ok_or(ContainerError::NoTarget(direction))?;
        self.focus_window(window)?;
        Ok(window)
    }

    /// Split a node without creating a client.
    ///
    /// A leaf is wrapped in a new container. A container changes its split
    /// orientation. In both cases the resulting container becomes focused, so
    /// a following [`ContainerTree::open_window`] inserts into it.
    pub fn split(
        &mut self,
        node: NodeId,
        orientation: Orientation,
    ) -> Result<NodeId, ContainerError> {
        let Some(model) = self.node(node).cloned() else {
            return Err(ContainerError::NodeNotFound(node));
        };
        let layout = Layout::from_orientation(orientation);

        if model.is_container() {
            self.node_mut(node)?.layout = layout;
            self.focus_node(node)?;
            return Ok(node);
        }

        let old_percent = model.percent;
        // Resolve the old parent before allocating the wrapper: the new
        // wrapper already references `node`, so a lookup afterwards would
        // accidentally find the wrapper itself and create a cycle.
        let parent = self.parent_of(node);
        let wrapper = self.alloc(ContainerNode::container(layout, vec![node], old_percent));
        self.node_mut(node)?.percent = 1.0;

        if let Some(parent) = parent {
            self.replace_child(parent, node, wrapper)?;
        } else {
            self.root = Some(wrapper);
        }
        self.focus_node(wrapper)?;
        Ok(wrapper)
    }

    /// Insert a client using the legacy WM's split-focused-leaf policy.
    ///
    /// The focused leaf is wrapped in a two-child container and the new client
    /// receives the other half of that branch. This reproduces the legacy
    /// binary engine's geometry and pixel rounding exactly while retaining the
    /// n-ary container model. The complete operation is transactional: a
    /// duplicate, an invalid tree or an unrenderable result leaves the tree
    /// unchanged.
    pub fn insert_window(
        &mut self,
        window: WindowId,
        orientation: Orientation,
    ) -> Result<NodeId, ContainerError> {
        let mut candidate = self.clone();
        let leaf = candidate.insert_window_unchecked(window, orientation)?;
        candidate.render_screen()?;
        candidate.check_invariants()?;
        *self = candidate;
        Ok(leaf)
    }

    fn insert_window_unchecked(
        &mut self,
        window: WindowId,
        orientation: Orientation,
    ) -> Result<NodeId, ContainerError> {
        if self.node_for_window(window).is_some() {
            return Err(ContainerError::DuplicateWindow(window));
        }
        if self.root.is_none() {
            return self.open_window_unchecked(window, orientation);
        }

        let Some(focused) = self.focused_leaf() else {
            // There is no focused client. Preserve the legacy behavior by
            // splitting the complete existing root from the new client.
            let root = self.root.ok_or(ContainerError::InvalidTree)?;
            let leaf = self.alloc(ContainerNode::leaf(window, 0.5));
            let container = self.alloc(ContainerNode::container(
                Layout::from_orientation(orientation),
                vec![root, leaf],
                1.0,
            ));
            self.node_mut(root)?.percent = 0.5;
            self.root = Some(container);
            self.focus_node(leaf)?;
            return Ok(leaf);
        };

        self.split(focused, orientation)?;
        self.open_window_unchecked(window, orientation)
    }

    /// Open a client relative to the focused branch.
    ///
    /// A focused container receives the client as a child. For a focused leaf,
    /// the new client splits the focused branch's share in half. If the
    /// requested orientation differs from the parent's axis, the focused
    /// branch is wrapped in a new container with the requested axis instead.
    ///
    /// The insertion and a layout render are transactional: the live tree is
    /// changed only when the resulting layout is valid and renderable.
    pub fn open_window(
        &mut self,
        window: WindowId,
        default_orientation: Orientation,
    ) -> Result<NodeId, ContainerError> {
        let mut candidate = self.clone();
        let leaf = candidate.open_window_unchecked(window, default_orientation)?;
        candidate.render_screen()?;
        candidate.check_invariants()?;
        *self = candidate;
        Ok(leaf)
    }

    fn open_window_unchecked(
        &mut self,
        window: WindowId,
        default_orientation: Orientation,
    ) -> Result<NodeId, ContainerError> {
        if self.node_for_window(window).is_some() {
            return Err(ContainerError::DuplicateWindow(window));
        }

        if self.root.is_none() {
            let leaf = self.alloc(ContainerNode::leaf(window, 1.0));
            self.root = Some(leaf);
            self.focus_node(leaf)?;
            return Ok(leaf);
        }

        let focused = self.focused;
        let Some(focused_model) = focused.and_then(|focused| self.node(focused)) else {
            // A valid tree normally has a focused leaf. If restoration or a
            // floating transition left the focus empty, fall back to the root
            // branch instead of rejecting an otherwise valid insertion.
            let root = self.root.ok_or(ContainerError::InvalidTree)?;
            if self.required_node(root)?.is_container() {
                let reference = self.required_node(root)?.focus_order.first().copied();
                return self.insert_child(root, window, reference, false);
            }
            let leaf = self.alloc(ContainerNode::leaf(window, 0.5));
            let container = self.alloc(ContainerNode::container(
                Layout::from_orientation(default_orientation),
                vec![root, leaf],
                1.0,
            ));
            self.node_mut(root)?.percent = 0.5;
            self.root = Some(container);
            self.focus_node(leaf)?;
            return Ok(leaf);
        };

        // A container that was explicitly focused (for example by
        // `split`) receives the new child directly. Its own layout determines
        // the axis; the configured default is only a fallback for overlays.
        if focused_model.is_container() {
            let parent = focused.ok_or(ContainerError::InvalidTree)?;
            let reference = self.required_node(parent)?.focus_order.first().copied();
            return self.insert_child(parent, window, reference, false);
        }

        let focused = focused.ok_or(ContainerError::InvalidTree)?;
        let parent = self.parent_of(focused);
        let Some(parent) = parent else {
            // The focused node is the root leaf. Turn it into the first child
            // of a new root container.
            let root = self.root.ok_or(ContainerError::InvalidTree)?;
            let leaf = self.alloc(ContainerNode::leaf(window, 0.5));
            let container = self.alloc(ContainerNode::container(
                Layout::from_orientation(default_orientation),
                vec![root, leaf],
                1.0,
            ));
            self.node_mut(root)?.percent = 0.5;
            self.root = Some(container);
            self.focus_node(leaf)?;
            return Ok(leaf);
        };

        let parent_orientation = self.required_node(parent)?.layout.orientation();
        if parent_orientation == Some(default_orientation) {
            return self.insert_child(parent, window, Some(focused), true);
        }

        // The configured split axis changed. Keep the existing branch intact
        // and wrap it together with the new client in a container using the
        // requested axis. This mirrors the legacy engine's focused-leaf split
        // while preserving the n-ary container model.
        let old_percent = self.required_node(focused)?.percent;
        let leaf = self.alloc(ContainerNode::leaf(window, 0.5));
        let wrapper = self.alloc(ContainerNode::container(
            Layout::from_orientation(default_orientation),
            vec![focused, leaf],
            old_percent,
        ));
        self.node_mut(focused)?.percent = 0.5;
        self.replace_child(parent, focused, wrapper)?;
        self.focus_node(leaf)?;
        Ok(leaf)
    }

    fn insert_child(
        &mut self,
        parent: NodeId,
        window: WindowId,
        reference: Option<NodeId>,
        insert_after_reference: bool,
    ) -> Result<NodeId, ContainerError> {
        if self.node(parent).is_none_or(|model| !model.is_container()) {
            return Err(ContainerError::InvalidTree);
        }
        let old_count = self.required_node(parent)?.children.len();
        if old_count + 1 > MAX_CONTAINER_CHILDREN {
            return Err(ContainerError::TooManyChildren {
                parent,
                limit: MAX_CONTAINER_CHILDREN,
            });
        }
        let insertion_index = if insert_after_reference {
            reference
                .filter(|reference| self.parent_of(*reference) == Some(parent))
                .and_then(|reference| {
                    self.node(parent)?
                        .children
                        .iter()
                        .position(|child| *child == reference)
                })
                .map(|index| index + 1)
                .unwrap_or(old_count)
        } else {
            old_count
        };

        let leaf = self.alloc(ContainerNode::leaf(window, 0.0));
        {
            let model = self.node_mut(parent)?;
            model.children.insert(insertion_index, leaf);
            model.focus_order.insert(0, leaf);
        }
        self.redistribute_inserted_child(parent, leaf, reference)?;
        self.focus_node(leaf)?;
        Ok(leaf)
    }

    /// Change the layout mode of a container.
    pub fn set_layout(&mut self, node: NodeId, layout: Layout) -> Result<(), ContainerError> {
        let model = self.node(node).ok_or(ContainerError::NodeNotFound(node))?;
        if !model.is_container() {
            return Err(ContainerError::NotContainer(node));
        }
        self.node_mut(node)?.layout = layout;
        Ok(())
    }

    /// Remove a node and its subtree.
    ///
    /// The removed clients are returned. If the removed subtree contained the
    /// focus, focus falls back to the first client in the remaining MRU order.
    pub fn remove_node(&mut self, node: NodeId) -> Result<Vec<WindowId>, ContainerError> {
        if self.node(node).is_none() {
            return Err(ContainerError::NodeNotFound(node));
        }
        let removed_windows = self.windows_below(node);
        let removed_nodes = self.subtree_ids(node);
        let focused_removed = self
            .focused
            .is_some_and(|focused| removed_nodes.contains(&focused));
        let parent = self.parent_of(node);

        if let Some(parent) = parent {
            self.remove_child(parent, node);
            self.redistribute_children(parent);
            self.collapse_empty_ancestors(parent);
        } else {
            self.root = None;
        }

        self.dealloc_subtree(node);
        if focused_removed
            || self
                .focused
                .is_none_or(|focused| self.node(focused).is_none())
        {
            self.focused = self.root.and_then(|root| self.first_focused_leaf(root));
        }
        Ok(removed_windows)
    }

    /// Remove the client representing `window`.
    pub fn remove_window(&mut self, window: WindowId) -> Result<Vec<WindowId>, ContainerError> {
        let node = self
            .node_for_window(window)
            .ok_or(ContainerError::WindowNotFound(window))?;
        self.remove_node(node)
    }

    /// Flatten redundant chains of split containers.
    ///
    /// A chain is redundant when a split container contains exactly one split
    /// child, the two use different axes, and the inner split uses the same
    /// axis as the outer parent. Flattening preserves the visible geometry
    /// while removing the unnecessary container levels.
    pub fn flatten_redundant_splits(&mut self) -> Result<(), ContainerError> {
        while let Some((middle, inner, parent)) = self.find_redundant_chain() {
            self.flatten_chain(middle, inner, parent)?;
        }
        Ok(())
    }

    /// Move a node and its subtree in a geometric direction.
    ///
    /// Left and Right keep the existing geometric neighbour behaviour: the
    /// node swaps places with the nearest window in that direction (possibly
    /// introducing a new split container when the target parent's axis does
    /// not match the movement axis).
    ///
    /// Up and Down use the row-based move semantics: the moved window gets its
    /// own full-width row, and every other tiled window shares a single
    /// horizontal row on the opposite side. The previous tiling structure is
    /// normalised for this, so the result does not depend on whether the
    /// previous layout was horizontal, vertical or nested. Moving the only
    /// window is a no-op.
    ///
    /// # Node requirements
    ///
    /// For `Left` and `Right`, any non-root node may be moved. For `Up` and
    /// `Down`, the node must be a leaf (a client window): the row-based
    /// semantics operate on individual windows, not on subtrees. Passing a
    /// container node for `Up` or `Down` returns [`ContainerError::InvalidTree`].
    /// All callers in the window manager pass window nodes obtained via
    /// [`ContainerTree::node_for_window`], which only returns leaves.
    pub fn move_node(&mut self, node: NodeId, direction: Direction) -> Result<(), ContainerError> {
        if self.node(node).is_none() {
            return Err(ContainerError::NodeNotFound(node));
        }

        match direction {
            Direction::Up | Direction::Down => {
                let window = self
                    .node(node)
                    .and_then(|model| model.client)
                    .ok_or(ContainerError::InvalidTree)?;
                let previous = self.clone();
                let active_leaf = self.move_window_to_row_unchecked(window, direction)?;
                if let Err(error) = self.render_screen() {
                    *self = previous;
                    return Err(ContainerError::Layout(error));
                }
                if let Err(error) = self.check_invariants() {
                    *self = previous;
                    return Err(error);
                }
                self.focus_node(active_leaf)?;
                Ok(())
            }
            Direction::Left | Direction::Right => {
                if node == self.root.ok_or(ContainerError::InvalidTree)? {
                    return Err(ContainerError::NoTarget(direction));
                }
                self.move_node_sideways(node, direction)
            }
        }
    }

    /// Move a node horizontally (Left/Right): the existing geometric swap
    /// behaviour, preserved unchanged.
    fn move_node_sideways(
        &mut self,
        node: NodeId,
        direction: Direction,
    ) -> Result<(), ContainerError> {
        let previous = self.clone();
        let root = self.root.ok_or(ContainerError::InvalidTree)?;
        let frame = self.render(root, self.screen, LayoutMetrics::NONE)?;
        let (target, target_parent) = self.find_move_target(node, direction, &frame)?;
        let source_parent = self.parent_of(node).ok_or(ContainerError::InvalidTree)?;
        let movement_orientation = Orientation::Horizontal;
        let target_axis_matches = self
            .required_node(target_parent)?
            .layout
            .orientation()
            .is_some_and(|orientation| orientation == movement_orientation);

        if target_axis_matches {
            if source_parent == target_parent {
                self.reorder_child(source_parent, node, target, direction);
            } else {
                if self.required_node(target_parent)?.children.len() + 1 > MAX_CONTAINER_CHILDREN {
                    return Err(ContainerError::TooManyChildren {
                        parent: target_parent,
                        limit: MAX_CONTAINER_CHILDREN,
                    });
                }
                self.detach_child(source_parent, node);
                self.collapse_empty_ancestors(source_parent);
                self.attach_child(target_parent, target, node, direction);
            }
        } else {
            self.detach_child(source_parent, node);
            self.collapse_empty_ancestors(source_parent);
            self.wrap_pair(target_parent, target, node, movement_orientation, direction);
        }

        self.focus_node(node)?;
        if let Err(error) = self.check_invariants() {
            *self = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Move the client of `node` to its own full-width row: above every other
    /// tiled window for `Up`, below them for `Down`. All other tiled windows
    /// share one horizontal row and keep their relative order.
    ///
    /// The tree is rebuilt in place: a vertical root holds two rows, the active
    /// window alone in one row and every other tiled window side by side in the
    /// other. The two rows split the area 50/50. Floating windows, other
    /// workspaces and monitors are not part of the tree and are untouched.
    ///
    /// When there are more remaining windows than [`MAX_CONTAINER_CHILDREN`],
    /// they are grouped into evenly sized horizontal sub-containers so the
    /// per-container child limit is never exceeded. All windows still tile the
    /// full width of the opposite row.
    ///
    /// Returns the node id of the active leaf so the caller can re-focus it.
    /// The caller must render and validate before committing the result.
    fn move_window_to_row_unchecked(
        &mut self,
        window: WindowId,
        direction: Direction,
    ) -> Result<NodeId, ContainerError> {
        debug_assert!(matches!(direction, Direction::Up | Direction::Down));

        let all_windows = self.windows();
        let active_index = all_windows
            .iter()
            .position(|w| *w == window)
            .ok_or(ContainerError::WindowNotFound(window))?;

        let count = all_windows.len();
        if count <= 1 {
            // A single tiled window already occupies the full area; nothing to
            // rebuild. Keep the focus where it is.
            let node = self
                .node_for_window(window)
                .ok_or(ContainerError::WindowNotFound(window))?;
            self.focused = Some(node);
            return Ok(node);
        }

        let rest: Vec<WindowId> = all_windows
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != active_index)
            .map(|(_, w)| w)
            .collect();

        let mut new_nodes: Vec<Option<ContainerNode>> = Vec::new();
        let mut alloc = |node: ContainerNode| -> NodeId {
            new_nodes.push(Some(node));
            (new_nodes.len() - 1) as NodeId
        };

        // The active window keeps its own row and therefore the full width of
        // that row; its share of the root is one half, the other row owns the
        // other half.
        let active_leaf = alloc(ContainerNode::leaf(window, 0.5));

        let horizontal = self.build_horizontal_row(&mut alloc, &rest, 0.5)?;

        let root = match direction {
            Direction::Down => alloc(ContainerNode::container(
                Layout::SplitVertical,
                vec![horizontal, active_leaf],
                1.0,
            )),
            Direction::Up => alloc(ContainerNode::container(
                Layout::SplitVertical,
                vec![active_leaf, horizontal],
                1.0,
            )),
            _ => return Err(ContainerError::InvalidTree),
        };

        self.nodes = new_nodes;
        self.free = Vec::new();
        self.root = Some(root);
        self.focused = Some(active_leaf);
        // `screen` is unchanged: the new structure is rendered against it by
        // the caller.

        Ok(active_leaf)
    }

    /// Build a horizontal container holding `windows` side by side, sharing
    /// `percent` of the parent. If there are more windows than
    /// [`MAX_CONTAINER_CHILDREN`], they are grouped into sub-containers so the
    /// per-container child limit is never exceeded on any level.
    ///
    /// The grouping is recursive: if the number of sub-containers itself would
    /// exceed [`MAX_CONTAINER_CHILDREN`], they are grouped further. Each
    /// sub-container receives a share proportional to the number of windows it
    /// contains, so every window ends up with the same effective width
    /// regardless of nesting depth.
    ///
    /// `alloc` is used to allocate nodes into the temporary arena being built
    /// by [`move_window_to_row_unchecked`].
    pub(crate) fn build_horizontal_row(
        &mut self,
        alloc: &mut impl FnMut(ContainerNode) -> NodeId,
        windows: &[WindowId],
        percent: f64,
    ) -> Result<NodeId, ContainerError> {
        if windows.is_empty() {
            return Err(ContainerError::InvalidTree);
        }

        if windows.len() <= MAX_CONTAINER_CHILDREN {
            // Every window gets an equal share of this container.
            let share = 1.0 / windows.len() as f64;
            let leaves: Vec<NodeId> = windows
                .iter()
                .map(|w| alloc(ContainerNode::leaf(*w, share)))
                .collect();
            return Ok(alloc(ContainerNode::container(
                Layout::SplitHorizontal,
                leaves,
                percent,
            )));
        }

        // Split into chunks so that no container exceeds
        // [`MAX_CONTAINER_CHILDREN`] direct children and every child keeps at
        // least [`MIN_CHILD_PERCENT`] of its parent. Both constraints must hold
        // on every level; oversized chunks are subdivided recursively.
        //
        // Each chunk needs at least `count * MIN_CHILD_PERCENT` windows so
        // that its share (chunk_size / count) stays at or above the minimum.
        // That bounds the number of chunks from above. It also bounds them
        // from below: no container may have more than
        // [`MAX_CONTAINER_CHILDREN`] direct children, so we need at least
        // `count / MAX_CONTAINER_CHILDREN` chunks. Oversized chunks (more than
        // `MAX_CONTAINER_CHILDREN` windows) are subdivided by the recursive
        // call below, so a chunk count that leaves a few large chunks is fine.
        let count = windows.len();
        let min_windows_per_chunk = (count as f64 * MIN_CHILD_PERCENT).ceil() as usize;
        let mut chunk_count = count / min_windows_per_chunk;
        chunk_count = chunk_count.min(MAX_CONTAINER_CHILDREN);
        chunk_count = chunk_count.max(1);

        // Distribute windows as evenly as possible: `remainder` chunks get
        // `base + 1` windows, the rest get `base`. Every chunk gets at least
        // `base >= min_windows_per_chunk` windows (because chunk_count <=
        // count / min_windows_per_chunk), so every chunk's share is at least
        // MIN_CHILD_PERCENT. Chunks with more than MAX_CONTAINER_CHILDREN
        // windows are subdivided recursively by build_horizontal_row itself.
        let base = count / chunk_count;
        let remainder = count % chunk_count;

        let mut children = Vec::new();
        let mut offset = 0usize;
        for i in 0..chunk_count {
            let chunk_size = if i < remainder { base + 1 } else { base };
            let chunk = &windows[offset..offset + chunk_size];
            offset += chunk_size;

            // Each child's share is proportional to its window count, so all
            // windows end up with the same effective width.
            let child_percent = chunk_size as f64 / count as f64;
            let child = self.build_horizontal_row(alloc, chunk, child_percent)?;
            children.push(child);
        }

        Ok(alloc(ContainerNode::container(
            Layout::SplitHorizontal,
            children,
            percent,
        )))
    }

    /// Move the client representing `window` in a geometric direction.
    pub fn move_window(
        &mut self,
        window: WindowId,
        direction: Direction,
    ) -> Result<(), ContainerError> {
        let node = self
            .node_for_window(window)
            .ok_or(ContainerError::WindowNotFound(window))?;
        self.move_node(node, direction)
    }

    /// Resize the branch containing `node` in the requested direction.
    ///
    /// The nearest ancestor container with a matching split axis is selected:
    /// horizontal for left/right and vertical for up/down. The child of that
    /// ancestor on the path to `node` is the branch whose share changes.
    /// Right and down grow that branch, while left and up shrink it. The
    /// opposite change is distributed proportionally across all siblings.
    ///
    /// Overlay containers, unary containers and ancestors with the other axis
    /// are skipped. If no matching split ancestor exists, the operation fails
    /// without changing the tree. The candidate layout is rendered before it
    /// is committed, so an error cannot leave an unrenderable nested tree.
    pub fn resize_toward(
        &mut self,
        node: NodeId,
        direction: Direction,
        delta: f64,
    ) -> Result<(), ContainerError> {
        if !delta.is_finite() || delta < 0.0 {
            return Err(ContainerError::InvalidTree);
        }
        self.required_node(node)?;

        let requested_orientation = match direction {
            Direction::Left | Direction::Right => Orientation::Horizontal,
            Direction::Up | Direction::Down => Orientation::Vertical,
        };
        let signed_delta = match direction {
            Direction::Right | Direction::Down => delta,
            Direction::Left | Direction::Up => -delta,
        };

        // Walk from `node` towards the root. `branch` is the child of the
        // current ancestor on the path to the requested node.
        let mut branch = node;
        let _split_parent = loop {
            let parent = self.parent_of(branch).ok_or(ContainerError::NoParent)?;
            let parent_model = self.required_node(parent)?;
            if parent_model.layout.orientation() == Some(requested_orientation)
                && parent_model.children.len() > 1
            {
                break parent;
            }
            branch = parent;
        };

        // Work on a clone so both percentage validation and the render probe
        // are atomic with respect to the live tree.
        let mut candidate = self.clone();
        candidate.resize_node(branch, signed_delta)?;
        candidate
            .render_screen()
            .map_err(|_| ContainerError::ShareTooSmall)?;
        *self = candidate;
        Ok(())
    }

    /// Grow or shrink a node's share of its parent.
    ///
    /// A positive delta grows the node and a negative delta shrinks it. The
    /// opposite change is distributed across its siblings.
    pub fn resize_node(&mut self, node: NodeId, delta: f64) -> Result<(), ContainerError> {
        if !delta.is_finite() {
            return Err(ContainerError::InvalidTree);
        }
        let parent = self.parent_of(node).ok_or(ContainerError::NoParent)?;
        if self.required_node(parent)?.layout.orientation().is_none() {
            return Err(ContainerError::InvalidTree);
        }
        let old = self.required_node(node)?.percent;
        let new = (old + delta).clamp(MIN_CHILD_PERCENT, MAX_CHILD_PERCENT);
        let remaining = 1.0 - new;
        let sibling_total: f64 = self
            .required_node(parent)?
            .children
            .iter()
            .filter(|child| **child != node)
            .map(|child| self.node(*child).map(|model| model.percent).unwrap_or(0.0))
            .sum();
        if sibling_total <= 0.0 && remaining > 0.0 {
            return Err(ContainerError::ShareTooSmall);
        }
        let mut sibling_shares = Vec::new();
        for child in self.required_node(parent)?.children.clone() {
            if child == node {
                continue;
            }
            let share = self.required_node(child)?.percent / sibling_total * remaining;
            sibling_shares.push((child, share));
        }
        if sibling_shares
            .iter()
            .any(|(_, share)| *share < MIN_CHILD_PERCENT - PERCENT_EPSILON)
        {
            return Err(ContainerError::ShareTooSmall);
        }
        self.node_mut(node)?.percent = new;
        for (child, share) in sibling_shares {
            self.node_mut(child)?.percent = share;
        }
        Ok(())
    }

    /// Calculate the layout frame for a subtree.
    pub fn render(
        &self,
        node: NodeId,
        area: Rect,
        metrics: LayoutMetrics,
    ) -> Result<LayoutFrame, crate::layout::LayoutError> {
        calculate_layout(self, node, area, metrics)
    }

    /// Calculate the layout frame for the whole tree on its current screen.
    pub fn render_screen(&self) -> Result<LayoutFrame, crate::layout::LayoutError> {
        let root = self
            .root
            .ok_or(crate::layout::LayoutError::NodeNotFound(0))?;
        self.render(root, self.screen, LayoutMetrics::NONE)
    }

    /// Verify all structural and percentage invariants.
    pub fn check_invariants(&self) -> Result<(), ContainerError> {
        let live = self.node_count();
        let Some(root) = self.root else {
            return if live == 0 && self.focused.is_none() {
                Ok(())
            } else {
                Err(ContainerError::InvalidTree)
            };
        };

        let mut parents: HashMap<NodeId, NodeId> = HashMap::new();
        let mut windows = HashSet::new();
        for (index, slot) in self.nodes.iter().enumerate() {
            let Some(model) = slot else {
                continue;
            };
            let node = index as NodeId;
            if !model.percent.is_finite()
                || model.percent < MIN_CHILD_PERCENT - PERCENT_EPSILON
                || model.percent > MAX_CHILD_PERCENT
            {
                return Err(ContainerError::InvalidTree);
            }
            if node == root && (model.percent - 1.0).abs() > PERCENT_EPSILON {
                return Err(ContainerError::InvalidTree);
            }
            match model.kind {
                NodeKind::Leaf => {
                    if !model.children.is_empty()
                        || !model.focus_order.is_empty()
                        || model.client.is_none()
                    {
                        return Err(ContainerError::InvalidTree);
                    }
                    let Some(window) = model.client else {
                        return Err(ContainerError::InvalidTree);
                    };
                    if !windows.insert(window) {
                        return Err(ContainerError::InvalidTree);
                    }
                }
                NodeKind::Container => {
                    if model.client.is_some()
                        || model.children.is_empty()
                        || model.children.len() > MAX_CONTAINER_CHILDREN
                    {
                        return Err(ContainerError::InvalidTree);
                    }
                    let child_set: HashSet<NodeId> = model.children.iter().copied().collect();
                    let focus_set: HashSet<NodeId> = model.focus_order.iter().copied().collect();
                    if model.children.len() != child_set.len()
                        || model.focus_order.len() != focus_set.len()
                        || child_set != focus_set
                    {
                        return Err(ContainerError::InvalidTree);
                    }
                    let percent_sum: f64 = model
                        .children
                        .iter()
                        .map(|child| self.node(*child).map(|node| node.percent))
                        .sum::<Option<f64>>()
                        .ok_or(ContainerError::InvalidTree)?;
                    if (percent_sum - 1.0).abs() > PERCENT_EPSILON {
                        return Err(ContainerError::InvalidTree);
                    }
                    for child in &model.children {
                        if parents.insert(*child, node).is_some() {
                            return Err(ContainerError::InvalidTree);
                        }
                    }
                }
            }
        }

        // Every live node must have exactly one parent, except the root.
        for (index, slot) in self.nodes.iter().enumerate() {
            if slot.is_none() {
                continue;
            }
            let node = index as NodeId;
            if node != root && !parents.contains_key(&node) {
                return Err(ContainerError::InvalidTree);
            }
        }

        // Parent links form a tree, so following them must terminate.
        let mut current = root;
        let mut steps = 0usize;
        while let Some(parent) = parents.get(&current).copied() {
            steps += 1;
            if steps > live {
                return Err(ContainerError::InvalidTree);
            }
            current = parent;
        }
        if current != root {
            return Err(ContainerError::InvalidTree);
        }

        let mut reachable = HashSet::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if !reachable.insert(node) {
                return Err(ContainerError::InvalidTree);
            }
            if let Some(model) = self.node(node)
                && model.is_container()
            {
                stack.extend(model.children.iter().copied());
            }
        }
        if reachable.len() != live {
            return Err(ContainerError::InvalidTree);
        }

        if self
            .focused
            .is_some_and(|focused| !reachable.contains(&focused))
        {
            return Err(ContainerError::InvalidTree);
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn required_node(&self, node: NodeId) -> Result<&ContainerNode, ContainerError> {
        self.node(node).ok_or(ContainerError::NodeNotFound(node))
    }

    pub(crate) fn node_mut(&mut self, node: NodeId) -> Result<&mut ContainerNode, ContainerError> {
        self.nodes
            .get_mut(node as usize)
            .and_then(Option::as_mut)
            .ok_or(ContainerError::NodeNotFound(node))
    }

    pub(crate) fn alloc(&mut self, node: ContainerNode) -> NodeId {
        if let Some(id) = self.free.pop() {
            self.nodes[id as usize] = Some(node);
            id
        } else {
            self.nodes.push(Some(node));
            (self.nodes.len() - 1) as NodeId
        }
    }

    fn dealloc_subtree(&mut self, node: NodeId) {
        let mut stack = vec![node];
        while let Some(current) = stack.pop() {
            if let Some(model) = self
                .nodes
                .get_mut(current as usize)
                .and_then(Option::as_mut)
            {
                stack.extend(model.children.iter().copied());
                model.children.clear();
                model.focus_order.clear();
            }
            if let Some(slot) = self.nodes.get_mut(current as usize) {
                *slot = None;
                self.free.push(current);
            }
        }
    }

    fn collect_windows(&self, node: NodeId, output: &mut Vec<WindowId>) {
        let Some(model) = self.node(node) else {
            return;
        };
        if model.is_leaf() {
            if let Some(window) = model.client {
                output.push(window);
            }
            return;
        }
        for child in &model.children {
            self.collect_windows(*child, output);
        }
    }

    fn subtree_ids(&self, node: NodeId) -> HashSet<NodeId> {
        let mut result = HashSet::new();
        let mut stack = vec![node];
        while let Some(current) = stack.pop() {
            if !result.insert(current) {
                continue;
            }
            if let Some(model) = self.node(current) {
                stack.extend(model.children.iter().copied());
            }
        }
        result
    }

    fn descend_focused(&self, node: NodeId) -> Option<NodeId> {
        let mut current = node;
        loop {
            let model = self.node(current)?;
            if model.is_leaf() {
                return Some(current);
            }
            current = *model.focus_order.first()?;
        }
    }

    pub(crate) fn first_focused_leaf(&self, node: NodeId) -> Option<NodeId> {
        self.descend_focused(node)
    }

    fn promote_in_focus_order(&mut self, node: NodeId) {
        let mut child = node;
        while let Some(parent) = self.parent_of(child) {
            let Ok(model) = self.node_mut(parent) else {
                break;
            };
            if let Some(index) = model
                .focus_order
                .iter()
                .position(|candidate| *candidate == child)
            {
                let child = model.focus_order.remove(index);
                model.focus_order.insert(0, child);
            }
            child = parent;
        }
    }

    fn replace_child(
        &mut self,
        parent: NodeId,
        old: NodeId,
        new: NodeId,
    ) -> Result<(), ContainerError> {
        let model = self.node_mut(parent)?;
        let index = model
            .children
            .iter()
            .position(|child| *child == old)
            .ok_or(ContainerError::InvalidTree)?;
        model.children[index] = new;
        let focus_index = model
            .focus_order
            .iter()
            .position(|child| *child == old)
            .ok_or(ContainerError::InvalidTree)?;
        model.focus_order[focus_index] = new;
        Ok(())
    }

    fn remove_child(&mut self, parent: NodeId, child: NodeId) {
        if let Some(model) = self.nodes.get_mut(parent as usize).and_then(Option::as_mut) {
            model.children.retain(|candidate| *candidate != child);
            model.focus_order.retain(|candidate| *candidate != child);
        }
    }

    /// Give a newly inserted child a valid share.
    ///
    /// The normal case is an i3-style 50/50 split of the focused sibling's
    /// share: the reference keeps one half, the new child receives the other
    /// half and all other children keep their shares. If the reference is too
    /// small to split, the new child receives the minimum share and the
    /// existing shares are scaled proportionally while respecting the same
    /// minimum.
    fn redistribute_inserted_child(
        &mut self,
        parent: NodeId,
        inserted: NodeId,
        reference: Option<NodeId>,
    ) -> Result<(), ContainerError> {
        let children = self.required_node(parent)?.children.clone();
        if !children.contains(&inserted) {
            return Err(ContainerError::InvalidTree);
        }
        let existing: Vec<NodeId> = children
            .iter()
            .copied()
            .filter(|child| *child != inserted)
            .collect();
        if existing.is_empty() {
            self.node_mut(inserted)?.percent = 1.0;
            return Ok(());
        }

        if let Some(reference) = reference
            && existing.contains(&reference)
        {
            let reference_share = self.required_node(reference)?.percent;
            let half = reference_share / 2.0;
            if half >= MIN_CHILD_PERCENT - PERCENT_EPSILON {
                self.node_mut(inserted)?.percent = half;
                self.node_mut(reference)?.percent = reference_share - half;
                return Ok(());
            }
        }

        // The focused share cannot be halved without violating the minimum.
        // Give the new child the minimum and redistribute the remainder among
        // the existing children, proportionally and without starving any of
        // them.
        let weights: Vec<f64> = existing
            .iter()
            .map(|child| self.required_node(*child).map(|node| node.percent))
            .collect::<Result<_, _>>()?;
        let target = 1.0 - MIN_CHILD_PERCENT;
        let shares = proportional_shares_with_floor(&weights, target, MIN_CHILD_PERCENT)
            .ok_or(ContainerError::InsufficientShare { parent })?;
        for (child, share) in existing.iter().zip(shares) {
            self.node_mut(*child)?.percent = share;
        }
        self.node_mut(inserted)?.percent = MIN_CHILD_PERCENT;
        Ok(())
    }

    fn redistribute_children(&mut self, parent: NodeId) {
        let Some(model) = self.node(parent) else {
            return;
        };
        let children = model.children.clone();
        if children.is_empty() {
            return;
        }
        let old_total: f64 = children
            .iter()
            .map(|child| self.node(*child).map(|node| node.percent).unwrap_or(0.0))
            .sum();
        // A newly inserted child starts with zero percent. Existing children
        // keep their relative ratios while making room for it. Otherwise this
        // is a removal or a structural move, and the surviving shares are
        // normalized back to one.
        let inserted = children
            .iter()
            .filter(|child| self.node(**child).is_some_and(|node| node.percent == 0.0))
            .count();
        let new_child_share = if inserted == 1 {
            Some(1.0 / children.len() as f64)
        } else {
            None
        };
        for child in &children {
            let weight = self.node(*child).map(|node| node.percent).unwrap_or(0.0);
            let percent = match new_child_share {
                Some(new_share) if weight == 0.0 => new_share,
                Some(new_share) if old_total > 0.0 => weight / old_total * (1.0 - new_share),
                Some(new_share) => new_share,
                None if old_total > 0.0 => weight / old_total,
                None => 1.0 / children.len() as f64,
            };
            if let Ok(node) = self.node_mut(*child) {
                node.percent = percent;
            }
        }
        let total: f64 = children
            .iter()
            .map(|child| self.node(*child).map(|node| node.percent).unwrap_or(0.0))
            .sum();
        if total > 0.0 {
            for child in &children {
                if let Ok(node) = self.node_mut(*child) {
                    node.percent /= total;
                }
            }
        }
    }

    fn collapse_empty_ancestors(&mut self, mut parent: NodeId) {
        loop {
            let Some(model) = self.node(parent) else {
                return;
            };
            if !model.children.is_empty() {
                return;
            }
            let grandparent = self.parent_of(parent);
            if let Some(grandparent) = grandparent {
                self.remove_child(grandparent, parent);
                self.redistribute_children(grandparent);
            } else {
                self.root = None;
            }
            if let Some(slot) = self.nodes.get_mut(parent as usize) {
                *slot = None;
                self.free.push(parent);
            }
            let Some(grandparent) = grandparent else {
                return;
            };
            parent = grandparent;
        }
    }

    fn find_redundant_chain(&self) -> Option<(NodeId, NodeId, NodeId)> {
        for (index, slot) in self.nodes.iter().enumerate() {
            let Some(middle) = slot else {
                continue;
            };
            if !middle.is_container() || middle.children.len() != 1 {
                continue;
            }
            let node = index as NodeId;
            // Every missing prerequisite only disqualifies this candidate.
            // In particular, a root has no parent but must not hide a valid
            // redundant chain elsewhere in the tree.
            let Some(parent) = self.parent_of(node) else {
                continue;
            };
            let Some(parent_axis) = self
                .node(parent)
                .and_then(|model| model.layout.orientation())
            else {
                continue;
            };
            let Some(middle_axis) = middle.layout.orientation() else {
                continue;
            };
            let inner = middle.children[0];
            let Some(inner_model) = self.node(inner) else {
                continue;
            };
            if !inner_model.is_container() {
                continue;
            }
            let Some(inner_axis) = inner_model.layout.orientation() else {
                continue;
            };
            if middle_axis != inner_axis && parent_axis == inner_axis {
                return Some((node, inner, parent));
            }
        }
        None
    }

    fn flatten_chain(
        &mut self,
        middle: NodeId,
        inner: NodeId,
        parent: NodeId,
    ) -> Result<(), ContainerError> {
        let grandchildren = self.required_node(inner)?.children.clone();
        let inner_focus = self.required_node(inner)?.focus_order.clone();
        let middle_percent = self.required_node(middle)?.percent;
        let inner_total: f64 = grandchildren
            .iter()
            .map(|child| self.node(*child).map(|node| node.percent).unwrap_or(0.0))
            .sum();
        let resulting_count = self.required_node(parent)?.children.len() - 1 + grandchildren.len();
        if resulting_count > MAX_CONTAINER_CHILDREN {
            return Err(ContainerError::TooManyChildren {
                parent,
                limit: MAX_CONTAINER_CHILDREN,
            });
        }

        if let Ok(model) = self.node_mut(parent) {
            if let Some(index) = model.children.iter().position(|child| *child == middle) {
                model
                    .children
                    .splice(index..=index, grandchildren.iter().copied());
            }
            if let Some(index) = model.focus_order.iter().position(|child| *child == middle) {
                model.focus_order.remove(index);
                for (offset, child) in inner_focus.iter().enumerate() {
                    model.focus_order.insert(index + offset, *child);
                }
            }
        }

        for child in &grandchildren {
            let weight = self.node(*child).map(|node| node.percent).unwrap_or(0.0);
            let percent = if inner_total > 0.0 {
                weight / inner_total * middle_percent
            } else {
                middle_percent / grandchildren.len().max(1) as f64
            };
            if let Ok(node) = self.node_mut(*child) {
                node.percent = percent;
            }
        }
        self.redistribute_children(parent);

        if self.focused == Some(middle) || self.focused == Some(inner) {
            self.focused = grandchildren.first().copied();
        }

        if let Some(slot) = self.nodes.get_mut(inner as usize) {
            *slot = None;
            self.free.push(inner);
        }
        if let Some(slot) = self.nodes.get_mut(middle as usize) {
            *slot = None;
            self.free.push(middle);
        }
        if let Some(focused) = self.focused {
            self.promote_in_focus_order(focused);
        }
        Ok(())
    }

    fn find_move_target(
        &self,
        node: NodeId,
        direction: Direction,
        frame: &LayoutFrame,
    ) -> Result<(NodeId, NodeId), ContainerError> {
        let mut current = node;
        loop {
            let parent = self
                .parent_of(current)
                .ok_or(ContainerError::NoTarget(direction))?;
            let source_rect = frame
                .node_rect(current)
                .ok_or(ContainerError::InvalidTree)?;
            let mut best: Option<(i64, NodeId)> = None;
            for child in &self.required_node(parent)?.children {
                if *child == current {
                    continue;
                }
                let Some(rect) = frame.node_rect(*child) else {
                    continue;
                };
                if let Some(score) = directional_score(source_rect, rect, direction)
                    && best.is_none_or(|(best_score, _)| score < best_score)
                {
                    best = Some((score, *child));
                }
            }
            if let Some((_, target)) = best {
                return Ok((target, parent));
            }
            current = parent;
        }
    }

    fn reorder_child(
        &mut self,
        parent: NodeId,
        child: NodeId,
        target: NodeId,
        direction: Direction,
    ) {
        let Ok(model) = self.node_mut(parent) else {
            return;
        };
        model.children.retain(|candidate| *candidate != child);
        let target_index = model
            .children
            .iter()
            .position(|candidate| *candidate == target)
            .unwrap_or(model.children.len());
        let insert_index = match direction {
            Direction::Left | Direction::Up => target_index,
            Direction::Right | Direction::Down => target_index + 1,
        };
        model.children.insert(insert_index, child);
    }

    fn detach_child(&mut self, parent: NodeId, child: NodeId) {
        self.remove_child(parent, child);
        self.redistribute_children(parent);
    }

    fn attach_child(
        &mut self,
        parent: NodeId,
        target: NodeId,
        child: NodeId,
        direction: Direction,
    ) {
        if let Ok(source) = self.node_mut(child) {
            source.percent = 0.0;
        }
        let Ok(model) = self.node_mut(parent) else {
            return;
        };
        let target_index = model
            .children
            .iter()
            .position(|candidate| *candidate == target)
            .unwrap_or(model.children.len());
        let insert_index = match direction {
            Direction::Left | Direction::Up => target_index,
            Direction::Right | Direction::Down => target_index + 1,
        };
        model.children.insert(insert_index, child);
        model.focus_order.insert(0, child);
        self.redistribute_children(parent);
    }

    fn wrap_pair(
        &mut self,
        parent: NodeId,
        target: NodeId,
        source: NodeId,
        orientation: Orientation,
        direction: Direction,
    ) {
        let target_percent = self.node(target).map(|node| node.percent).unwrap_or(0.5);
        let (first, second) = match direction {
            Direction::Left | Direction::Up => (source, target),
            Direction::Right | Direction::Down => (target, source),
        };
        let wrapper = self.alloc(ContainerNode::container(
            Layout::from_orientation(orientation),
            vec![first, second],
            target_percent,
        ));
        if let Ok(node) = self.node_mut(first) {
            node.percent = 0.5;
        }
        if let Ok(node) = self.node_mut(second) {
            node.percent = 0.5;
        }
        if let Ok(model) = self.node_mut(parent) {
            if let Some(index) = model.children.iter().position(|child| *child == target) {
                model.children[index] = wrapper;
            }
            if let Some(index) = model.focus_order.iter().position(|child| *child == target) {
                model.focus_order[index] = wrapper;
            }
        }
        self.redistribute_children(parent);
    }
}

/// Distribute `target` proportionally among `weights` while keeping every
/// share at least `floor`.
///
/// If proportional allocation would starve an entry, that entry is fixed at
/// the floor and the remaining space is redistributed among the others. The
/// function returns `None` when the requested total cannot satisfy all floors.
fn proportional_shares_with_floor(weights: &[f64], target: f64, floor: f64) -> Option<Vec<f64>> {
    if weights.is_empty() || !target.is_finite() || !floor.is_finite() || floor < 0.0 {
        return None;
    }
    let count = weights.len();
    if target < count as f64 * floor - PERCENT_EPSILON {
        return None;
    }

    let mut result = vec![0.0; count];
    let mut active = vec![true; count];
    let mut remaining_target = target;
    let mut remaining_weight: f64 = weights.iter().sum();
    if remaining_weight <= 0.0 {
        return None;
    }

    loop {
        let active_indices: Vec<usize> = (0..count).filter(|index| active[*index]).collect();
        if active_indices.is_empty() {
            return (remaining_target.abs() <= PERCENT_EPSILON).then_some(result);
        }
        if remaining_target < active_indices.len() as f64 * floor - PERCENT_EPSILON {
            return None;
        }

        let mut proposals = Vec::with_capacity(active_indices.len());
        for index in &active_indices {
            proposals.push((
                weights[*index] / remaining_weight * remaining_target,
                *index,
            ));
        }
        let starved: Vec<usize> = proposals
            .iter()
            .filter(|(share, _)| *share < floor - PERCENT_EPSILON)
            .map(|(_, index)| *index)
            .collect();
        if starved.is_empty() {
            for (share, index) in proposals {
                result[index] = share;
            }
            return Some(result);
        }

        for index in starved {
            result[index] = floor;
            active[index] = false;
            remaining_target -= floor;
            remaining_weight -= weights[index];
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests for build_horizontal_row (called directly, no X11 windows needed)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod build_horizontal_row_tests {
    use super::*;

    /// Collect all leaf window IDs in geometric order.
    fn collect_leaves(nodes: &[ContainerNode], node: NodeId) -> Vec<WindowId> {
        let model = &nodes[node as usize];
        match model.kind {
            NodeKind::Leaf => vec![model.client.unwrap()],
            NodeKind::Container => model
                .children
                .iter()
                .flat_map(|child| collect_leaves(nodes, *child))
                .collect(),
        }
    }

    /// Effective percent of each leaf (product of percents along the path from root).
    fn leaf_effective_percents(
        nodes: &[ContainerNode],
        node: NodeId,
        acc: f64,
        out: &mut Vec<(WindowId, f64)>,
    ) {
        let model = &nodes[node as usize];
        let acc = acc * model.percent;
        match model.kind {
            NodeKind::Leaf => out.push((model.client.unwrap(), acc)),
            NodeKind::Container => {
                for child in &model.children {
                    leaf_effective_percents(nodes, *child, acc, out);
                }
            }
        }
    }

    /// Check that no container exceeds MAX_CONTAINER_CHILDREN direct children.
    fn check_child_limit(nodes: &[ContainerNode], node: NodeId) {
        let model = &nodes[node as usize];
        if model.is_container() {
            assert!(
                model.children.len() <= MAX_CONTAINER_CHILDREN,
                "container {node} has {} children, limit is {}",
                model.children.len(),
                MAX_CONTAINER_CHILDREN
            );
            for child in &model.children {
                check_child_limit(nodes, *child);
            }
        }
    }

    /// Check that every node's percent is at least MIN_CHILD_PERCENT.
    fn check_min_percent(nodes: &[ContainerNode], node: NodeId) {
        let model = &nodes[node as usize];
        assert!(
            model.percent >= MIN_CHILD_PERCENT - 1e-12,
            "node {node} percent {} < MIN_CHILD_PERCENT",
            model.percent
        );
        if model.is_container() {
            for child in &model.children {
                check_min_percent(nodes, *child);
            }
        }
    }

    /// Check that every container's children percentages sum to 1.0.
    fn check_percent_sums(nodes: &[ContainerNode], node: NodeId) {
        let model = &nodes[node as usize];
        if model.is_container() {
            let sum: f64 = model
                .children
                .iter()
                .map(|c| nodes[*c as usize].percent)
                .sum();
            assert!(
                (sum - 1.0).abs() < 1e-9,
                "container {node} children percent sum is {sum}, expected 1.0"
            );
            for child in &model.children {
                check_percent_sums(nodes, *child);
            }
        }
    }

    /// Build a horizontal row for `count` windows and return the collected nodes.
    fn build_row(count: usize) -> (Vec<ContainerNode>, NodeId) {
        let mut tree = ContainerTree::new();
        let windows: Vec<WindowId> = (0..count as u32).map(WindowId).collect();
        let mut nodes: Vec<ContainerNode> = Vec::new();
        let mut alloc = |node: ContainerNode| -> NodeId {
            nodes.push(node);
            (nodes.len() - 1) as NodeId
        };
        let root = tree
            .build_horizontal_row(&mut alloc, &windows, 1.0)
            .unwrap();
        (nodes, root)
    }

    #[test]
    fn build_horizontal_row_500_windows() {
        let (nodes, root) = build_row(500);

        let root_model = &nodes[root as usize];
        assert_eq!(root_model.kind, NodeKind::Container);
        assert_eq!(root_model.layout, Layout::SplitHorizontal);
        assert!((root_model.percent - 1.0).abs() < 1e-9);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
        check_percent_sums(&nodes, root);

        let leaves = collect_leaves(&nodes, root);
        assert_eq!(leaves.len(), 500);
        let unique: std::collections::HashSet<WindowId> = leaves.iter().copied().collect();
        assert_eq!(unique.len(), 500);
        assert_eq!(leaves, (0..500).map(WindowId).collect::<Vec<_>>());

        let mut leaf_percents = Vec::new();
        leaf_effective_percents(&nodes, root, 1.0, &mut leaf_percents);
        assert_eq!(leaf_percents.len(), 500);
        let expected = 1.0 / 500.0;
        for (wid, ep) in &leaf_percents {
            assert!(
                (ep - expected).abs() < 1e-6,
                "window {wid:?} effective percent {ep} differs from expected {expected}"
            );
        }
    }

    #[test]
    fn build_horizontal_row_9901_windows_regression() {
        // Regression test for the critical edge case: after removing the active
        // window from 9,902 tiled windows, 9,901 remain. The previous logic
        // could produce 100 groups with some groups of 99 windows, whose share
        // (99/9901 ≈ 0.9999%) falls below MIN_CHILD_PERCENT (1%).
        let (nodes, root) = build_row(9901);

        let root_model = &nodes[root as usize];
        assert_eq!(root_model.kind, NodeKind::Container);
        assert_eq!(root_model.layout, Layout::SplitHorizontal);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
        check_percent_sums(&nodes, root);

        let leaves = collect_leaves(&nodes, root);
        assert_eq!(leaves.len(), 9901);
        let unique: std::collections::HashSet<WindowId> = leaves.iter().copied().collect();
        assert_eq!(unique.len(), 9901);
        assert_eq!(leaves, (0..9901).map(WindowId).collect::<Vec<_>>());

        let mut leaf_percents = Vec::new();
        leaf_effective_percents(&nodes, root, 1.0, &mut leaf_percents);
        assert_eq!(leaf_percents.len(), 9901);
        let expected = 1.0 / 9901.0;
        for (wid, ep) in &leaf_percents {
            assert!(
                (ep - expected).abs() < 1e-6,
                "window {wid:?} effective percent {ep} differs from expected {expected}"
            );
        }
    }

    #[test]
    fn build_horizontal_row_10000_windows() {
        let (nodes, root) = build_row(10000);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
        check_percent_sums(&nodes, root);

        let leaves = collect_leaves(&nodes, root);
        assert_eq!(leaves.len(), 10000);
        let unique: std::collections::HashSet<WindowId> = leaves.iter().copied().collect();
        assert_eq!(unique.len(), 10000);
        assert_eq!(leaves, (0..10000).map(WindowId).collect::<Vec<_>>());

        let mut leaf_percents = Vec::new();
        leaf_effective_percents(&nodes, root, 1.0, &mut leaf_percents);
        assert_eq!(leaf_percents.len(), 10000);
        let expected = 1.0 / 10000.0;
        for (wid, ep) in &leaf_percents {
            assert!(
                (ep - expected).abs() < 1e-6,
                "window {wid:?} effective percent {ep} differs from expected {expected}"
            );
        }
    }

    #[test]
    fn build_horizontal_row_10001_windows() {
        // 10,001 windows: 100 groups at the limit would give some groups only
        // 99 windows (below MIN_CHILD_PERCENT). We must use 99 groups instead,
        // with oversized chunks handled recursively.
        let (nodes, root) = build_row(10001);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
        check_percent_sums(&nodes, root);

        let leaves = collect_leaves(&nodes, root);
        assert_eq!(leaves.len(), 10001);
        let unique: std::collections::HashSet<WindowId> = leaves.iter().copied().collect();
        assert_eq!(unique.len(), 10001);
        assert_eq!(leaves, (0..10001).map(WindowId).collect::<Vec<_>>());

        let mut leaf_percents = Vec::new();
        leaf_effective_percents(&nodes, root, 1.0, &mut leaf_percents);
        assert_eq!(leaf_percents.len(), 10001);
        let expected = 1.0 / 10001.0;
        for (wid, ep) in &leaf_percents {
            assert!(
                (ep - expected).abs() < 1e-6,
                "window {wid:?} effective percent {ep} differs from expected {expected}"
            );
        }
    }

    #[test]
    fn build_horizontal_row_10002_windows() {
        let (nodes, root) = build_row(10002);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
        check_percent_sums(&nodes, root);

        let leaves = collect_leaves(&nodes, root);
        assert_eq!(leaves.len(), 10002);
        let unique: std::collections::HashSet<WindowId> = leaves.iter().copied().collect();
        assert_eq!(unique.len(), 10002);
        assert_eq!(leaves, (0..10002).map(WindowId).collect::<Vec<_>>());

        let mut leaf_percents = Vec::new();
        leaf_effective_percents(&nodes, root, 1.0, &mut leaf_percents);
        assert_eq!(leaf_percents.len(), 10002);
        let expected = 1.0 / 10002.0;
        for (wid, ep) in &leaf_percents {
            assert!(
                (ep - expected).abs() < 1e-6,
                "window {wid:?} effective percent {ep} differs from expected {expected}"
            );
        }
    }

    #[test]
    fn build_horizontal_row_20001_windows() {
        // Multiple recursion levels: 20,001 windows require grouping beyond
        // two levels.
        let (nodes, root) = build_row(20001);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
        check_percent_sums(&nodes, root);

        let leaves = collect_leaves(&nodes, root);
        assert_eq!(leaves.len(), 20001);
        let unique: std::collections::HashSet<WindowId> = leaves.iter().copied().collect();
        assert_eq!(unique.len(), 20001);
        assert_eq!(leaves, (0..20001).map(WindowId).collect::<Vec<_>>());

        let mut leaf_percents = Vec::new();
        leaf_effective_percents(&nodes, root, 1.0, &mut leaf_percents);
        assert_eq!(leaf_percents.len(), 20001);
        let expected = 1.0 / 20001.0;
        for (wid, ep) in &leaf_percents {
            assert!(
                (ep - expected).abs() < 1e-6,
                "window {wid:?} effective percent {ep} differs from expected {expected}"
            );
        }
    }

    #[test]
    fn build_horizontal_row_single_window() {
        let (nodes, root) = build_row(1);

        let root_model = &nodes[root as usize];
        assert_eq!(root_model.kind, NodeKind::Container);
        assert_eq!(root_model.children.len(), 1);
        let leaf = &nodes[root_model.children[0] as usize];
        assert_eq!(leaf.kind, NodeKind::Leaf);
        assert_eq!(leaf.client, Some(WindowId(0)));
        assert!((leaf.percent - 1.0).abs() < 1e-9);

        check_child_limit(&nodes, root);
        check_min_percent(&nodes, root);
    }
}
