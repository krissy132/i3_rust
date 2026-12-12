//! Versioned, serializable snapshots of the window tree.
//!
//! A snapshot stores **structure only**: the split tree, split orientations and
//! percentages, window order and the focused window. It deliberately contains
//! no rectangles and no screen size: both are derived from the *current*
//! screen when the snapshot is restored, so a resolution change between crash
//! and restart cannot make the layout stale.
//!
//! The snapshot is a flat arena (`nodes` + `root` index), mirroring [`Tree`].
//! That keeps deserialization cheap and, more importantly, makes malformed
//! input representable — and therefore rejectable with an error instead of a
//! panic: cycles, dangling indices, shared children, duplicate windows,
//! outliers between the arena and the reachable tree.
//!
//! This module only depends on `serde` (derive) and pure data. It performs no
//! I/O, so the format can be tested on every platform.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::rect::{MAX_PERCENT, MIN_PERCENT, Orientation};
use crate::tree::{NodeId, WindowId};

/// The only snapshot format version this build understands.
///
/// Bump this whenever the meaning of a field changes or a field is removed.
/// Adding *optional* fields can stay on the same version if old readers still
/// produce correct results; otherwise bump and reject the old data.
pub const SNAPSHOT_VERSION: u32 = 1;

/// Upper bound on the number of nodes accepted from a snapshot.
///
/// A real tiling session cannot exceed the number of pixels on the screen
/// (every leaf needs at least one pixel), so ten thousand nodes are far beyond
/// any legitimate state. The limit protects startup from memory exhaustion by
/// a forged or corrupted file.
pub const MAX_SNAPSHOT_NODES: usize = 10_000;

/// Upper bound on the depth of the restored tree.
///
/// Validation and restoration walk the arena recursively; a depth limit keeps
/// hostile input from overflowing the stack. Real layouts are bounded by the
/// screen size (one pixel minimum per level) and stay far below this.
pub const MAX_SNAPSHOT_DEPTH: usize = 512;

/// A versioned snapshot of one [`crate::Tree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeSnapshot {
    /// Format version; see [`SNAPSHOT_VERSION`].
    pub version: u32,
    /// Arena nodes. Every index referenced by `root` or a split must be in
    /// bounds, and every node must be reachable exactly once.
    pub nodes: Vec<SnapshotNode>,
    /// Arena index of the root node, or `None` for an empty tree.
    pub root: Option<NodeId>,
    /// Focused window. Must be managed if it is `Some`.
    pub focused: Option<WindowId>,
}

impl TreeSnapshot {
    /// An empty snapshot at the current format version.
    pub fn empty() -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            nodes: Vec::new(),
            root: None,
            focused: None,
        }
    }

    /// Validate the snapshot without building a tree.
    ///
    /// Every check runs before any allocation proportional to the input, so a
    /// forged file cannot make restoration panic or exhaust memory. Callers
    /// that only need to know whether a snapshot is usable (e.g. the state-file
    /// loader) can use this without constructing a [`crate::Tree`].
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if self.version != SNAPSHOT_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                found: self.version,
                supported: SNAPSHOT_VERSION,
            });
        }
        if self.nodes.len() > MAX_SNAPSHOT_NODES {
            return Err(SnapshotError::TooManyNodes {
                count: self.nodes.len(),
                limit: MAX_SNAPSHOT_NODES,
            });
        }

        let Some(root) = self.root else {
            // An empty tree has no nodes and no focus. Anything else is a
            // broken snapshot, not an empty session.
            if !self.nodes.is_empty() {
                return Err(SnapshotError::OrphanNodes {
                    count: self.nodes.len(),
                });
            }
            if let Some(focused) = self.focused {
                return Err(SnapshotError::FocusNotManaged(focused));
            }
            return Ok(());
        };

        if root as usize >= self.nodes.len() {
            return Err(SnapshotError::RootOutOfRange {
                root,
                len: self.nodes.len(),
            });
        }

        // Iterative depth-first walk: no recursion, so the validation itself
        // cannot overflow the stack before the depth limit is checked.
        let mut visited = vec![false; self.nodes.len()];
        let mut windows = HashSet::new();
        let mut stack = vec![(root, 1usize)];
        while let Some((index, depth)) = stack.pop() {
            if depth > MAX_SNAPSHOT_DEPTH {
                return Err(SnapshotError::TooDeep {
                    limit: MAX_SNAPSHOT_DEPTH,
                });
            }
            let Some(slot) = visited.get_mut(index as usize) else {
                return Err(SnapshotError::DanglingIndex {
                    index,
                    len: self.nodes.len(),
                });
            };
            if *slot {
                // A node reached twice is either a cycle or a shared child;
                // both make the arena a graph, not a tree.
                return Err(SnapshotError::DuplicateNode { index });
            }
            *slot = true;

            match &self.nodes[index as usize] {
                SnapshotNode::Leaf { window } => {
                    if window.0 == 0 {
                        return Err(SnapshotError::InvalidWindow(*window));
                    }
                    if !windows.insert(*window) {
                        return Err(SnapshotError::DuplicateWindow(*window));
                    }
                }
                SnapshotNode::Split {
                    percent,
                    first,
                    second,
                    ..
                } => {
                    if !percent.is_finite() || !(MIN_PERCENT..=MAX_PERCENT).contains(percent) {
                        return Err(SnapshotError::InvalidPercent { index });
                    }
                    stack.push((*first, depth + 1));
                    stack.push((*second, depth + 1));
                }
            }
        }

        if let Some(index) = visited.iter().position(|seen| !seen) {
            return Err(SnapshotError::OrphanNode {
                index: index as NodeId,
            });
        }

        if let Some(focused) = self.focused
            && !windows.contains(&focused)
        {
            return Err(SnapshotError::FocusNotManaged(focused));
        }
        Ok(())
    }
}

/// A snapshot node: a window leaf or a two-child split container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SnapshotNode {
    /// A managed window.
    Leaf {
        /// The window this leaf stands for.
        window: WindowId,
    },
    /// A split container with exactly two children.
    Split {
        /// How the two children divide the area.
        orientation: Orientation,
        /// Share of the first child, in `[MIN_PERCENT, MAX_PERCENT]`.
        percent: f64,
        /// Arena index of the first child.
        first: NodeId,
        /// Arena index of the second child.
        second: NodeId,
    },
}

/// Why a snapshot was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SnapshotError {
    /// The file was written by a different (usually newer) format version.
    #[error("unsupported snapshot version {found} (this build supports {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
    /// More nodes than any real session could have.
    #[error("snapshot has {count} nodes, more than the limit of {limit}")]
    TooManyNodes { count: usize, limit: usize },
    /// The tree is deeper than the supported maximum.
    #[error("snapshot tree is deeper than the limit of {limit}")]
    TooDeep { limit: usize },
    /// The root reference is outside the node array.
    #[error("snapshot root index {root} is out of range for {len} nodes")]
    RootOutOfRange { root: NodeId, len: usize },
    /// A split references an index outside the node array.
    #[error("snapshot references node {index}, which is out of range for {len} nodes")]
    DanglingIndex { index: NodeId, len: usize },
    /// A node is reachable more than once (cycle or shared child).
    #[error("snapshot node {index} is reachable more than once (cycle or shared child)")]
    DuplicateNode { index: NodeId },
    /// A node exists but is not reachable from the root.
    #[error("snapshot node {index} is not reachable from the root")]
    OrphanNode { index: NodeId },
    /// A node exists but there is no root.
    #[error("snapshot has {count} nodes but no root")]
    OrphanNodes { count: usize },
    /// The same window appears in more than one leaf.
    #[error("window {} appears more than once in the snapshot", .0.0)]
    DuplicateWindow(WindowId),
    /// Window id 0 is never a valid X11 window.
    #[error("window id {} is not a valid X11 window", .0.0)]
    InvalidWindow(WindowId),
    /// A split ratio is NaN, infinite or outside `[MIN_PERCENT, MAX_PERCENT]`.
    #[error("snapshot node {index} has a split ratio outside the valid range")]
    InvalidPercent { index: NodeId },
    /// The focused window is not part of the tree.
    #[error("snapshot focus window {} is not managed", .0.0)]
    FocusNotManaged(WindowId),
    /// The rebuilt arena failed its own invariant check (internal error).
    #[error("snapshot produced an inconsistent tree")]
    InvalidTree,
}
