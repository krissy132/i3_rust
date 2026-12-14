//! Versioned snapshots for the n-ary container tree.
//!
//! This is a separate schema from the legacy binary [`crate::TreeSnapshot`].
//! The outer session-state format can embed it after the WM has been migrated;
//! keeping the schemas separate prevents one version number from acquiring
//! two incompatible meanings.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::container::{
    ContainerTree, MAX_CHILD_PERCENT, MAX_CONTAINER_CHILDREN, MIN_CHILD_PERCENT,
};
use crate::model::{ContainerNode, Layout, NodeId, WindowId};
use crate::rect::Rect;
use crate::snapshot::{
    MAX_SNAPSHOT_DEPTH, MAX_SNAPSHOT_NODES, SnapshotError, SnapshotNode, TreeSnapshot,
};

/// Version of the n-ary container snapshot schema.
pub const CONTAINER_SNAPSHOT_VERSION: u32 = 1;

/// Tolerance used when checking sibling percentage sums.
const PERCENT_EPSILON: f64 = 1e-9;

/// A versioned snapshot of one [`ContainerTree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerTreeSnapshot {
    /// Format version; see [`CONTAINER_SNAPSHOT_VERSION`].
    pub version: u32,
    /// Flat arena of tree nodes.
    pub nodes: Vec<ContainerSnapshotNode>,
    /// Arena index of the root node.
    pub root: Option<NodeId>,
    /// Arena index of the focused node. A focused node may be a container.
    pub focused: Option<NodeId>,
}

/// One node in a [`ContainerTreeSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContainerSnapshotNode {
    /// A managed client.
    Leaf {
        /// The client represented by this leaf.
        window: WindowId,
        /// The leaf's share of its parent.
        percent: f64,
    },
    /// A container with an arbitrary number of children.
    Container {
        /// How the children are arranged.
        layout: Layout,
        /// Children in geometric order.
        children: Vec<NodeId>,
        /// Children in most-recently-used order.
        focus_order: Vec<NodeId>,
        /// The container's share of its parent.
        percent: f64,
    },
}

/// Why a container snapshot was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ContainerSnapshotError {
    /// The snapshot uses a schema version this build does not understand.
    #[error("unsupported container snapshot version {found} (this build supports {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
    /// The snapshot contains too many nodes.
    #[error("container snapshot has {count} nodes, more than the limit of {limit}")]
    TooManyNodes { count: usize, limit: usize },
    /// The snapshot tree is too deep.
    #[error("container snapshot tree is deeper than the limit of {limit}")]
    TooDeep { limit: usize },
    /// The root index is outside the arena.
    #[error("container snapshot root index {root} is out of range for {len} nodes")]
    RootOutOfRange { root: NodeId, len: usize },
    /// A child index is outside the arena.
    #[error("container snapshot references node {index}, which is out of range for {len} nodes")]
    DanglingIndex { index: NodeId, len: usize },
    /// A node is reachable more than once.
    #[error("container snapshot node {index} is reachable more than once")]
    DuplicateNode { index: NodeId },
    /// A node exists but is not reachable from the root.
    #[error("container snapshot node {index} is not reachable from the root")]
    OrphanNode { index: NodeId },
    /// Nodes exist but the snapshot has no root.
    #[error("container snapshot has {count} nodes but no root")]
    OrphanNodes { count: usize },
    /// A container has more direct children than the model permits.
    #[error("container snapshot node {index} has more than {limit} children")]
    TooManyChildren { index: NodeId, limit: usize },
    /// The same client occurs in more than one leaf.
    #[error("window {} appears more than once in the container snapshot", .0.0)]
    DuplicateWindow(WindowId),
    /// Window id zero is never valid.
    #[error("window id {} is not a valid client", .0.0)]
    InvalidWindow(WindowId),
    /// A node percentage is outside the valid range.
    #[error("container snapshot node {index} has an invalid percentage")]
    InvalidPercent { index: NodeId },
    /// Sibling percentages do not sum to one.
    #[error("container snapshot node {index} has child percentages that do not sum to one")]
    InvalidPercentSum { index: NodeId },
    /// A container's geometric and focus child sets differ.
    #[error("container snapshot node {index} has inconsistent focus order")]
    InvalidFocusOrder { index: NodeId },
    /// The focused node does not exist or is unreachable.
    #[error("container snapshot focus node {0} is invalid")]
    InvalidFocus(NodeId),
    /// The restored tree failed its invariant check.
    #[error("container snapshot produced an inconsistent tree")]
    InvalidTree,
    /// A legacy binary snapshot could not be migrated.
    #[error("legacy tree snapshot is invalid: {0}")]
    LegacySnapshot(#[from] SnapshotError),
}

impl ContainerTreeSnapshot {
    /// An empty snapshot at the current schema version.
    pub fn empty() -> Self {
        Self {
            version: CONTAINER_SNAPSHOT_VERSION,
            nodes: Vec::new(),
            root: None,
            focused: None,
        }
    }

    /// Validate the snapshot without allocating a tree.
    pub fn validate(&self) -> Result<(), ContainerSnapshotError> {
        if self.version != CONTAINER_SNAPSHOT_VERSION {
            return Err(ContainerSnapshotError::UnsupportedVersion {
                found: self.version,
                supported: CONTAINER_SNAPSHOT_VERSION,
            });
        }
        if self.nodes.len() > MAX_SNAPSHOT_NODES {
            return Err(ContainerSnapshotError::TooManyNodes {
                count: self.nodes.len(),
                limit: MAX_SNAPSHOT_NODES,
            });
        }

        let Some(root) = self.root else {
            if !self.nodes.is_empty() {
                return Err(ContainerSnapshotError::OrphanNodes {
                    count: self.nodes.len(),
                });
            }
            if let Some(focused) = self.focused {
                return Err(ContainerSnapshotError::InvalidFocus(focused));
            }
            return Ok(());
        };
        if root as usize >= self.nodes.len() {
            return Err(ContainerSnapshotError::RootOutOfRange {
                root,
                len: self.nodes.len(),
            });
        }
        let root_percent = match &self.nodes[root as usize] {
            ContainerSnapshotNode::Leaf { percent, .. }
            | ContainerSnapshotNode::Container { percent, .. } => *percent,
        };
        if (root_percent - 1.0).abs() > PERCENT_EPSILON {
            return Err(ContainerSnapshotError::InvalidPercent { index: root });
        }

        let mut visited = vec![false; self.nodes.len()];
        let mut windows = HashSet::new();
        let mut stack = vec![(root, 1usize)];
        while let Some((index, depth)) = stack.pop() {
            if depth > MAX_SNAPSHOT_DEPTH {
                return Err(ContainerSnapshotError::TooDeep {
                    limit: MAX_SNAPSHOT_DEPTH,
                });
            }
            let Some(seen) = visited.get_mut(index as usize) else {
                return Err(ContainerSnapshotError::DanglingIndex {
                    index,
                    len: self.nodes.len(),
                });
            };
            if *seen {
                return Err(ContainerSnapshotError::DuplicateNode { index });
            }
            *seen = true;

            match &self.nodes[index as usize] {
                ContainerSnapshotNode::Leaf { window, percent } => {
                    validate_percent(index, *percent)?;
                    if window.0 == 0 {
                        return Err(ContainerSnapshotError::InvalidWindow(*window));
                    }
                    if !windows.insert(*window) {
                        return Err(ContainerSnapshotError::DuplicateWindow(*window));
                    }
                }
                ContainerSnapshotNode::Container {
                    children,
                    focus_order,
                    percent,
                    ..
                } => {
                    validate_percent(index, *percent)?;
                    if children.is_empty() {
                        return Err(ContainerSnapshotError::InvalidFocusOrder { index });
                    }
                    if children.len() > MAX_CONTAINER_CHILDREN {
                        return Err(ContainerSnapshotError::TooManyChildren {
                            index,
                            limit: MAX_CONTAINER_CHILDREN,
                        });
                    }
                    let child_set: HashSet<NodeId> = children.iter().copied().collect();
                    let focus_set: HashSet<NodeId> = focus_order.iter().copied().collect();
                    if children.len() != child_set.len()
                        || focus_order.len() != focus_set.len()
                        || child_set != focus_set
                    {
                        return Err(ContainerSnapshotError::InvalidFocusOrder { index });
                    }
                    let mut sum = 0.0;
                    for child in children {
                        let Some(child_node) = self.nodes.get(*child as usize) else {
                            return Err(ContainerSnapshotError::DanglingIndex {
                                index: *child,
                                len: self.nodes.len(),
                            });
                        };
                        let child_percent = match child_node {
                            ContainerSnapshotNode::Leaf { percent, .. }
                            | ContainerSnapshotNode::Container { percent, .. } => *percent,
                        };
                        validate_percent(*child, child_percent)?;
                        sum += child_percent;
                    }
                    if (sum - 1.0).abs() > PERCENT_EPSILON {
                        return Err(ContainerSnapshotError::InvalidPercentSum { index });
                    }
                    for child in children {
                        stack.push((*child, depth + 1));
                    }
                }
            }
        }

        if let Some(index) = visited.iter().position(|seen| !seen) {
            return Err(ContainerSnapshotError::OrphanNode {
                index: index as NodeId,
            });
        }
        if let Some(focused) = self.focused
            && !visited.get(focused as usize).copied().unwrap_or(false)
        {
            return Err(ContainerSnapshotError::InvalidFocus(focused));
        }
        Ok(())
    }
}

fn convert_legacy_node(
    tree: &mut ContainerTree,
    snapshot: &TreeSnapshot,
    index: NodeId,
    share: f64,
    memo: &mut Vec<Option<NodeId>>,
) -> Result<NodeId, ContainerSnapshotError> {
    if let Some(built) = memo.get(index as usize).copied().flatten() {
        return Ok(built);
    }
    let Some(node) = snapshot.nodes.get(index as usize) else {
        return Err(ContainerSnapshotError::DanglingIndex {
            index,
            len: snapshot.nodes.len(),
        });
    };
    let built = match node {
        SnapshotNode::Leaf { window } => tree.alloc(ContainerNode::leaf(*window, share)),
        SnapshotNode::Split {
            orientation,
            percent,
            first,
            second,
        } => {
            let first = convert_legacy_node(tree, snapshot, *first, *percent, memo)?;
            let second = convert_legacy_node(tree, snapshot, *second, 1.0 - *percent, memo)?;
            tree.alloc(ContainerNode::container(
                Layout::from_orientation(*orientation),
                vec![first, second],
                share,
            ))
        }
    };
    if let Some(slot) = memo.get_mut(index as usize) {
        *slot = Some(built);
    }
    Ok(built)
}

fn validate_percent(index: NodeId, percent: f64) -> Result<(), ContainerSnapshotError> {
    if !percent.is_finite()
        || percent < MIN_CHILD_PERCENT - PERCENT_EPSILON
        || percent > MAX_CHILD_PERCENT
    {
        return Err(ContainerSnapshotError::InvalidPercent { index });
    }
    Ok(())
}

impl ContainerTree {
    /// Create a compact, deterministic snapshot of this tree.
    pub fn container_snapshot(&self) -> ContainerTreeSnapshot {
        // Compact the arena in geometric pre-order. This makes the persisted
        // order independent of arena reuse and gives restored trees the same
        // deterministic snapshot even though restoration allocates children
        // before their parent.
        let mut ordered = Vec::new();
        let mut stack = self.root.into_iter().collect::<Vec<_>>();
        while let Some(node) = stack.pop() {
            ordered.push(node);
            let Some(model) = self.node(node) else {
                continue;
            };
            for child in model.children.iter().rev() {
                stack.push(*child);
            }
        }

        let mut mapped: HashMap<NodeId, NodeId> = HashMap::new();
        for (index, node) in ordered.iter().enumerate() {
            mapped.insert(*node, index as NodeId);
        }

        let nodes = ordered
            .iter()
            .filter_map(|node| self.node(*node))
            .map(|node| match node {
                ContainerNode {
                    client: Some(window),
                    percent,
                    ..
                } => ContainerSnapshotNode::Leaf {
                    window: *window,
                    percent: *percent,
                },
                ContainerNode {
                    layout,
                    children,
                    focus_order,
                    percent,
                    ..
                } => ContainerSnapshotNode::Container {
                    layout: *layout,
                    children: children
                        .iter()
                        .filter_map(|child| mapped.get(child).copied())
                        .collect(),
                    focus_order: focus_order
                        .iter()
                        .filter_map(|child| mapped.get(child).copied())
                        .collect(),
                    percent: *percent,
                },
            })
            .collect();

        ContainerTreeSnapshot {
            version: CONTAINER_SNAPSHOT_VERSION,
            nodes,
            root: self.root.and_then(|root| mapped.get(&root).copied()),
            focused: self
                .focused
                .and_then(|focused| mapped.get(&focused).copied()),
        }
    }

    /// Restore a tree from a validated container snapshot.
    pub fn from_container_snapshot(
        snapshot: &ContainerTreeSnapshot,
        screen: Rect,
    ) -> Result<Self, ContainerSnapshotError> {
        Self::from_container_snapshot_filtered(snapshot, screen, None)
    }

    /// Restore a tree, dropping clients that no longer exist.
    pub fn from_container_snapshot_with_windows(
        snapshot: &ContainerTreeSnapshot,
        screen: Rect,
        existing: &HashSet<WindowId>,
    ) -> Result<Self, ContainerSnapshotError> {
        Self::from_container_snapshot_filtered(snapshot, screen, Some(existing))
    }

    /// Migrate a legacy binary tree snapshot to the n-ary model.
    ///
    /// The binary topology is preserved as nested two-child containers, so the
    /// resulting geometry is pixel-identical to the legacy tree. The legacy
    /// global focus becomes the most-recently-used path through the new tree;
    /// historical sibling focus order cannot be recovered from v1 data.
    pub fn from_legacy_tree_snapshot(
        snapshot: &TreeSnapshot,
        screen: Rect,
    ) -> Result<Self, ContainerSnapshotError> {
        snapshot.validate()?;
        let mut tree = ContainerTree::with_screen(screen);
        let Some(root) = snapshot.root else {
            return Ok(tree);
        };
        let mut memo = vec![None; snapshot.nodes.len()];
        tree.root = Some(convert_legacy_node(
            &mut tree, snapshot, root, 1.0, &mut memo,
        )?);

        let focused = snapshot
            .focused
            .and_then(|window| tree.node_for_window(window))
            .or_else(|| tree.root.and_then(|root| tree.first_focused_leaf(root)));
        if let Some(focused) = focused {
            tree.focus_node(focused)
                .map_err(|_| ContainerSnapshotError::InvalidTree)?;
        }
        tree.check_invariants()
            .map_err(|_| ContainerSnapshotError::InvalidTree)?;
        Ok(tree)
    }

    fn from_container_snapshot_filtered(
        snapshot: &ContainerTreeSnapshot,
        screen: Rect,
        existing: Option<&HashSet<WindowId>>,
    ) -> Result<Self, ContainerSnapshotError> {
        snapshot.validate()?;
        let mut tree = ContainerTree::with_screen(screen);
        let Some(root) = snapshot.root else {
            return Ok(tree);
        };

        let mut memo = vec![None; snapshot.nodes.len()];
        tree.root = tree.build_snapshot_node(snapshot, root, existing, &mut memo)?;
        tree.focused = snapshot
            .focused
            .and_then(|focused| memo.get(focused as usize).copied().flatten().flatten());
        if tree.focused.is_none() {
            tree.focused = tree.root.and_then(|root| tree.first_focused_leaf(root));
        }
        tree.check_invariants()
            .map_err(|_| ContainerSnapshotError::InvalidTree)?;
        Ok(tree)
    }

    fn build_snapshot_node(
        &mut self,
        snapshot: &ContainerTreeSnapshot,
        index: NodeId,
        existing: Option<&HashSet<WindowId>>,
        memo: &mut Vec<Option<Option<NodeId>>>,
    ) -> Result<Option<NodeId>, ContainerSnapshotError> {
        if let Some(slot) = memo.get(index as usize)
            && let Some(built) = *slot
        {
            return Ok(built);
        }
        let Some(node) = snapshot.nodes.get(index as usize) else {
            return Err(ContainerSnapshotError::DanglingIndex {
                index,
                len: snapshot.nodes.len(),
            });
        };

        let built = match node {
            ContainerSnapshotNode::Leaf { window, percent } => {
                let keep = existing.is_none_or(|windows| windows.contains(window));
                if keep {
                    Some(self.alloc(ContainerNode::leaf(*window, *percent)))
                } else {
                    None
                }
            }
            ContainerSnapshotNode::Container {
                layout,
                children,
                focus_order,
                percent,
            } => {
                let original_count = children.len();
                let mut built_children = Vec::new();
                let mut built_focus = Vec::new();
                for child in children {
                    if let Some(built) =
                        self.build_snapshot_node(snapshot, *child, existing, memo)?
                    {
                        built_children.push((*child, built));
                    }
                }
                for child in focus_order {
                    if let Some(built) =
                        self.build_snapshot_node(snapshot, *child, existing, memo)?
                    {
                        built_focus.push((*child, built));
                    }
                }
                if built_children.is_empty() {
                    None
                } else if original_count > 1 && built_children.len() == 1 {
                    // The container lost siblings. Its surviving child takes
                    // the container's share in the grandparent.
                    let (_, child) = built_children[0];
                    if let Ok(model) = self.node_mut(child) {
                        model.percent = *percent;
                    }
                    Some(child)
                } else {
                    let ids: Vec<NodeId> = built_children.iter().map(|(_, id)| *id).collect();
                    let focus_ids: Vec<NodeId> = built_focus.iter().map(|(_, id)| *id).collect();
                    let child_id =
                        self.alloc(ContainerNode::container(*layout, ids.clone(), *percent));
                    let Ok(model) = self.node_mut(child_id) else {
                        return Err(ContainerSnapshotError::InvalidTree);
                    };
                    model.focus_order = focus_ids;
                    if built_children.len() != original_count {
                        self.normalize_filtered_children(&built_children);
                    }
                    Some(child_id)
                }
            }
        };
        if let Some(slot) = memo.get_mut(index as usize) {
            *slot = Some(built);
        }
        Ok(built)
    }

    fn normalize_filtered_children(&mut self, children: &[(NodeId, NodeId)]) {
        let total: f64 = children
            .iter()
            .filter_map(|(_, child)| self.node(*child))
            .map(|node| node.percent)
            .sum();
        if total <= 0.0 {
            return;
        }
        for (_, child) in children {
            if let Ok(node) = self.node_mut(*child) {
                node.percent /= total;
            }
        }
    }
}
