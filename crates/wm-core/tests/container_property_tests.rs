//! Property tests for the n-ary container tree.

use std::collections::BTreeSet;

use i3neu_wm_core::{ContainerTree, Direction, Layout, Orientation, Rect, Tree, WindowId};
use proptest::prelude::*;

const SCREEN: Rect = Rect::new(0, 0, 1280, 720);

#[derive(Debug, Clone)]
enum Op {
    Open(u32),
    Split(Orientation),
    Focus(u32),
    Remove(u32),
    Layout(Layout),
    Move(u32, Direction),
    Resize(u32, Direction),
}

fn any_orientation() -> impl Strategy<Value = Orientation> {
    prop::sample::select(vec![Orientation::Horizontal, Orientation::Vertical])
}

fn any_layout() -> impl Strategy<Value = Layout> {
    prop::sample::select(vec![
        Layout::SplitHorizontal,
        Layout::SplitVertical,
        Layout::Stacked,
        Layout::Tabbed,
    ])
}

fn any_direction() -> impl Strategy<Value = Direction> {
    prop::sample::select(vec![
        Direction::Left,
        Direction::Right,
        Direction::Up,
        Direction::Down,
    ])
}

fn any_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (1..16u32).prop_map(Op::Open),
        any_orientation().prop_map(Op::Split),
        (1..16u32).prop_map(Op::Focus),
        (1..16u32).prop_map(Op::Remove),
        any_layout().prop_map(Op::Layout),
        (1..16u32, any_direction()).prop_map(|(window, direction)| Op::Move(window, direction)),
        (1..16u32, any_direction()).prop_map(|(window, direction)| Op::Resize(window, direction)),
    ]
}

proptest! {
    #[test]
    fn legacy_snapshot_migration_is_pixel_identical(
        orientations in prop::collection::vec(any_orientation(), 1..15)
    ) {
        let screen = Rect::new(11, 17, 1281, 721);
        let mut legacy = Tree::with_screen(screen);
        for (index, orientation) in orientations.iter().enumerate() {
            legacy
                .insert_window(WindowId(index as u32 + 1), *orientation)
                .unwrap();
        }
        let migrated =
            ContainerTree::from_legacy_tree_snapshot(&legacy.snapshot(), screen).unwrap();
        let frame = migrated.render_screen().unwrap();
        for (window, rect) in legacy.rects() {
            prop_assert_eq!(frame.window_rect(window), Some(rect));
        }
    }

    #[test]
    fn compatibility_insertion_matches_legacy_geometry_for_mixed_orientations(
        orientations in prop::collection::vec(any_orientation(), 1..12)
    ) {
        let screen = Rect::new(11, 17, 2048, 2048);
        let mut container = ContainerTree::with_screen(screen);
        let mut legacy = Tree::with_screen(screen);

        for (index, orientation) in orientations.iter().enumerate() {
            let window = WindowId(index as u32 + 1);
            container
                .insert_window(window, *orientation)
                .unwrap();
            legacy.insert_window(window, *orientation).unwrap();
        }

        let frame = container.render_screen().unwrap();
        for (window, rect) in legacy.rects() {
            prop_assert_eq!(frame.window_rect(window), Some(rect));
        }
        prop_assert_eq!(container.focused_window(), legacy.focused_window());
    }

    #[test]
    fn random_operations_keep_the_container_tree_valid(
        operations in prop::collection::vec(any_op(), 1..100)
    ) {
        let mut tree = ContainerTree::with_screen(SCREEN);
        let mut managed = BTreeSet::new();

        for operation in operations {
            match operation {
                Op::Open(window) => {
                    let before = tree.container_snapshot();
                    let result = tree.open_window(WindowId(window), Orientation::Horizontal);
                    if result.is_ok() {
                        managed.insert(window);
                    } else {
                        prop_assert_eq!(tree.container_snapshot(), before);
                    }
                }
                Op::Split(orientation) => {
                    if let Some(focused) = tree.focused_node() {
                        let _ = tree.split(focused, orientation);
                    }
                }
                Op::Focus(window) => {
                    let _ = tree.focus_window(WindowId(window));
                }
                Op::Remove(window) => {
                    if managed.remove(&window) {
                        let removed = tree.remove_window(WindowId(window)).unwrap();
                        prop_assert_eq!(removed, vec![WindowId(window)]);
                    }
                }
                Op::Layout(layout) => {
                    if let Some(focused) = tree.focused_node()
                        && tree.node(focused).is_some_and(|node| node.is_container())
                    {
                        let _ = tree.set_layout(focused, layout);
                    }
                }
                Op::Move(window, direction) => {
                    let before = tree.container_snapshot();
                    let result = tree.move_window(WindowId(window), direction);
                    if result.is_err() {
                        prop_assert_eq!(tree.container_snapshot(), before);
                    }
                }
                Op::Resize(window, direction) => {
                    let before = tree.container_snapshot();
                    let result = tree
                        .node_for_window(WindowId(window))
                        .map(|node| tree.resize_toward(node, direction, 0.05));
                    if let Some(Err(_)) = result {
                        prop_assert_eq!(tree.container_snapshot(), before);
                    }
                }
            }

            prop_assert!(tree.check_invariants().is_ok());

            let actual: BTreeSet<u32> = tree
                .windows()
                .into_iter()
                .map(|window| window.0)
                .collect();
            prop_assert_eq!(actual, managed.clone());
        }
    }

    #[test]
    fn sibling_shares_always_sum_to_one(
        operations in prop::collection::vec(any_op(), 1..80)
    ) {
        let mut tree = ContainerTree::with_screen(SCREEN);
        for operation in operations {
            match operation {
                Op::Open(window) => {
                    let _ = tree.open_window(WindowId(window), Orientation::Horizontal);
                }
                Op::Split(orientation) => {
                    if let Some(focused) = tree.focused_node() {
                        let _ = tree.split(focused, orientation);
                    }
                }
                Op::Focus(window) => {
                    let _ = tree.focus_window(WindowId(window));
                }
                Op::Remove(window) => {
                    let _ = tree.remove_window(WindowId(window));
                }
                Op::Layout(layout) => {
                    if let Some(focused) = tree.focused_node() {
                        let _ = tree.set_layout(focused, layout);
                    }
                }
                Op::Move(window, direction) => {
                    let before = tree.container_snapshot();
                    let result = tree.move_window(WindowId(window), direction);
                    if result.is_err() {
                        prop_assert_eq!(tree.container_snapshot(), before);
                    }
                }
                Op::Resize(window, direction) => {
                    let before = tree.container_snapshot();
                    let result = tree
                        .node_for_window(WindowId(window))
                        .map(|node| tree.resize_toward(node, direction, 0.05));
                    if let Some(Err(_)) = result {
                        prop_assert_eq!(tree.container_snapshot(), before);
                    }
                }
            }

            tree.check_invariants().unwrap();
            let Some(root) = tree.root_node() else {
                continue;
            };
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                let model = tree.node(node).unwrap();
                if model.is_container() {
                    let total: f64 = model
                        .children
                        .iter()
                        .map(|child| tree.node(*child).unwrap().percent)
                        .sum();
                    prop_assert!((total - 1.0).abs() < 1e-9);
                    stack.extend(model.children.iter().copied());
                }
            }
        }
    }
}
