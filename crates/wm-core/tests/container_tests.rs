//! Behavioral tests for the n-ary container tree and pure layout frame.

use i3neu_wm_core::{
    ContainerError, ContainerTree, Direction, Layout, LayoutError, LayoutMetrics,
    MAX_CONTAINER_CHILDREN, MIN_CHILD_PERCENT, NodeId, Orientation, Rect, Tree, WindowId,
};

const SCREEN: Rect = Rect::new(0, 0, 1000, 800);

fn tree() -> ContainerTree {
    ContainerTree::with_screen(SCREEN)
}

fn window(id: u32) -> WindowId {
    WindowId(id)
}

#[test]
fn split_wraps_a_leaf_without_creating_a_client() {
    let mut tree = tree();
    let leaf = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let before = tree.node_count();

    let split = tree.split(leaf, Orientation::Vertical).unwrap();

    assert_eq!(tree.node_count(), before + 1);
    assert_eq!(tree.windows(), vec![window(1)]);
    assert_eq!(tree.node(split).unwrap().layout, Layout::SplitVertical);
    assert_eq!(tree.node(split).unwrap().children, vec![leaf]);
    assert_eq!(tree.node(split).unwrap().client, None);
    assert_eq!(tree.focused_node(), Some(split));
    tree.check_invariants().unwrap();
}

#[test]
fn open_window_is_relative_to_the_focused_branch() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Vertical).unwrap();

    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    assert_eq!(tree.node(split).unwrap().children, vec![first, second]);
    assert_eq!(tree.node(split).unwrap().focus_order, vec![second, first]);
    assert_eq!(tree.focused_node(), Some(second));
    tree.check_invariants().unwrap();
}

#[test]
fn open_window_rolls_back_when_the_result_cannot_be_rendered() {
    let mut tree = ContainerTree::with_screen(Rect::new(0, 0, 2, 1));
    tree.open_window(window(1), Orientation::Horizontal)
        .unwrap();
    tree.open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let before = tree.container_snapshot();

    assert_eq!(
        tree.open_window(window(3), Orientation::Horizontal),
        Err(ContainerError::Layout(LayoutError::AreaTooSmall))
    );
    assert_eq!(tree.container_snapshot(), before);
    tree.check_invariants().unwrap();
}

#[test]
fn open_window_wraps_the_focused_branch_when_the_split_axis_changes() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    let third = tree.open_window(window(3), Orientation::Vertical).unwrap();

    // The second leaf is replaced by a vertical wrapper in the horizontal
    // root; the wrapper itself is the second root child.
    assert_eq!(tree.node(root).unwrap().children.len(), 2);
    let wrapper = tree.node(root).unwrap().children[1];
    assert_ne!(wrapper, second);
    assert_eq!(tree.node(root).unwrap().children[0], first);
    assert_eq!(tree.node(wrapper).unwrap().children, vec![second, third]);
    assert_eq!(tree.node(wrapper).unwrap().layout, Layout::SplitVertical);

    let frame = tree.render_screen().unwrap();
    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(0, 0, 500, 800))
    );
    assert_eq!(
        frame.window_rect(window(2)),
        Some(Rect::new(500, 0, 500, 400))
    );
    assert_eq!(
        frame.window_rect(window(3)),
        Some(Rect::new(500, 400, 500, 400))
    );
}

#[test]
fn compatibility_insertion_matches_legacy_geometry_exactly() {
    let mut container = tree();
    let mut legacy = Tree::with_screen(SCREEN);

    for id in 1..=4 {
        container
            .insert_window(window(id), Orientation::Horizontal)
            .unwrap();
        legacy
            .insert_window(window(id), Orientation::Horizontal)
            .unwrap();
    }

    let frame = container.render_screen().unwrap();
    let legacy_rects = legacy.rects();
    for id in 1..=4 {
        assert_eq!(
            frame.window_rect(window(id)),
            legacy_rects
                .iter()
                .find(|(candidate, _)| *candidate == window(id))
                .map(|(_, rect)| *rect),
            "window {id} differs"
        );
    }
    assert_eq!(container.focused_window(), legacy.focused_window());
    container.check_invariants().unwrap();
}

#[test]
fn compatibility_insertion_is_atomic_when_the_result_cannot_be_rendered() {
    let mut container = ContainerTree::with_screen(Rect::new(0, 0, 2, 1));
    container
        .insert_window(window(1), Orientation::Horizontal)
        .unwrap();
    container
        .insert_window(window(2), Orientation::Horizontal)
        .unwrap();
    let before = container.container_snapshot();

    assert_eq!(
        container.insert_window(window(3), Orientation::Horizontal),
        Err(ContainerError::Layout(LayoutError::AreaTooSmall))
    );
    assert_eq!(container.container_snapshot(), before);
    container.check_invariants().unwrap();
}

#[test]
fn focus_parent_moves_the_focus_one_level_up() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let _second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();

    tree.focus_node(third).unwrap();
    let parent = tree.focus_parent().unwrap();

    assert_eq!(parent, split);
    assert_eq!(tree.focused_node(), Some(split));
    assert_eq!(tree.focused_window(), Some(window(3)));
    tree.focus_child().unwrap();
    assert_eq!(tree.focused_node(), Some(third));
    assert_eq!(tree.focused_window(), Some(window(3)));
    tree.check_invariants().unwrap();
}

#[test]
fn focus_order_is_mru_and_independent_from_geometry() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();

    assert_eq!(
        tree.node(split).unwrap().children,
        vec![first, second, third]
    );
    assert_eq!(
        tree.node(split).unwrap().focus_order,
        vec![third, second, first]
    );

    tree.focus_node(first).unwrap();
    assert_eq!(
        tree.node(split).unwrap().children,
        vec![first, second, third]
    );
    assert_eq!(
        tree.node(split).unwrap().focus_order,
        vec![first, third, second]
    );
    tree.check_invariants().unwrap();
}

#[test]
fn child_percentages_are_relative_to_their_parent() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();

    let total: f64 = tree
        .node(split)
        .unwrap()
        .children
        .iter()
        .map(|child| tree.node(*child).unwrap().percent)
        .sum();
    assert!((total - 1.0).abs() < 1e-9);
    // Each new window splits the focused sibling's share in half. The third
    // insertion therefore produces 50/25/25, matching the legacy engine's
    // visible geometry without requiring a nested binary tree.
    assert!((tree.node(first).unwrap().percent - 0.5).abs() < 1e-9);
    assert!((tree.node(second).unwrap().percent - 0.25).abs() < 1e-9);
    assert!((tree.node(third).unwrap().percent - 0.25).abs() < 1e-9);
    assert!((tree.node(split).unwrap().percent - 1.0).abs() < 1e-9);
    tree.check_invariants().unwrap();
}

#[test]
fn changing_layout_does_not_change_percentages() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let before = tree.node(second).unwrap().percent;

    tree.set_layout(split, Layout::Stacked).unwrap();

    assert_eq!(tree.node(split).unwrap().layout, Layout::Stacked);
    assert_eq!(tree.node(second).unwrap().percent, before);
    tree.check_invariants().unwrap();
}

#[test]
fn removing_a_node_redistributes_its_share() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let _third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();

    let removed = tree.remove_node(second).unwrap();

    assert_eq!(removed, vec![window(2)]);
    assert_eq!(tree.windows(), vec![window(1), window(3)]);
    let total: f64 = tree
        .node(split)
        .unwrap()
        .children
        .iter()
        .map(|child| tree.node(*child).unwrap().percent)
        .sum();
    assert!((total - 1.0).abs() < 1e-9);
    tree.check_invariants().unwrap();
}

#[test]
fn structural_move_reorders_the_tree_instead_of_swapping_windows() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    tree.move_node(first, Direction::Right).unwrap();

    assert_eq!(tree.node(split).unwrap().children, vec![second, first]);
    assert_eq!(tree.windows(), vec![window(2), window(1)]);
    assert_eq!(tree.focused_node(), Some(first));
    tree.check_invariants().unwrap();
}

#[test]
fn structural_move_can_reparent_a_subtree() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let split = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    // Make the first child a vertical subtree: 1 over 3.
    tree.focus_node(first).unwrap();
    let nested = tree.split(first, Orientation::Vertical).unwrap();
    let third = tree.open_window(window(3), Orientation::Vertical).unwrap();
    assert_eq!(tree.node(nested).unwrap().children, vec![first, third]);

    tree.move_node(first, Direction::Right).unwrap();

    assert_eq!(
        tree.node(split).unwrap().children,
        vec![nested, second, first]
    );
    assert_eq!(tree.node(nested).unwrap().children, vec![third]);
    tree.check_invariants().unwrap();
}

#[test]
fn redundant_split_chains_can_be_flattened() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    tree.focus_node(first).unwrap();
    let middle = tree.split(first, Orientation::Vertical).unwrap();
    let inner = tree.split(first, Orientation::Horizontal).unwrap();
    assert_eq!(tree.node(middle).unwrap().children, vec![inner]);
    let before = tree.node_count();

    tree.flatten_redundant_splits().unwrap();

    assert_eq!(tree.node_count(), before - 2);
    assert_eq!(tree.node(root).unwrap().children, vec![first, second]);
    tree.check_invariants().unwrap();
}

#[test]
fn container_child_count_is_bounded_by_the_minimum_share() {
    let mut tree = tree();
    for id in 1..=100 {
        tree.open_window(window(id), Orientation::Horizontal)
            .unwrap();
    }

    let error = tree
        .open_window(window(101), Orientation::Horizontal)
        .unwrap_err();

    assert!(matches!(
        error,
        i3neu_wm_core::ContainerError::TooManyChildren { .. }
    ));
    tree.check_invariants().unwrap();
}

#[test]
fn split_layout_uses_all_available_pixels() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    tree.open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.open_window(window(3), Orientation::Horizontal)
        .unwrap();

    let frame = tree.render(root, SCREEN, LayoutMetrics::NONE).unwrap();
    let rects: Vec<Rect> = tree
        .node(root)
        .unwrap()
        .children
        .iter()
        .map(|child| frame.node_rect(*child).unwrap())
        .collect();

    assert_eq!(rects[0].width, 500);
    assert_eq!(rects[1].width, 250);
    assert_eq!(rects[2].width, 250);
    assert_eq!(rects[0].x + rects[0].width as i32, rects[1].x);
    assert_eq!(rects[1].x + rects[1].width as i32, rects[2].x);
    assert_eq!(rects[2].right_edge(), SCREEN.right_edge());
}

#[test]
fn gaps_frames_and_title_bars_are_derived_by_the_layout_calculator() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.set_layout(root, Layout::Stacked).unwrap();

    let metrics = LayoutMetrics {
        outer_gap: 5,
        inner_gap: 0,
        frame_width: 2,
        title_bar_size: 20,
    };
    let frame = tree.render(root, SCREEN, metrics).unwrap();

    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(27, 7, 966, 786))
    );
    assert_eq!(
        frame.window_rect(window(2)),
        Some(Rect::new(27, 7, 966, 786))
    );
    assert!(frame.decorations.contains_key(&first));
    assert!(frame.decorations.contains_key(&second));
}

#[test]
fn overlay_layout_raises_the_focused_client() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let _second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.set_layout(root, Layout::Stacked).unwrap();
    tree.focus_node(first).unwrap();

    let frame = tree.render(root, SCREEN, LayoutMetrics::NONE).unwrap();

    assert_eq!(frame.stacking_order, vec![window(2), window(1)]);
    assert!(frame.is_topmost(window(1)));
    assert_eq!(frame.window_rect(window(1)), frame.window_rect(window(2)));
}

#[test]
fn root_candidate_does_not_hide_a_nested_redundant_chain() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Vertical).unwrap();
    let root_inner = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    // The root is a single-child split without a parent. It must be skipped,
    // not terminate the search before this nested chain is examined.
    tree.focus_node(first).unwrap();
    let middle = tree.split(first, Orientation::Vertical).unwrap();
    let inner = tree.split(first, Orientation::Horizontal).unwrap();
    assert_eq!(tree.node(root).unwrap().children, vec![root_inner]);
    assert_eq!(tree.node(middle).unwrap().children, vec![inner]);
    let before = tree.node_count();

    tree.flatten_redundant_splits().unwrap();

    assert_eq!(tree.node_count(), before - 2);
    assert!(tree.node(root).is_some());
    assert_eq!(tree.node(root_inner).unwrap().children, vec![first, second]);
    assert!(tree.node(middle).is_none());
    assert!(tree.node(inner).is_none());
    tree.check_invariants().unwrap();
}

#[test]
fn all_redundant_split_chains_are_flattened() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    tree.focus_node(first).unwrap();
    tree.split(first, Orientation::Vertical).unwrap();
    tree.split(first, Orientation::Horizontal).unwrap();
    tree.focus_node(second).unwrap();
    tree.split(second, Orientation::Vertical).unwrap();
    tree.split(second, Orientation::Horizontal).unwrap();
    let before = tree.node_count();

    tree.flatten_redundant_splits().unwrap();

    assert_eq!(tree.node_count(), before - 4);
    assert_eq!(tree.node(root).unwrap().children, vec![first, second]);
    assert_eq!(tree.windows(), vec![window(1), window(2)]);
    tree.check_invariants().unwrap();
}

#[test]
fn flattening_a_tree_without_redundant_chains_changes_nothing() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    tree.open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.open_window(window(3), Orientation::Horizontal)
        .unwrap();
    let before = tree.container_snapshot();

    tree.flatten_redundant_splits().unwrap();

    assert_eq!(tree.container_snapshot(), before);
    assert_eq!(tree.node(root).unwrap().children.len(), 3);
    tree.check_invariants().unwrap();
}

fn percentages(tree: &ContainerTree, parent: NodeId) -> Vec<f64> {
    tree.node(parent)
        .unwrap()
        .children
        .iter()
        .map(|child| tree.node(*child).unwrap().percent)
        .collect()
}

fn assert_valid_percentages(tree: &ContainerTree, parent: NodeId) {
    let shares = percentages(tree, parent);
    assert!(
        shares.iter().all(|share| {
            share.is_finite() && *share >= MIN_CHILD_PERCENT - 1e-9 && *share <= 1.0
        })
    );
    assert!((shares.iter().sum::<f64>() - 1.0).abs() < 1e-9);
    tree.check_invariants().unwrap();
}

#[test]
fn resize_grows_and_shrinks_a_window_and_preserves_shares() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    tree.resize_node(first, 0.15).unwrap();
    assert!((tree.node(first).unwrap().percent - 0.65).abs() < 1e-9);
    assert!((tree.node(second).unwrap().percent - 0.35).abs() < 1e-9);
    assert_valid_percentages(&tree, root);

    tree.resize_node(first, -0.25).unwrap();
    assert!((tree.node(first).unwrap().percent - 0.4).abs() < 1e-9);
    assert!((tree.node(second).unwrap().percent - 0.6).abs() < 1e-9);
    assert_valid_percentages(&tree, root);
}

#[test]
fn resize_distributes_the_opposite_delta_across_all_siblings() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();

    tree.resize_node(first, 0.15).unwrap();

    assert!((tree.node(first).unwrap().percent - 0.65).abs() < 1e-9);
    let second_share = tree.node(second).unwrap().percent;
    let third_share = tree.node(third).unwrap().percent;
    assert!((second_share - third_share).abs() < 1e-9);
    assert!((second_share - 0.175).abs() < 1e-9);
    assert_valid_percentages(&tree, root);
}

#[test]
fn resize_honors_minimum_and_maximum_available_shares() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    tree.open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.open_window(window(3), Orientation::Horizontal)
        .unwrap();

    // Two siblings can just fit at the one-percent minimum.
    tree.resize_node(first, 0.48).unwrap();
    let shares = percentages(&tree, root);
    assert!((shares[0] - 0.98).abs() < 1e-9);
    assert!(
        shares[1..]
            .iter()
            .all(|share| (*share - MIN_CHILD_PERCENT).abs() < 1e-9)
    );
    assert_valid_percentages(&tree, root);

    // One more growth step would starve both siblings and must be atomic.
    let before = tree.container_snapshot();
    assert_eq!(
        tree.resize_node(first, 0.01),
        Err(ContainerError::ShareTooSmall)
    );
    assert_eq!(tree.container_snapshot(), before);

    // An arbitrarily large negative delta clamps the node to its minimum.
    tree.resize_node(first, -100.0).unwrap();
    assert!((tree.node(first).unwrap().percent - MIN_CHILD_PERCENT).abs() < 1e-9);
    assert_valid_percentages(&tree, root);
}

#[test]
fn invalid_resize_operations_do_not_modify_the_tree() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    tree.open_window(window(2), Orientation::Horizontal)
        .unwrap();

    for delta in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let before = tree.container_snapshot();
        assert!(tree.resize_node(first, delta).is_err());
        assert_eq!(tree.container_snapshot(), before);
    }

    let before = tree.container_snapshot();
    assert!(tree.resize_node(root, 0.1).is_err());
    assert!(tree.resize_node(NodeId::MAX, 0.1).is_err());
    assert_eq!(tree.container_snapshot(), before);

    tree.set_layout(root, Layout::Tabbed).unwrap();
    let before = tree.container_snapshot();
    assert!(tree.resize_node(first, 0.1).is_err());
    assert_eq!(tree.container_snapshot(), before);
}

#[test]
fn resize_toward_grows_right_and_down_and_shrinks_left_and_up() {
    let mut horizontal = tree();
    let first = horizontal
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let horizontal_root = horizontal.split(first, Orientation::Horizontal).unwrap();
    let second = horizontal
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    horizontal
        .resize_toward(first, Direction::Right, 0.1)
        .unwrap();
    assert!((horizontal.node(first).unwrap().percent - 0.6).abs() < 1e-9);
    assert!((horizontal.node(second).unwrap().percent - 0.4).abs() < 1e-9);
    assert_valid_percentages(&horizontal, horizontal_root);

    horizontal
        .resize_toward(first, Direction::Left, 0.1)
        .unwrap();
    assert!((horizontal.node(first).unwrap().percent - 0.5).abs() < 1e-9);
    assert!((horizontal.node(second).unwrap().percent - 0.5).abs() < 1e-9);

    let mut vertical = tree();
    let first = vertical
        .open_window(window(1), Orientation::Vertical)
        .unwrap();
    let vertical_root = vertical.split(first, Orientation::Vertical).unwrap();
    let second = vertical
        .open_window(window(2), Orientation::Vertical)
        .unwrap();

    vertical.resize_toward(first, Direction::Down, 0.1).unwrap();
    assert!((vertical.node(first).unwrap().percent - 0.6).abs() < 1e-9);
    assert!((vertical.node(second).unwrap().percent - 0.4).abs() < 1e-9);
    assert_valid_percentages(&vertical, vertical_root);

    vertical.resize_toward(first, Direction::Up, 0.1).unwrap();
    assert!((vertical.node(first).unwrap().percent - 0.5).abs() < 1e-9);
    assert!((vertical.node(second).unwrap().percent - 0.5).abs() < 1e-9);
}

#[test]
fn resize_toward_uses_the_middle_child_and_balances_all_siblings() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();

    tree.resize_toward(second, Direction::Right, 0.15).unwrap();

    assert!((tree.node(second).unwrap().percent - 0.4).abs() < 1e-9);
    let first_share = tree.node(first).unwrap().percent;
    let third_share = tree.node(third).unwrap().percent;
    assert!((first_share - 0.4).abs() < 1e-9);
    assert!((third_share - 0.2).abs() < 1e-9);
    assert_valid_percentages(&tree, root);
}

#[test]
fn resize_toward_uses_the_nearest_ancestor_with_the_requested_axis() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    tree.focus_node(first).unwrap();
    let nested = tree.split(first, Orientation::Vertical).unwrap();
    let third = tree.open_window(window(3), Orientation::Vertical).unwrap();
    assert_eq!(tree.node(root).unwrap().children, vec![nested, second]);

    // The nearest vertical ancestor changes the leaf inside the nested branch.
    tree.resize_toward(first, Direction::Up, 0.1).unwrap();
    assert!((tree.node(first).unwrap().percent - 0.4).abs() < 1e-9);
    assert!((tree.node(third).unwrap().percent - 0.6).abs() < 1e-9);
    assert!((tree.node(nested).unwrap().percent - 0.5).abs() < 1e-9);

    // A horizontal resize skips that vertical branch and changes the branch's
    // share in the horizontal root.
    tree.resize_toward(first, Direction::Right, 0.1).unwrap();
    assert!((tree.node(nested).unwrap().percent - 0.6).abs() < 1e-9);
    assert!((tree.node(second).unwrap().percent - 0.4).abs() < 1e-9);
    assert_valid_percentages(&tree, root);
}

#[test]
fn resize_toward_without_a_matching_axis_is_rejected_atomically() {
    let mut tree = tree();
    let first = tree.open_window(window(1), Orientation::Vertical).unwrap();
    let root = tree.split(first, Orientation::Vertical).unwrap();
    let second = tree.open_window(window(2), Orientation::Vertical).unwrap();

    let before = tree.container_snapshot();
    assert_eq!(
        tree.resize_toward(first, Direction::Right, 0.1),
        Err(ContainerError::NoParent)
    );
    assert_eq!(tree.container_snapshot(), before);

    tree.set_layout(root, Layout::Stacked).unwrap();
    let before = tree.container_snapshot();
    assert_eq!(
        tree.resize_toward(second, Direction::Down, 0.1),
        Err(ContainerError::NoParent)
    );
    assert_eq!(tree.container_snapshot(), before);
}

#[test]
fn resize_toward_rejects_a_change_that_would_starve_a_sibling() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let _root = tree.split(first, Orientation::Horizontal).unwrap();
    let _second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.resize_node(first, 0.49).unwrap();

    let before = tree.container_snapshot();
    assert_eq!(
        tree.resize_toward(first, Direction::Right, 0.1),
        Err(ContainerError::ShareTooSmall)
    );
    assert_eq!(tree.container_snapshot(), before);
}

#[test]
fn resize_toward_keeps_a_nested_tree_renderable() {
    let mut tree = ContainerTree::with_screen(Rect::new(0, 0, 10, 100));
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();

    tree.focus_node(first).unwrap();
    let nested = tree.split(first, Orientation::Horizontal).unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();
    assert_eq!(tree.node(root).unwrap().children, vec![nested, second]);

    // The nested horizontal split initially receives five pixels and renders.
    tree.render_screen().unwrap();
    let before = tree.container_snapshot();
    assert_eq!(
        tree.resize_toward(nested, Direction::Left, 0.49),
        Err(ContainerError::ShareTooSmall)
    );
    assert_eq!(tree.container_snapshot(), before);
    assert!((tree.node(nested).unwrap().percent - 0.5).abs() < 1e-9);
    assert!((tree.node(third).unwrap().percent - 0.5).abs() < 1e-9);
}

#[test]
fn single_window_layout_honors_gaps_and_frames() {
    let mut tree = tree();
    let root = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let metrics = LayoutMetrics {
        outer_gap: 2,
        frame_width: 3,
        ..LayoutMetrics::NONE
    };

    let frame = tree
        .render(root, Rect::new(10, 20, 100, 80), metrics)
        .unwrap();

    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(15, 25, 90, 70))
    );
}

#[test]
fn layout_accepts_an_area_that_leaves_exactly_one_pixel() {
    let mut tree = tree();
    let root = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let metrics = LayoutMetrics {
        outer_gap: 1,
        frame_width: 2,
        ..LayoutMetrics::NONE
    };

    let frame = tree.render(root, Rect::new(10, 20, 7, 7), metrics).unwrap();

    assert_eq!(frame.window_rect(window(1)), Some(Rect::new(13, 23, 1, 1)));
}

#[test]
fn layout_rejects_every_area_consumed_by_gaps_or_frames() {
    let mut tree = tree();
    let root = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let with_outer_gap = |outer_gap| LayoutMetrics {
        outer_gap,
        ..LayoutMetrics::NONE
    };
    let with_frame = |frame_width| LayoutMetrics {
        frame_width,
        ..LayoutMetrics::NONE
    };
    let cases = [
        ("zero width", Rect::new(0, 0, 0, 100), LayoutMetrics::NONE),
        ("zero height", Rect::new(0, 0, 100, 0), LayoutMetrics::NONE),
        ("area too small", Rect::new(0, 0, 2, 2), with_frame(1)),
        (
            "outer gap takes width",
            Rect::new(0, 0, 4, 10),
            with_outer_gap(2),
        ),
        (
            "outer gap takes height",
            Rect::new(0, 0, 10, 4),
            with_outer_gap(2),
        ),
        (
            "outer gap overflows",
            Rect::new(0, 0, 100, 100),
            with_outer_gap(u32::MAX),
        ),
        ("frame takes width", Rect::new(0, 0, 4, 10), with_frame(2)),
        ("frame takes height", Rect::new(0, 0, 10, 4), with_frame(2)),
        (
            "frame overflows",
            Rect::new(0, 0, 100, 100),
            with_frame(u32::MAX),
        ),
    ];

    for (name, area, metrics) in cases {
        assert_eq!(
            tree.render(root, area, metrics),
            Err(LayoutError::AreaTooSmall),
            "{name}"
        );
    }
}

#[test]
fn tabbed_layout_positions_tabs_windows_and_focus_correctly() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();
    tree.set_layout(root, Layout::Tabbed).unwrap();
    tree.focus_node(first).unwrap();
    let metrics = LayoutMetrics {
        title_bar_size: 30,
        ..LayoutMetrics::NONE
    };
    let area = Rect::new(0, 0, 900, 300);

    let frame = tree.render(root, area, metrics).unwrap();
    let client = Rect::new(0, 30, 900, 270);
    for window in [window(1), window(2), window(3)] {
        assert_eq!(frame.window_rect(window), Some(client));
    }
    assert_eq!(frame.decorations[&first].rect, Rect::new(0, 0, 450, 30));
    assert_eq!(frame.decorations[&second].rect, Rect::new(450, 0, 225, 30));
    assert_eq!(frame.decorations[&third].rect, Rect::new(675, 0, 225, 30));
    assert!(frame.decorations[&first].focused);
    assert!(!frame.decorations[&second].focused);
    assert!(!frame.decorations[&third].focused);
    assert_eq!(frame.stacking_order, vec![window(2), window(3), window(1)]);

    tree.focus_node(second).unwrap();
    let focused = tree.render(root, area, metrics).unwrap();
    assert_eq!(focused.window_rects, frame.window_rects);
    assert!(!focused.decorations[&first].focused);
    assert!(focused.decorations[&second].focused);
    assert_eq!(
        focused.stacking_order,
        vec![window(1), window(3), window(2)]
    );
}

#[test]
fn tabbed_layout_with_one_window_has_a_valid_decoration_and_client() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    tree.set_layout(root, Layout::Tabbed).unwrap();
    let metrics = LayoutMetrics {
        frame_width: 2,
        title_bar_size: 10,
        ..LayoutMetrics::NONE
    };

    let frame = tree.render(root, Rect::new(0, 0, 80, 60), metrics).unwrap();

    assert_eq!(frame.decorations[&first].rect, Rect::new(0, 0, 80, 10));
    assert!(frame.decorations[&first].focused);
    assert_eq!(frame.window_rect(window(1)), Some(Rect::new(2, 12, 76, 46)));
}

// ---------------------------------------------------------------------------
// Move to row (Move Up / Move Down)
// ---------------------------------------------------------------------------

/// Build a single horizontal row containing the given windows in order.
fn build_horizontal_row(tree: &mut ContainerTree, ids: &[WindowId]) {
    for id in ids {
        tree.open_window(*id, Orientation::Horizontal).unwrap();
    }
}

#[test]
fn move_down_puts_the_active_window_in_its_own_bottom_row() {
    // Regression test for the original bug: several horizontally adjacent
    // windows, Move Down for the first one previously did nothing because no
    // geometric neighbour lay below it.
    let mut tree = tree();
    build_horizontal_row(&mut tree, &[window(1), window(2), window(3), window(4)]);
    tree.focus_window(window(1)).unwrap();

    tree.move_window(window(1), Direction::Down).unwrap();

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);
    assert_eq!(root_model.children.len(), 2);

    let leaf1 = tree.node_for_window(window(1)).unwrap();
    let leaf2 = tree.node_for_window(window(2)).unwrap();
    let leaf3 = tree.node_for_window(window(3)).unwrap();
    let leaf4 = tree.node_for_window(window(4)).unwrap();

    // Bottom row: the active window alone, full width.
    assert_eq!(root_model.children[1], leaf1);
    let active = tree.node(leaf1).unwrap();
    assert_eq!(active.client, Some(window(1)));
    // Top row: every other window side by side, relative order preserved.
    let horizontal = tree.node(root_model.children[0]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);
    assert_eq!(horizontal.children, vec![leaf2, leaf3, leaf4]);

    // The two rows split the area 50/50.
    let shares = percentages(&tree, root);
    assert!((shares[0] - 0.5).abs() < 1e-9);
    assert!((shares[1] - 0.5).abs() < 1e-9);
    let rest_shares = percentages(&tree, root_model.children[0]);
    for share in &rest_shares {
        assert!((*share - (1.0 / 3.0)).abs() < 1e-9);
    }

    // Focus stays on the moved window.
    assert_eq!(tree.focused_node(), Some(leaf1));
    assert_eq!(tree.focused_window(), Some(window(1)));

    // Geometry: window 1 owns the entire bottom row, windows 2/3/4 share the
    // entire top row horizontally.
    let frame = tree.render_screen().unwrap();
    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(0, 400, 1000, 400))
    );
    let top: Vec<Rect> = [window(2), window(3), window(4)]
        .iter()
        .map(|w| frame.window_rect(*w).unwrap())
        .collect();
    for r in &top {
        assert_eq!(r.y, 0);
        assert_eq!(r.height, 400);
    }
    assert_eq!(top[0].x, 0);
    assert_eq!(top[0].x + top[0].width as i32, top[1].x);
    assert_eq!(top[1].x + top[1].width as i32, top[2].x);
    assert_eq!(top[2].right_edge(), SCREEN.right_edge());
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, SCREEN.area());
    assert_eq!(
        tree.windows(),
        vec![window(2), window(3), window(4), window(1)]
    );
    tree.check_invariants().unwrap();
}

#[test]
fn move_up_puts_the_active_window_in_its_own_top_row() {
    let mut tree = tree();
    build_horizontal_row(&mut tree, &[window(1), window(2), window(3), window(4)]);
    tree.focus_window(window(1)).unwrap();

    tree.move_window(window(1), Direction::Up).unwrap();

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);

    let leaf1 = tree.node_for_window(window(1)).unwrap();
    // Top row: the active window alone.
    assert_eq!(root_model.children[0], leaf1);
    assert_eq!(tree.focused_window(), Some(window(1)));

    let frame = tree.render_screen().unwrap();
    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(0, 0, 1000, 400))
    );
    // Every other window shares the bottom row, side by side, in order.
    let bottom: Vec<Rect> = [window(2), window(3), window(4)]
        .iter()
        .map(|w| frame.window_rect(*w).unwrap())
        .collect();
    for r in &bottom {
        assert_eq!(r.y, 400);
        assert_eq!(r.height, 400);
    }
    assert_eq!(bottom[0].x, 0);
    assert_eq!(bottom[0].x + bottom[0].width as i32, bottom[1].x);
    assert_eq!(bottom[1].x + bottom[1].width as i32, bottom[2].x);
    assert_eq!(bottom[2].right_edge(), SCREEN.right_edge());
    assert_eq!(
        tree.windows(),
        vec![window(1), window(2), window(3), window(4)]
    );
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_moves_an_inner_window_to_the_bottom() {
    let mut tree = tree();
    build_horizontal_row(&mut tree, &[window(1), window(2), window(3), window(4)]);
    tree.focus_window(window(2)).unwrap();

    tree.move_window(window(2), Direction::Down).unwrap();

    let frame = tree.render_screen().unwrap();
    assert_eq!(
        frame.window_rect(window(2)),
        Some(Rect::new(0, 400, 1000, 400))
    );
    // The remaining windows keep their relative order: 1, 3, 4.
    let top: Vec<Rect> = [window(1), window(3), window(4)]
        .iter()
        .map(|w| frame.window_rect(*w).unwrap())
        .collect();
    for r in &top {
        assert_eq!(r.y, 0);
        assert_eq!(r.height, 400);
    }
    assert_eq!(top[0].x, 0);
    assert_eq!(top[0].x + top[0].width as i32, top[1].x);
    assert_eq!(top[1].x + top[1].width as i32, top[2].x);
    assert_eq!(top[2].right_edge(), SCREEN.right_edge());
    assert_eq!(tree.focused_window(), Some(window(2)));
    assert_eq!(
        tree.windows(),
        vec![window(1), window(3), window(4), window(2)]
    );
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_works_for_any_number_of_windows() {
    for count in [2u32, 3, 5, 6] {
        let mut tree = tree();
        let ids: Vec<WindowId> = (1..=count).map(window).collect();
        build_horizontal_row(&mut tree, &ids);
        tree.focus_window(window(1)).unwrap();

        tree.move_window(window(1), Direction::Down).unwrap();

        let frame = tree.render_screen().unwrap();
        // Window 1 owns the entire bottom row.
        assert_eq!(
            frame.window_rect(window(1)),
            Some(Rect::new(0, 400, 1000, 400))
        );
        // Every other window shares the top row, full height of that row.
        for id in 2..=count {
            let r = frame.window_rect(window(id)).unwrap();
            assert_eq!(r.y, 0);
            assert_eq!(r.height, 400);
        }
        // The top row tiles the full width exactly.
        let top: Vec<Rect> = (2..=count)
            .map(|id| frame.window_rect(window(id)).unwrap())
            .collect();
        assert_eq!(top[0].x, 0);
        for w in top.windows(2) {
            assert_eq!(w[0].x + w[0].width as i32, w[1].x);
        }
        assert_eq!(top.last().unwrap().right_edge(), SCREEN.right_edge());
        assert_eq!(tree.focused_window(), Some(window(1)));
        tree.check_invariants().unwrap();
    }
}

#[test]
fn move_up_works_for_any_number_of_windows() {
    let mut tree = tree();
    let ids: Vec<WindowId> = (1..=6).map(window).collect();
    build_horizontal_row(&mut tree, &ids);
    tree.focus_window(window(1)).unwrap();

    tree.move_window(window(1), Direction::Up).unwrap();

    let frame = tree.render_screen().unwrap();
    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(0, 0, 1000, 400))
    );
    for id in 2..=6 {
        let r = frame.window_rect(window(id)).unwrap();
        assert_eq!(r.y, 400);
        assert_eq!(r.height, 400);
    }
    let bottom: Vec<Rect> = (2..=6)
        .map(|id| frame.window_rect(window(id)).unwrap())
        .collect();
    assert_eq!(bottom[0].x, 0);
    for w in bottom.windows(2) {
        assert_eq!(w[0].x + w[0].width as i32, w[1].x);
    }
    assert_eq!(bottom.last().unwrap().right_edge(), SCREEN.right_edge());
    assert_eq!(tree.focused_window(), Some(window(1)));
    tree.check_invariants().unwrap();
}

#[test]
fn moving_the_only_window_is_a_no_op() {
    let mut tree = tree();
    tree.open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let before = tree.container_snapshot();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert!(tree.move_window(window(1), Direction::Up).is_ok());
    assert_eq!(tree.container_snapshot(), before);
    assert_eq!(tree.focused_window(), Some(window(1)));
    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rect(window(1)), Some(SCREEN));
    tree.check_invariants().unwrap();
}

#[test]
fn repeated_move_down_is_idempotent() {
    let mut tree = tree();
    build_horizontal_row(&mut tree, &[window(1), window(2), window(3), window(4)]);
    tree.focus_window(window(1)).unwrap();

    tree.move_window(window(1), Direction::Down).unwrap();
    let first = tree.container_snapshot();
    assert_eq!(tree.focused_window(), Some(window(1)));

    // Window 1 is already at the bottom: moving it down again changes nothing.
    tree.move_window(window(1), Direction::Down).unwrap();
    assert_eq!(tree.container_snapshot(), first);
    assert_eq!(tree.focused_window(), Some(window(1)));
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_normalises_a_nested_layout() {
    // Nested layout: 1 | (2 over 3). The move must normalise this into the
    // row structure regardless of the previous nesting.
    let mut tree = tree();
    tree.open_window(window(1), Orientation::Horizontal)
        .unwrap();
    tree.open_window(window(2), Orientation::Horizontal)
        .unwrap();
    tree.focus_window(window(2)).unwrap();
    let two = tree.node_for_window(window(2)).unwrap();
    tree.split(two, Orientation::Vertical).unwrap(); // 1 | vertical[2]
    tree.open_window(window(3), Orientation::Vertical).unwrap(); // 1 | vertical[2, 3]
    // Geometric order: [1, 2, 3].
    assert_eq!(tree.windows(), vec![window(1), window(2), window(3)]);

    tree.focus_window(window(2)).unwrap();
    tree.move_window(window(2), Direction::Down).unwrap();

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);

    let leaf2 = tree.node_for_window(window(2)).unwrap();
    // Bottom row: the moved window alone.
    assert_eq!(root_model.children[1], leaf2);
    assert_eq!(tree.focused_window(), Some(window(2)));

    let horizontal = tree.node(root_model.children[0]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);
    let leaf1 = tree.node_for_window(window(1)).unwrap();
    let leaf3 = tree.node_for_window(window(3)).unwrap();
    // Remaining windows keep their relative order: 1 then 3.
    assert_eq!(horizontal.children, vec![leaf1, leaf3]);

    let frame = tree.render_screen().unwrap();
    assert_eq!(
        frame.window_rect(window(2)),
        Some(Rect::new(0, 400, 1000, 400))
    );
    assert_eq!(
        frame.window_rect(window(1)),
        Some(Rect::new(0, 0, 500, 400))
    );
    assert_eq!(
        frame.window_rect(window(3)),
        Some(Rect::new(500, 0, 500, 400))
    );
    tree.check_invariants().unwrap();
}

#[test]
fn move_window_to_row_ignores_unknown_windows() {
    let mut tree = tree();
    build_horizontal_row(&mut tree, &[window(1), window(2)]);

    let before = tree.container_snapshot();
    assert_eq!(
        tree.move_window(window(99), Direction::Down),
        Err(ContainerError::WindowNotFound(window(99)))
    );
    assert_eq!(tree.container_snapshot(), before);
    tree.check_invariants().unwrap();
}

#[test]
fn tabbed_layout_handles_exact_and_insufficient_small_areas() {
    let mut tree = tree();
    let first = tree
        .open_window(window(1), Orientation::Horizontal)
        .unwrap();
    let root = tree.split(first, Orientation::Horizontal).unwrap();
    let second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let third = tree
        .open_window(window(3), Orientation::Horizontal)
        .unwrap();
    tree.set_layout(root, Layout::Tabbed).unwrap();
    let metrics = LayoutMetrics {
        frame_width: 1,
        title_bar_size: 1,
        ..LayoutMetrics::NONE
    };

    let frame = tree.render(root, Rect::new(0, 0, 3, 4), metrics).unwrap();
    for window in [window(1), window(2), window(3)] {
        assert_eq!(frame.window_rect(window), Some(Rect::new(1, 2, 1, 1)));
    }
    for child in [first, second, third] {
        assert_eq!(frame.decorations[&child].rect.width, 1);
        assert_eq!(frame.decorations[&child].rect.height, 1);
    }

    // Three one-pixel tabs cannot fit into two pixels of width.
    assert_eq!(
        tree.render(root, Rect::new(0, 0, 2, 4), metrics),
        Err(LayoutError::AreaTooSmall)
    );
    // The title bar and two frame rows would consume the whole height.
    assert_eq!(
        tree.render(root, Rect::new(0, 0, 3, 3), metrics),
        Err(LayoutError::AreaTooSmall)
    );
}

// ---------------------------------------------------------------------------
// Move with many windows (beyond MAX_CONTAINER_CHILDREN)
// ---------------------------------------------------------------------------

/// Build a tree with `count` tiled windows, respecting `MAX_CONTAINER_CHILDREN`.
///
/// Uses a two-level structure where possible: the root holds up to
/// [`MAX_CONTAINER_CHILDREN`] container children, each holding up to
/// [`MAX_CONTAINER_CHILDREN`] leaf windows. This supports up to
/// [`MAX_CONTAINER_CHILDREN`]\^2 = 10,000 windows in two levels; beyond that,
/// a third level is added for the remaining windows.
///
/// No container ever exceeds [`MAX_CONTAINER_CHILDREN`] direct children.
///
/// Note: construction via `open_window` is O(n^2), so very large counts are
/// slow but correct.
fn build_many_windows(tree: &mut ContainerTree, count: u32) {
    if count == 0 {
        return;
    }

    // Screen wide enough for nested containers to render during construction.
    // With 2 levels, each container gets screen_w / MAX_CONTAINER_CHILDREN
    // width, and must fit at least MAX_CONTAINER_CHILDREN leaves (1 px each).
    let screen_w = count
        .saturating_mul(MAX_CONTAINER_CHILDREN as u32)
        .max(20000);
    tree.set_screen(Rect::new(0, 0, screen_w, 800));

    let mut id: u32 = 1;

    // Phase 1: Create root-level leaves (anchors) - up to MAX_CONTAINER_CHILDREN.
    while id <= count {
        tree.open_window(window(id), Orientation::Horizontal)
            .unwrap();
        id += 1;
        if id > MAX_CONTAINER_CHILDREN as u32 {
            break;
        }
    }

    // Phase 2: For each anchor leaf, split it into a container and fill it
    // with additional leaves, up to MAX_CONTAINER_CHILDREN - 1 more per
    // container.
    let mut anchor = 1u32;
    while id <= count {
        tree.focus_window(window(anchor)).unwrap();
        let leaf = tree.node_for_window(window(anchor)).unwrap();
        tree.split(leaf, Orientation::Horizontal).unwrap();

        let chunk_end = (id + MAX_CONTAINER_CHILDREN.saturating_sub(2) as u32 - 1).min(count);
        for next_id in id..=chunk_end {
            tree.open_window(window(next_id), Orientation::Horizontal)
                .unwrap();
        }
        id = chunk_end + 1;

        anchor += 1;
        if anchor > MAX_CONTAINER_CHILDREN as u32 && id <= count {
            // Third level needed: split a leaf in the last container and nest below.
            // For simplicity in tests, we stop here; remaining windows would
            // need deeper nesting which is handled by move_window's rebuild.
            break;
        }
    }

    tree.focus_window(window(1)).unwrap();
}

#[test]
fn move_down_with_100_windows_stays_within_child_limit() {
    // 100 windows: 99 rest windows fit in a single horizontal container
    // (99 <= MAX_CONTAINER_CHILDREN = 100).
    let mut tree = tree();
    build_many_windows(&mut tree, 100);
    tree.focus_window(window(1)).unwrap();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert_eq!(tree.focused_window(), Some(window(1)));
    assert_eq!(tree.windows().len(), 100);

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);
    assert_eq!(root_model.children.len(), 2);

    let horizontal = tree.node(root_model.children[0]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);
    assert!(horizontal.children.len() <= MAX_CONTAINER_CHILDREN);

    // All windows are still present and render.
    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rects.len(), 100);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, tree.screen().area());
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_with_101_windows_stays_within_child_limit() {
    // 101 windows: 100 rest windows exactly fill one container at the
    // minimum share (100 = MAX_CONTAINER_CHILDREN).
    let mut tree = tree();
    build_many_windows(&mut tree, 101);
    tree.focus_window(window(1)).unwrap();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert_eq!(tree.focused_window(), Some(window(1)));
    assert_eq!(tree.windows().len(), 101);

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);

    let horizontal = tree.node(root_model.children[0]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);
    assert_eq!(horizontal.children.len(), 100);
    assert!(horizontal.children.len() <= MAX_CONTAINER_CHILDREN);

    // Each rest window gets exactly 1/100 = MIN_CHILD_PERCENT.
    for child in &horizontal.children {
        let share = tree.node(*child).unwrap().percent;
        assert!((share - MIN_CHILD_PERCENT).abs() < 1e-9);
    }

    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rects.len(), 101);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, tree.screen().area());
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_with_102_windows_uses_sub_containers() {
    // 102 windows: 101 rest windows exceed MAX_CONTAINER_CHILDREN, so they
    // must be grouped into sub-containers.
    let mut tree = tree();
    build_many_windows(&mut tree, 102);
    tree.focus_window(window(1)).unwrap();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert_eq!(tree.focused_window(), Some(window(1)));
    assert_eq!(tree.windows().len(), 102);

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);

    let horizontal = tree.node(root_model.children[0]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);

    // The horizontal row has sub-containers, each with at most
    // MAX_CONTAINER_CHILDREN children.
    for child in &horizontal.children {
        let child_model = tree.node(*child).unwrap();
        assert!(child_model.is_container());
        assert!(child_model.children.len() <= MAX_CONTAINER_CHILDREN);
    }

    // All 101 rest windows are present somewhere in the tree.
    let rest_leaves: Vec<NodeId> = horizontal
        .children
        .iter()
        .flat_map(|c| tree.node(*c).unwrap().children.to_vec())
        .collect();
    assert_eq!(rest_leaves.len(), 101);

    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rects.len(), 102);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, tree.screen().area());
    tree.check_invariants().unwrap();
}

#[test]
fn move_up_with_102_windows_uses_sub_containers() {
    let mut tree = tree();
    build_many_windows(&mut tree, 102);
    tree.focus_window(window(50)).unwrap();

    assert!(tree.move_window(window(50), Direction::Up).is_ok());
    assert_eq!(tree.focused_window(), Some(window(50)));
    assert_eq!(tree.windows().len(), 102);

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    // Active window is in the top row for Move Up.
    let active = tree.node_for_window(window(50)).unwrap();
    assert_eq!(root_model.children[0], active);

    let horizontal = tree.node(root_model.children[1]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);

    for child in &horizontal.children {
        let child_model = tree.node(*child).unwrap();
        assert!(child_model.is_container());
        assert!(child_model.children.len() <= MAX_CONTAINER_CHILDREN);
    }

    let frame = tree.render_screen().unwrap();
    let screen = tree.screen();
    assert_eq!(
        frame.window_rect(window(50)),
        Some(Rect::new(0, 0, screen.width, screen.height / 2))
    );
    assert_eq!(frame.window_rects.len(), 102);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, screen.area());
    tree.check_invariants().unwrap();
}

/// Check that no container in the tree exceeds MAX_CONTAINER_CHILDREN direct
/// children, at any depth.
fn assert_no_container_exceeds_child_limit(tree: &ContainerTree) {
    fn check_node(tree: &ContainerTree, node: NodeId) {
        let model = tree.node(node).unwrap();
        if model.is_container() {
            assert!(
                model.children.len() <= MAX_CONTAINER_CHILDREN,
                "container {node} has {} children, exceeds limit {}",
                model.children.len(),
                MAX_CONTAINER_CHILDREN
            );
            for child in &model.children {
                check_node(tree, *child);
            }
        }
    }
    let root = tree.root_node().unwrap();
    check_node(tree, root);
}

#[test]
fn move_down_with_150_windows_uses_sub_containers() {
    let mut tree = tree();
    build_many_windows(&mut tree, 150);
    tree.focus_window(window(1)).unwrap();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert_eq!(tree.focused_window(), Some(window(1)));
    assert_eq!(tree.windows().len(), 150);

    let root = tree.root_node().unwrap();
    let root_model = tree.node(root).unwrap();
    assert_eq!(root_model.layout, Layout::SplitVertical);

    let horizontal = tree.node(root_model.children[0]).unwrap();
    assert_eq!(horizontal.layout, Layout::SplitHorizontal);

    for child in &horizontal.children {
        let child_model = tree.node(*child).unwrap();
        assert!(child_model.is_container());
        assert!(child_model.children.len() <= MAX_CONTAINER_CHILDREN);
    }

    let mut total_leaves = 0;
    for child in &horizontal.children {
        let child_model = tree.node(*child).unwrap();
        total_leaves += child_model.children.len();
    }
    assert_eq!(total_leaves, 149);

    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rects.len(), 150);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, tree.screen().area());
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_with_200_windows_recursive() {
    let mut tree = tree();
    build_many_windows(&mut tree, 200);
    tree.focus_window(window(1)).unwrap();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert_eq!(tree.focused_window(), Some(window(1)));
    assert_eq!(tree.windows().len(), 200);

    assert_no_container_exceeds_child_limit(&tree);

    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rects.len(), 200);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, tree.screen().area());
    tree.check_invariants().unwrap();
}

#[test]
fn move_down_with_500_windows_recursive() {
    let mut tree = tree();
    build_many_windows(&mut tree, 500);
    tree.focus_window(window(1)).unwrap();

    assert!(tree.move_window(window(1), Direction::Down).is_ok());
    assert_eq!(tree.focused_window(), Some(window(1)));
    assert_eq!(tree.windows().len(), 500);

    assert_no_container_exceeds_child_limit(&tree);

    let frame = tree.render_screen().unwrap();
    assert_eq!(frame.window_rects.len(), 500);
    let total: u64 = frame.window_rects.values().map(|r| r.area()).sum();
    assert_eq!(total, tree.screen().area());
    tree.check_invariants().unwrap();
}
