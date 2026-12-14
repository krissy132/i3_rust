//! Snapshot roundtrip and validation tests for the n-ary container tree.

use std::collections::HashSet;

use i3neu_wm_core::{
    CONTAINER_SNAPSHOT_VERSION, ContainerSnapshotError, ContainerSnapshotNode, ContainerTree,
    ContainerTreeSnapshot, Layout, Orientation, Rect, Tree, WindowId,
};

const SCREEN: Rect = Rect::new(0, 0, 1280, 720);

fn tree() -> ContainerTree {
    ContainerTree::with_screen(SCREEN)
}

fn sample_tree() -> ContainerTree {
    let mut tree = tree();
    let first = tree
        .open_window(WindowId(10), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    tree.open_window(WindowId(20), Orientation::Horizontal)
        .unwrap();
    tree.open_window(WindowId(30), Orientation::Horizontal)
        .unwrap();
    tree.set_layout(split, Layout::Stacked).unwrap();
    tree.focus_node(first).unwrap();
    tree
}

#[test]
fn snapshot_roundtrip_preserves_structure_focus_and_percentages() {
    let tree = sample_tree();
    let snapshot = tree.container_snapshot();
    snapshot.validate().unwrap();

    let restored = ContainerTree::from_container_snapshot(&snapshot, SCREEN).unwrap();

    assert_eq!(restored.windows(), tree.windows());
    assert_eq!(restored.focused_node(), tree.focused_node());
    assert_eq!(restored.focused_window(), tree.focused_window());
    assert_eq!(restored.container_snapshot(), snapshot);
    restored.check_invariants().unwrap();
}

#[test]
fn snapshot_json_roundtrip_is_stable() {
    let snapshot = sample_tree().container_snapshot();
    let json = serde_json::to_string(&snapshot).unwrap();
    let parsed: ContainerTreeSnapshot = serde_json::from_str(&json).unwrap();

    assert_eq!(parsed, snapshot);
    parsed.validate().unwrap();
    assert_eq!(parsed.version, CONTAINER_SNAPSHOT_VERSION);
}

#[test]
fn missing_windows_are_filtered_and_shares_are_redistributed() {
    let tree = sample_tree();
    let snapshot = tree.container_snapshot();
    let existing = HashSet::from([WindowId(10), WindowId(30)]);

    let restored =
        ContainerTree::from_container_snapshot_with_windows(&snapshot, SCREEN, &existing).unwrap();

    assert_eq!(restored.windows(), vec![WindowId(10), WindowId(30)]);
    assert_eq!(restored.focused_window(), Some(WindowId(10)));
    restored.check_invariants().unwrap();
}

#[test]
fn legacy_binary_snapshot_migrates_without_changing_geometry() {
    let mut legacy = Tree::with_screen(SCREEN);
    legacy
        .insert_window(WindowId(10), Orientation::Horizontal)
        .unwrap();
    legacy
        .insert_window(WindowId(20), Orientation::Vertical)
        .unwrap();
    legacy
        .insert_window(WindowId(30), Orientation::Horizontal)
        .unwrap();
    legacy.focus_window(WindowId(20)).unwrap();
    let snapshot = legacy.snapshot();

    let migrated = ContainerTree::from_legacy_tree_snapshot(&snapshot, SCREEN).unwrap();
    let frame = migrated.render_screen().unwrap();

    for (window, rect) in legacy.rects() {
        assert_eq!(frame.window_rect(window), Some(rect));
    }
    assert_eq!(migrated.focused_window(), Some(WindowId(20)));
    migrated.check_invariants().unwrap();
}

#[test]
fn invalid_focus_order_is_rejected() {
    let snapshot = ContainerTreeSnapshot {
        version: CONTAINER_SNAPSHOT_VERSION,
        nodes: vec![
            ContainerSnapshotNode::Container {
                layout: Layout::SplitHorizontal,
                children: vec![1, 2],
                focus_order: vec![1],
                percent: 1.0,
            },
            ContainerSnapshotNode::Leaf {
                window: WindowId(1),
                percent: 0.5,
            },
            ContainerSnapshotNode::Leaf {
                window: WindowId(2),
                percent: 0.5,
            },
        ],
        root: Some(0),
        focused: Some(1),
    };

    assert!(matches!(
        snapshot.validate(),
        Err(ContainerSnapshotError::InvalidFocusOrder { index: 0 })
    ));
}

#[test]
fn invalid_percentage_sum_is_rejected() {
    let snapshot = ContainerTreeSnapshot {
        version: CONTAINER_SNAPSHOT_VERSION,
        nodes: vec![
            ContainerSnapshotNode::Container {
                layout: Layout::SplitHorizontal,
                children: vec![1, 2],
                focus_order: vec![1, 2],
                percent: 1.0,
            },
            ContainerSnapshotNode::Leaf {
                window: WindowId(1),
                percent: 0.4,
            },
            ContainerSnapshotNode::Leaf {
                window: WindowId(2),
                percent: 0.4,
            },
        ],
        root: Some(0),
        focused: Some(1),
    };

    assert!(matches!(
        snapshot.validate(),
        Err(ContainerSnapshotError::InvalidPercentSum { index: 0 })
    ));
}

#[test]
fn dangling_child_and_duplicate_client_are_rejected() {
    let dangling = ContainerTreeSnapshot {
        version: CONTAINER_SNAPSHOT_VERSION,
        nodes: vec![ContainerSnapshotNode::Container {
            layout: Layout::SplitHorizontal,
            children: vec![9],
            focus_order: vec![9],
            percent: 1.0,
        }],
        root: Some(0),
        focused: None,
    };
    assert!(matches!(
        dangling.validate(),
        Err(ContainerSnapshotError::DanglingIndex { index: 9, .. })
    ));

    let duplicate = ContainerTreeSnapshot {
        version: CONTAINER_SNAPSHOT_VERSION,
        nodes: vec![
            ContainerSnapshotNode::Container {
                layout: Layout::SplitHorizontal,
                children: vec![1, 2],
                focus_order: vec![1, 2],
                percent: 1.0,
            },
            ContainerSnapshotNode::Leaf {
                window: WindowId(7),
                percent: 0.5,
            },
            ContainerSnapshotNode::Leaf {
                window: WindowId(7),
                percent: 0.5,
            },
        ],
        root: Some(0),
        focused: Some(1),
    };
    assert!(matches!(
        duplicate.validate(),
        Err(ContainerSnapshotError::DuplicateWindow(WindowId(7)))
    ));
}
