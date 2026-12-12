//! Snapshot roundtrip, validation and crash-recovery filtering tests.
//!
//! These run without any display server: the snapshot format and the restore
//! logic are pure `wm-core` data.

use std::collections::HashSet;

use i3neu_wm_core::{
    Direction, MAX_SNAPSHOT_DEPTH, MAX_SNAPSHOT_NODES, Orientation, Rect, SNAPSHOT_VERSION,
    SnapshotError, SnapshotNode, Tree, TreeSnapshot, WindowId,
};
use proptest::prelude::*;

const SCREEN: Rect = Rect {
    x: 0,
    y: 0,
    width: 1280,
    height: 720,
};

fn w(n: u32) -> WindowId {
    WindowId(n)
}

fn leaf(window: u32) -> SnapshotNode {
    SnapshotNode::Leaf { window: w(window) }
}

fn split(first: u32, second: u32, percent: f64) -> SnapshotNode {
    SnapshotNode::Split {
        orientation: Orientation::Horizontal,
        percent,
        first,
        second,
    }
}

fn snapshot(nodes: Vec<SnapshotNode>, root: Option<u32>, focused: Option<u32>) -> TreeSnapshot {
    TreeSnapshot {
        version: SNAPSHOT_VERSION,
        nodes,
        root,
        focused: focused.map(w),
    }
}

/// Build a random *valid* tree through the public mutation API.
///
/// The byte stream is interpreted as operations: insert a fresh window, focus
/// a random managed window, resize, move or close. Every resulting tree is a
/// real tiling session, which is exactly what a snapshot has to survive.
fn random_tree(seed: &[u8]) -> Tree {
    let mut tree = Tree::with_screen(SCREEN);
    let mut next_window = 1u32;
    for &byte in seed {
        let windows = tree.windows();
        match byte % 8 {
            0..=2 => {
                if next_window <= 255 {
                    let orientation = if byte & 8 == 0 {
                        Orientation::Horizontal
                    } else {
                        Orientation::Vertical
                    };
                    // A full screen can reject an insert; that is a valid
                    // outcome of random operations, not a test failure.
                    let _ = tree.insert_window(w(next_window), orientation);
                    next_window += 1;
                }
            }
            3 if !windows.is_empty() => {
                let target = windows[usize::from(byte) % windows.len()];
                let _ = tree.focus_window(target);
            }
            4 if !windows.is_empty() => {
                let direction = match byte % 4 {
                    0 => Direction::Left,
                    1 => Direction::Right,
                    2 => Direction::Up,
                    _ => Direction::Down,
                };
                let _ = tree.resize(direction, 0.05);
            }
            5 if !windows.is_empty() => {
                let target = windows[usize::from(byte) % windows.len()];
                let direction = match byte % 4 {
                    0 => Direction::Left,
                    1 => Direction::Right,
                    2 => Direction::Up,
                    _ => Direction::Down,
                };
                let _ = tree.move_window(target, direction);
            }
            6 if !windows.is_empty() => {
                let target = windows[usize::from(byte) % windows.len()];
                tree.close(target).unwrap();
            }
            _ => {}
        }
        tree.check_invariants().unwrap();
    }
    tree
}

fn seed_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..60)
}

proptest! {
    /// Snapshot → restore keeps the exact structure, focus and derived rects.
    #[test]
    fn roundtrip_preserves_structure_focus_and_rects(seed in seed_strategy()) {
        let original = random_tree(&seed);
        let snap = original.snapshot();
        snap.validate().unwrap();
        let restored = Tree::from_snapshot(&snap, SCREEN).unwrap();
        prop_assert_eq!(restored.windows(), original.windows());
        prop_assert_eq!(restored.focused_window(), original.focused_window());
        prop_assert_eq!(restored.rects(), original.rects());
        restored.check_invariants().unwrap();
    }

    /// Dropping windows that no longer exist keeps every invariant and only
    /// leaves the surviving windows in the tree.
    #[test]
    fn missing_windows_are_dropped_without_breaking_invariants(
        seed in seed_strategy(),
        keep_mask in any::<u32>(),
    ) {
        let original = random_tree(&seed);
        let snap = original.snapshot();
        let all = original.windows();
        let existing: HashSet<WindowId> = all
            .iter()
            .enumerate()
            .filter(|(index, _)| keep_mask & (1 << (index % 32)) != 0)
            .map(|(_, window)| *window)
            .collect();

        let restored = Tree::from_snapshot_with_windows(&snap, SCREEN, &existing).unwrap();
        restored.check_invariants().unwrap();
        for window in restored.windows() {
            prop_assert!(existing.contains(&window));
        }
        for (_, rect) in restored.rects() {
            prop_assert!(!rect.is_degenerate());
        }
        if !restored.is_empty() {
            prop_assert!(restored.focused_window().is_some());
            let focused = restored.focused_window().unwrap();
            prop_assert!(restored.windows().contains(&focused));
        }
    }

    /// Serialising and parsing a snapshot never changes what is restored.
    #[test]
    fn json_roundtrip_is_lossless(seed in seed_strategy()) {
        let original = random_tree(&seed);
        let snap = original.snapshot();
        let json = serde_json::to_string(&snap).unwrap();
        let parsed: TreeSnapshot = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(&parsed, &snap);
        let restored = Tree::from_snapshot(&parsed, SCREEN).unwrap();
        prop_assert_eq!(restored.rects(), original.rects());
    }
}

/// Test the specific 3-window layout from the persistence test where the
/// middle window is dropped. The layout is:
/// - Root: horizontal split (wins[0] | vertical_split)
/// - vertical_split: vertical split (wins[1] | wins[2])
/// - When wins[1] is dropped, vertical_split should collapse to wins[2],
/// - and the root horizontal split should have wins[0] and wins[2].
#[test]
fn three_window_layout_drop_middle() {
    let nodes = vec![
        leaf(1), // index 0: wins[0]
        leaf(2), // index 1: wins[1]
        leaf(3), // index 2: wins[2]
        SnapshotNode::Split {
            // index 3: vertical split (wins[1] | wins[2])
            orientation: Orientation::Vertical,
            percent: 0.5,
            first: 1,
            second: 2,
        },
        SnapshotNode::Split {
            // index 4: horizontal split (wins[0] | vertical_split)
            orientation: Orientation::Horizontal,
            percent: 0.5,
            first: 0,
            second: 3,
        },
    ];
    let snap = TreeSnapshot {
        version: SNAPSHOT_VERSION,
        nodes,
        root: Some(4),
        focused: Some(w(1)),
    };
    let existing: HashSet<WindowId> = [w(1), w(3)].into_iter().collect(); // Keep wins[0] and wins[2]
    let restored = Tree::from_snapshot_with_windows(&snap, SCREEN, &existing).unwrap();
    restored.check_invariants().unwrap();

    // Should have exactly 2 windows: wins[0] and wins[2]
    assert_eq!(restored.windows().len(), 2);
    assert!(restored.windows().contains(&w(1)));
    assert!(restored.windows().contains(&w(3)));

    // Layout should be side-by-side horizontal split
    let rects = restored.rects();
    assert_eq!(rects.len(), 2);

    // Check that both windows have full height and half width
    for (_, rect) in &rects {
        assert_eq!(rect.height, SCREEN.height);
        assert_eq!(rect.width, SCREEN.width / 2);
    }

    // Check positions: one at x=0, one at x=640
    let x_positions: Vec<i32> = rects.iter().map(|(_, r)| r.x).collect();
    assert!(x_positions.contains(&0));
    assert!(x_positions.contains(&(SCREEN.width as i32 / 2)));
}

#[test]
fn empty_tree_roundtrip() {
    let tree = Tree::with_screen(SCREEN);
    let snap = tree.snapshot();
    assert_eq!(snap, TreeSnapshot::empty());
    let restored = Tree::from_snapshot(&snap, SCREEN).unwrap();
    assert!(restored.is_empty());
    restored.check_invariants().unwrap();
}

#[test]
fn rejected_snapshots_never_panic() {
    let cases: Vec<(&str, TreeSnapshot)> = vec![
        (
            "wrong version",
            TreeSnapshot {
                version: SNAPSHOT_VERSION + 1,
                ..TreeSnapshot::empty()
            },
        ),
        (
            "root out of range",
            snapshot(vec![leaf(1)], Some(5), Some(1)),
        ),
        (
            "dangling child index",
            snapshot(vec![split(9, 1, 0.5), leaf(1)], Some(0), Some(1)),
        ),
        (
            "cycle",
            snapshot(vec![split(0, 1, 0.5), leaf(1)], Some(0), Some(1)),
        ),
        (
            "shared child",
            snapshot(vec![split(1, 1, 0.5), leaf(1)], Some(0), Some(1)),
        ),
        (
            "duplicate window",
            snapshot(vec![split(1, 2, 0.5), leaf(7), leaf(7)], Some(0), Some(7)),
        ),
        (
            "ratio below range",
            snapshot(vec![split(1, 2, 0.0), leaf(1), leaf(2)], Some(0), Some(1)),
        ),
        (
            "ratio above range",
            snapshot(vec![split(1, 2, 1.0), leaf(1), leaf(2)], Some(0), Some(1)),
        ),
        (
            "ratio NaN",
            snapshot(
                vec![split(1, 2, f64::NAN), leaf(1), leaf(2)],
                Some(0),
                Some(1),
            ),
        ),
        (
            "focus not managed",
            snapshot(vec![leaf(1)], Some(0), Some(99)),
        ),
        (
            "focus without any window",
            snapshot(Vec::new(), None, Some(99)),
        ),
        (
            "orphan node",
            snapshot(vec![leaf(1), leaf(2)], Some(0), Some(1)),
        ),
        ("nodes without root", snapshot(vec![leaf(1)], None, None)),
        (
            "invalid window id 0",
            snapshot(vec![leaf(0)], Some(0), Some(0)),
        ),
    ];

    for (name, snap) in cases {
        let result = std::panic::catch_unwind(|| Tree::from_snapshot(&snap, SCREEN));
        assert!(result.is_ok(), "{name}: restore panicked");
        assert!(
            result.unwrap().is_err(),
            "{name}: invalid snapshot was accepted"
        );
    }
}

#[test]
fn too_many_nodes_are_rejected_before_allocation() {
    let snap = snapshot(vec![leaf(1); MAX_SNAPSHOT_NODES + 1], Some(0), Some(1));
    assert!(matches!(
        snap.validate(),
        Err(SnapshotError::TooManyNodes { .. })
    ));
}

#[test]
fn too_deep_trees_are_rejected() {
    // A chain of splits whose first child is the next split and whose second
    // child is a unique leaf: depth grows linearly, node count stays small.
    let depth = MAX_SNAPSHOT_DEPTH + 10;
    let mut nodes = Vec::new();
    for index in 0..depth {
        let first = if index + 1 < depth {
            (index + 1) as u32
        } else {
            // Last split's first child is the first appended leaf (node depth).
            depth as u32
        };
        let second = (index + 1 + depth) as u32;
        nodes.push(split(first, second, 0.5));
    }
    for index in 0..=depth {
        nodes.push(leaf((index + 1) as u32));
    }
    let snap = snapshot(nodes, Some(0), Some(1));
    let result = Tree::from_snapshot(&snap, SCREEN);
    assert!(matches!(result, Err(SnapshotError::TooDeep { .. })));
}

#[test]
fn missing_focused_window_falls_back_to_a_surviving_one() {
    let mut tree = Tree::with_screen(SCREEN);
    tree.insert_window(w(1), Orientation::Horizontal).unwrap();
    tree.insert_window(w(2), Orientation::Horizontal).unwrap();
    tree.insert_window(w(3), Orientation::Vertical).unwrap();
    tree.focus_window(w(2)).unwrap();
    let snap = tree.snapshot();

    let existing = HashSet::from([w(1), w(3)]);
    let restored = Tree::from_snapshot_with_windows(&snap, SCREEN, &existing).unwrap();
    assert_eq!(restored.windows(), vec![w(1), w(3)]);
    assert_eq!(restored.focused_window(), Some(w(1)));
    restored.check_invariants().unwrap();
}

#[test]
fn no_surviving_windows_yields_an_empty_tree() {
    let mut tree = Tree::with_screen(SCREEN);
    tree.insert_window(w(1), Orientation::Horizontal).unwrap();
    tree.insert_window(w(2), Orientation::Horizontal).unwrap();
    let snap = tree.snapshot();
    let restored = Tree::from_snapshot_with_windows(&snap, SCREEN, &HashSet::new()).unwrap();
    assert!(restored.is_empty());
    assert_eq!(restored.focused_window(), None);
    restored.check_invariants().unwrap();
}

#[test]
fn restoring_uses_the_current_screen_not_a_persisted_one() {
    let mut tree = Tree::with_screen(Rect::new(0, 0, 800, 600));
    tree.insert_window(w(1), Orientation::Horizontal).unwrap();
    tree.insert_window(w(2), Orientation::Horizontal).unwrap();
    let snap = tree.snapshot();

    let restored = Tree::from_snapshot(&snap, Rect::new(0, 0, 1600, 1200)).unwrap();
    assert_eq!(
        restored.rects(),
        vec![
            (w(1), Rect::new(0, 0, 800, 1200)),
            (w(2), Rect::new(800, 0, 800, 1200)),
        ]
    );
}
