//! Display-server independent window tree and split layout engine.
//!
//! This crate knows **nothing** about X11: the tree is an arena of nodes
//! referenced by `u32` indices, and all geometry is derived purely from the
//! structure. That makes the layout logic fully unit- and property-testable
//! without a display server.

pub mod rect;
pub mod snapshot;
pub mod tree;

pub use rect::{Direction, MAX_PERCENT, MIN_PERCENT, Orientation, Rect, split_rect};
pub use snapshot::{
    MAX_SNAPSHOT_DEPTH, MAX_SNAPSHOT_NODES, SNAPSHOT_VERSION, SnapshotError, SnapshotNode,
    TreeSnapshot,
};
pub use tree::{CoreError, Node, NodeId, Tree, WindowId};
