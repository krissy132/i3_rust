//! Platform-independent model types for the n-ary container tree.
//!
//! The model deliberately separates three concepts which are often mixed up
//! in window-manager implementations:
//!
//! - `children` is the geometric order used by the layout calculator,
//! - `focus_order` is the independent most-recently-used order,
//! - `percent` is the node's share of its parent container.
//!
//! Pixel rectangles are not stored in this model. They are render products and
//! live in [`crate::layout::LayoutFrame`].

use serde::{Deserialize, Serialize};

use crate::rect::Orientation;

/// Opaque handle for a managed window (an X11 window id in practice).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WindowId(pub u32);

/// Arena index of a node.
pub type NodeId = u32;

/// How a container arranges its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// Children are placed side by side.
    SplitHorizontal,
    /// Children are placed above one another.
    SplitVertical,
    /// Children overlap; a vertical strip of title bars identifies them.
    Stacked,
    /// Children overlap; a horizontal strip of title bars identifies them.
    Tabbed,
}

impl Layout {
    /// Whether this layout partitions the available area between its children.
    pub fn is_split(self) -> bool {
        matches!(self, Self::SplitHorizontal | Self::SplitVertical)
    }

    /// Whether this layout places its children on top of one another.
    pub fn is_overlay(self) -> bool {
        matches!(self, Self::Stacked | Self::Tabbed)
    }

    /// The split orientation represented by this layout.
    ///
    /// Overlay layouts do not partition their children and therefore have no
    /// split orientation.
    pub fn orientation(self) -> Option<Orientation> {
        match self {
            Self::SplitHorizontal => Some(Orientation::Horizontal),
            Self::SplitVertical => Some(Orientation::Vertical),
            Self::Stacked | Self::Tabbed => None,
        }
    }

    /// Create a split layout for an orientation.
    pub fn from_orientation(orientation: Orientation) -> Self {
        match orientation {
            Orientation::Horizontal => Self::SplitHorizontal,
            Orientation::Vertical => Self::SplitVertical,
        }
    }
}

/// Whether a node represents one client or a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// A node with exactly one client and no children.
    Leaf,
    /// A node with children and no client of its own.
    Container,
}

/// One node in the n-ary container tree.
///
/// `children` and `focus_order` always contain the same set of node IDs, but
/// they intentionally have different orders. `percent` is this node's share
/// of its parent; the root uses `1.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerNode {
    /// Whether this is a client leaf or a container.
    pub kind: NodeKind,
    /// Layout used for this node's children. Meaningless for leaves.
    pub layout: Layout,
    /// Children in geometric order.
    pub children: Vec<NodeId>,
    /// Children in most-recently-focused order (the active child is first).
    pub focus_order: Vec<NodeId>,
    /// This node's share of its parent container.
    pub percent: f64,
    /// The managed client represented by a leaf.
    pub client: Option<WindowId>,
}

impl ContainerNode {
    /// Create a client leaf.
    pub fn leaf(client: WindowId, percent: f64) -> Self {
        Self {
            kind: NodeKind::Leaf,
            layout: Layout::SplitHorizontal,
            children: Vec::new(),
            focus_order: Vec::new(),
            percent,
            client: Some(client),
        }
    }

    /// Create a container node.
    pub fn container(layout: Layout, children: Vec<NodeId>, percent: f64) -> Self {
        let focus_order = children.clone();
        Self {
            kind: NodeKind::Container,
            layout,
            children,
            focus_order,
            percent,
            client: None,
        }
    }

    /// True if this node represents a client leaf.
    pub fn is_leaf(&self) -> bool {
        self.kind == NodeKind::Leaf
    }

    /// True if this node is a container.
    pub fn is_container(&self) -> bool {
        self.kind == NodeKind::Container
    }
}
