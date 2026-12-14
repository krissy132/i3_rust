//! Behavioral tests for the n-ary container tree and pure layout frame.

use i3neu_wm_core::{ContainerTree, Direction, Layout, LayoutMetrics, Orientation, Rect, WindowId};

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
    let _second = tree
        .open_window(window(2), Orientation::Horizontal)
        .unwrap();
    let _third = tree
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
    for child in tree.node(split).unwrap().children.iter() {
        assert!((tree.node(*child).unwrap().percent - 1.0 / 3.0).abs() < 1e-9);
    }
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

    assert_eq!(rects[0].width, 334);
    assert_eq!(rects[1].width, 333);
    assert_eq!(rects[2].width, 333);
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
