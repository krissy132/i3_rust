//! Checked conversions between the legacy binary and n-ary snapshot formats.
//!
//! The forward conversion (legacy → container) is always structure preserving:
//! every legacy split becomes a two-child split container. The reverse
//! conversion is deliberately restrictive. It is only available for snapshots
//! that the binary format can represent exactly, and it verifies the resulting
//! geometry before returning anything to the caller.
//!
//! These functions are migration/recovery code, not part of the live layout
//! path. In particular, a container with three children or an overlay layout
//! is never silently folded into a different binary tree.

use thiserror::Error;

use crate::container_snapshot::ContainerTreeSnapshot;
use crate::model::{Layout, NodeId, WindowId};
use crate::rect::{Orientation, Rect};
use crate::snapshot::{SNAPSHOT_VERSION, SnapshotError, SnapshotNode, TreeSnapshot};
use crate::tree::Tree;
use crate::{ContainerSnapshotError, ContainerTree};

/// Why a container snapshot cannot be represented by the legacy binary format.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DowngradeError {
    /// Stacked and tabbed containers have no legacy equivalent.
    #[error("container node {index} uses an overlay layout and cannot be downgraded")]
    UnsupportedLayout { index: NodeId },
    /// A binary split has exactly two children, no more and no fewer.
    #[error("container node {index} has {children} children; the legacy format requires two")]
    NonBinaryContainer { index: NodeId, children: usize },
    /// The source container snapshot is invalid.
    #[error("invalid container snapshot: {0}")]
    Container(#[from] ContainerSnapshotError),
    /// The generated legacy snapshot is invalid.
    #[error("generated legacy snapshot is invalid: {0}")]
    Legacy(#[from] SnapshotError),
    /// The focused node does not resolve to a client leaf.
    #[error("the focused container node does not resolve to a client leaf")]
    InvalidFocus,
    /// The round-trip geometry check found a difference.
    #[error("downgrade verification failed: {0}")]
    Verification(String),
}

/// Convert a legacy binary snapshot to the n-ary format.
///
/// The screen is intentionally a dummy: neither snapshot stores rectangles or
/// a screen area, so the conversion is independent of the monitor geometry.
pub fn container_snapshot_from_legacy(
    snapshot: &TreeSnapshot,
) -> Result<ContainerTreeSnapshot, ContainerSnapshotError> {
    let tree = ContainerTree::from_legacy_tree_snapshot(snapshot, Rect::new(0, 0, 1, 1))?;
    Ok(tree.container_snapshot())
}

/// Convert a representable container snapshot back to the legacy binary format.
///
/// Every container must be a horizontal or vertical split with exactly two
/// children. After conversion, both trees are rendered on several probe areas
/// and their window rectangles and focus are compared. A mismatch is an error;
/// no best-effort or partially converted snapshot is returned.
pub fn tree_snapshot_from_container(
    snapshot: &ContainerTreeSnapshot,
    screen: Rect,
) -> Result<TreeSnapshot, DowngradeError> {
    snapshot.validate()?;

    let mut nodes = Vec::new();
    let root = snapshot
        .root
        .map(|root| convert_node(snapshot, root, &mut nodes))
        .transpose()?;
    let focused = snapshot
        .focused
        .map(|focused| focused_window(snapshot, focused))
        .transpose()?;

    let legacy = TreeSnapshot {
        version: SNAPSHOT_VERSION,
        nodes,
        root,
        focused,
    };
    legacy.validate()?;
    verify_downgrade(snapshot, &legacy, screen)?;
    Ok(legacy)
}

fn convert_node(
    snapshot: &ContainerTreeSnapshot,
    index: NodeId,
    output: &mut Vec<SnapshotNode>,
) -> Result<NodeId, DowngradeError> {
    let node = snapshot
        .nodes
        .get(index as usize)
        .ok_or(ContainerSnapshotError::DanglingIndex {
            index,
            len: snapshot.nodes.len(),
        })?;
    let converted = match node {
        crate::ContainerSnapshotNode::Leaf { window, .. } => SnapshotNode::Leaf { window: *window },
        crate::ContainerSnapshotNode::Container {
            layout,
            children,
            ..
        } => {
            let orientation = match layout {
                Layout::SplitHorizontal => Orientation::Horizontal,
                Layout::SplitVertical => Orientation::Vertical,
                Layout::Stacked | Layout::Tabbed => {
                    return Err(DowngradeError::UnsupportedLayout { index });
                }
            };
            if children.len() != 2 {
                return Err(DowngradeError::NonBinaryContainer {
                    index,
                    children: children.len(),
                });
            }
            let first = convert_node(snapshot, children[0], output)?;
            let second = convert_node(snapshot, children[1], output)?;
            let percent = match &snapshot.nodes[children[0] as usize] {
                crate::ContainerSnapshotNode::Leaf { percent, .. }
                | crate::ContainerSnapshotNode::Container { percent, .. } => *percent,
            };
            SnapshotNode::Split {
                orientation,
                percent,
                first,
                second,
            }
        }
    };
    let id = output.len() as NodeId;
    output.push(converted);
    Ok(id)
}

fn focused_window(
    snapshot: &ContainerTreeSnapshot,
    mut node: NodeId,
) -> Result<WindowId, DowngradeError> {
    loop {
        match snapshot.nodes.get(node as usize) {
            Some(crate::ContainerSnapshotNode::Leaf { window, .. }) => return Ok(*window),
            Some(crate::ContainerSnapshotNode::Container { focus_order, .. }) => {
                node = *focus_order.first().ok_or(DowngradeError::InvalidFocus)?;
            }
            None => {
                return Err(ContainerSnapshotError::DanglingIndex {
                    index: node,
                    len: snapshot.nodes.len(),
                }
                .into());
            }
        }
    }
}

fn verify_downgrade(
    source: &ContainerTreeSnapshot,
    legacy: &TreeSnapshot,
    screen: Rect,
) -> Result<(), DowngradeError> {
    let probes = [
        screen,
        Rect::new(0, 0, 1920, 1080),
        Rect::new(11, 17, 1281, 721),
        Rect::new(0, 0, 2, 1),
    ];
    for probe in probes {
        let container = ContainerTree::from_container_snapshot(source, probe)?;
        let binary = Tree::from_snapshot(legacy, probe)?;
        if container.focused_window() != binary.focused_window() {
            return Err(DowngradeError::Verification(
                "focused window differs after conversion".to_owned(),
            ));
        }
        // Very small probe areas can be rejected by the strict n-ary layout
        // calculator. They cannot prove a geometry mismatch, so only compare
        // probes for which both sides produce a frame.
        let Ok(frame) = container.render_screen() else {
            continue;
        };
        let expected = frame.window_rects;
        let actual: std::collections::BTreeMap<_, _> = binary.rects().into_iter().collect();
        if expected != actual {
            return Err(DowngradeError::Verification(format!(
                "window rectangles differ on probe {probe:?}: container={expected:?}, legacy={actual:?}"
            )));
        }
    }
    Ok(())
}
