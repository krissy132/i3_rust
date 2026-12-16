//! Display-server independent window tree and split layout engine.
//!
//! This crate knows **nothing** about X11: the tree is an arena of nodes
//! referenced by `u32` indices, and all geometry is derived purely from the
//! structure. That makes the layout logic fully unit- and property-testable
//! without a display server.

pub mod compat;
pub mod container;
pub mod container_snapshot;
pub mod layout;
pub mod model;
pub mod rect;
pub mod snapshot;
pub mod tree;

pub use compat::{DowngradeError, container_snapshot_from_legacy, tree_snapshot_from_container};
pub use container::{
    ContainerError, ContainerTree, MAX_CHILD_PERCENT, MAX_CONTAINER_CHILDREN, MIN_CHILD_PERCENT,
};
pub use container_snapshot::{
    CONTAINER_SNAPSHOT_VERSION, ContainerSnapshotError, ContainerSnapshotNode,
    ContainerTreeSnapshot,
};
pub use layout::{Decoration, LayoutError, LayoutFrame, LayoutMetrics, calculate_layout};
pub use model::{ContainerNode, Layout, NodeId, NodeKind, WindowId};
pub use rect::{Direction, MAX_PERCENT, MIN_PERCENT, Orientation, Rect, split_rect};
pub use snapshot::{
    MAX_SNAPSHOT_DEPTH, MAX_SNAPSHOT_NODES, SNAPSHOT_VERSION, SnapshotError, SnapshotNode,
    TreeSnapshot,
};
pub use tree::{CoreError, Node, Tree};
