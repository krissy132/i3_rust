//! Tests for checked legacy/container snapshot conversion.

use i3neu_wm_core::{
    ContainerTree, Direction, DowngradeError, Layout, Orientation, Rect, Tree, WindowId,
    container_snapshot_from_legacy, tree_snapshot_from_container,
};

const SCREEN: Rect = Rect::new(0, 0, 1000, 800);

#[test]
fn binary_roundtrip_preserves_geometry_and_focus() {
    let mut legacy = Tree::with_screen(SCREEN);
    legacy
        .insert_window(WindowId(1), Orientation::Horizontal)
        .unwrap();
    legacy
        .insert_window(WindowId(2), Orientation::Vertical)
        .unwrap();
    legacy
        .insert_window(WindowId(3), Orientation::Horizontal)
        .unwrap();
    legacy.focus_window(WindowId(2)).unwrap();
    legacy.resize(Direction::Right, 0.1).unwrap();

    let container = container_snapshot_from_legacy(&legacy.snapshot()).unwrap();
    let downgraded = tree_snapshot_from_container(&container, SCREEN).unwrap();
    let restored = Tree::from_snapshot(&downgraded, SCREEN).unwrap();

    assert_eq!(restored.rects(), legacy.rects());
    assert_eq!(restored.focused_window(), legacy.focused_window());
}

#[test]
fn n_ary_containers_are_rejected_without_changing_the_source() {
    let mut tree = ContainerTree::with_screen(SCREEN);
    tree.open_window(WindowId(1), Orientation::Horizontal)
        .unwrap();
    tree.open_window(WindowId(2), Orientation::Horizontal)
        .unwrap();
    tree.open_window(WindowId(3), Orientation::Horizontal)
        .unwrap();
    let snapshot = tree.container_snapshot();
    let before = serde_json::to_string(&snapshot).unwrap();

    let error = tree_snapshot_from_container(&snapshot, SCREEN).unwrap_err();
    assert!(matches!(error, DowngradeError::NonBinaryContainer { .. }));
    assert_eq!(serde_json::to_string(&snapshot).unwrap(), before);
}

#[test]
fn overlay_layouts_are_rejected() {
    let mut tree = ContainerTree::with_screen(SCREEN);
    tree.open_window(WindowId(1), Orientation::Horizontal)
        .unwrap();
    tree.open_window(WindowId(2), Orientation::Horizontal)
        .unwrap();
    let root = tree.root_node().unwrap();
    tree.set_layout(root, Layout::Stacked).unwrap();

    let error = tree_snapshot_from_container(&tree.container_snapshot(), SCREEN).unwrap_err();
    assert!(matches!(error, DowngradeError::UnsupportedLayout { .. }));
}

#[test]
fn empty_snapshots_roundtrip() {
    let legacy = Tree::with_screen(SCREEN).snapshot();
    let container = container_snapshot_from_legacy(&legacy).unwrap();
    let downgraded = tree_snapshot_from_container(&container, SCREEN).unwrap();
    assert!(downgraded.nodes.is_empty());
    assert_eq!(downgraded.root, None);
    assert_eq!(downgraded.focused, None);
}
