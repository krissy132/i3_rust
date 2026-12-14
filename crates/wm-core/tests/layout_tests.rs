//! Integration tests for the window tree and split layout engine.

use i3neu_wm_core::{CoreError, Direction, Orientation, Rect, Tree, WindowId};
use proptest::prelude::*;

const SCREEN: Rect = Rect {
    x: 0,
    y: 0,
    width: 1920,
    height: 1080,
};

fn w(n: u32) -> WindowId {
    WindowId(n)
}

fn tree() -> Tree {
    Tree::with_screen(SCREEN)
}

fn check_tree(t: &Tree) -> Result<(), CoreError> {
    t.check_invariants()
}

// ---------------------------------------------------------------------------
// Basic insertion
// ---------------------------------------------------------------------------

#[test]
fn empty_tree_has_nothing() {
    let t = tree();
    assert!(t.is_empty());
    assert_eq!(t.windows(), Vec::new());
    assert_eq!(t.focused_window(), None);
    check_tree(&t).unwrap();
}

#[test]
fn first_window_becomes_root() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    assert_eq!(t.windows(), vec![w(1)]);
    assert_eq!(t.focused_window(), Some(w(1)));
    // Single window covers the whole screen.
    assert_eq!(t.rect_of(w(1)).unwrap(), SCREEN);
    check_tree(&t).unwrap();
}

#[test]
fn set_screen_rescales_layout_without_changing_structure() {
    let mut t = Tree::with_screen(Rect::new(0, 0, 1000, 800));
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(0, 0, 500, 800));

    // Resolution change: structure and focus are preserved, rects rescale.
    let focused_before = t.focused_window();
    t.set_screen(Rect::new(0, 0, 1920, 1080));
    assert_eq!(t.screen(), Rect::new(0, 0, 1920, 1080));
    assert_eq!(t.focused_window(), focused_before);
    assert_eq!(t.windows(), vec![w(1), w(2)]);
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(0, 0, 960, 1080));
    assert_eq!(t.rect_of(w(2)).unwrap(), Rect::new(960, 0, 960, 1080));
    check_tree(&t).unwrap();
}

#[test]
fn second_window_splits_focused() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();

    assert_eq!(t.windows(), vec![w(1), w(2)]);
    // Focused window keeps the first slot.
    assert_eq!(t.focused_window(), Some(w(2)));

    let r1 = t.rect_of(w(1)).unwrap();
    let r2 = t.rect_of(w(2)).unwrap();
    assert_eq!(r1, Rect::new(0, 0, 960, 1080));
    assert_eq!(r2, Rect::new(960, 0, 960, 1080));
    check_tree(&t).unwrap();
}

#[test]
fn vertical_split_stacks_top_bottom() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Vertical).unwrap();

    let r1 = t.rect_of(w(1)).unwrap();
    let r2 = t.rect_of(w(2)).unwrap();
    assert_eq!(r1, Rect::new(0, 0, 1920, 540));
    assert_eq!(r2, Rect::new(0, 540, 1920, 540));
    check_tree(&t).unwrap();
}

#[test]
fn nested_splits_tile_the_screen_exactly() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap(); // right of 1
    t.insert_window(w(3), Orientation::Vertical).unwrap(); // right of 1, split vertically
    t.insert_window(w(4), Orientation::Horizontal).unwrap();

    let rects: Vec<Rect> = t
        .windows()
        .into_iter()
        .map(|win| t.rect_of(win).unwrap())
        .collect();

    // Total area must equal the screen area exactly: no gaps, no overlaps.
    let total_area: u64 = rects.iter().map(|r| r.area()).sum();
    assert_eq!(total_area, SCREEN.area());

    // Every window is inside the screen.
    for r in &rects {
        assert!(r.x >= SCREEN.x);
        assert!(r.y >= SCREEN.y);
        assert!(r.x + r.width as i32 <= SCREEN.x + SCREEN.width as i32);
        assert!(r.y + r.height as i32 <= SCREEN.y + SCREEN.height as i32);
    }
    check_tree(&t).unwrap();
}

#[test]
fn duplicate_window_is_rejected() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    let err = t.insert_window(w(1), Orientation::Horizontal).unwrap_err();
    assert!(matches!(err, CoreError::DuplicateWindow(WindowId(1))));
    check_tree(&t).unwrap();
}

#[test]
fn failed_insert_leaves_the_tree_unchanged() {
    // Two horizontal panes leave only one pixel of height. A vertical split
    // cannot fit a third pane, so insertion must fail without allocating an
    // unreachable leaf or changing focus, structure, or geometry.
    let mut t = Tree::with_screen(Rect::new(0, 0, 2, 1));
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();

    let nodes_before = t.node_count();
    let windows_before = t.windows();
    let rects_before = t.rects();
    let focus_before = t.focused_window();

    let err = t.insert_window(w(3), Orientation::Vertical).unwrap_err();
    assert!(matches!(err, CoreError::ScreenFull));

    assert_eq!(t.node_count(), nodes_before);
    assert_eq!(t.windows(), windows_before);
    assert_eq!(t.rects(), rects_before);
    assert_eq!(t.focused_window(), focus_before);
    check_tree(&t).unwrap();
}

// ---------------------------------------------------------------------------
// Focus
// ---------------------------------------------------------------------------

#[test]
fn focus_window_must_exist() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    assert!(matches!(
        t.focus_window(w(42)),
        Err(CoreError::WindowNotFound(_))
    ));
}

#[test]
fn focus_direction_moves_to_nearest_neighbor() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    t.focus_window(w(1)).unwrap();

    t.focus_direction(Direction::Right).unwrap();
    assert_eq!(t.focused_window(), Some(w(2)));
    t.focus_direction(Direction::Left).unwrap();
    assert_eq!(t.focused_window(), Some(w(1)));

    t.focus_direction(Direction::Down).unwrap_err(); // no window below
    check_tree(&t).unwrap();
}

#[test]
fn focus_direction_picks_nearest_in_a_row() {
    // 1 | 2 | 3 | 4 in a row; from 1, Right must pick 2 (nearest), not 3 or 4.
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    t.insert_window(w(3), Orientation::Horizontal).unwrap();
    t.insert_window(w(4), Orientation::Horizontal).unwrap();

    t.focus_window(w(1)).unwrap();
    t.focus_direction(Direction::Right).unwrap();
    assert_eq!(t.focused_window(), Some(w(2)));
    t.focus_direction(Direction::Right).unwrap();
    assert_eq!(t.focused_window(), Some(w(3)));
    check_tree(&t).unwrap();
}

// ---------------------------------------------------------------------------
// Closing
// ---------------------------------------------------------------------------

#[test]
fn close_last_window_empties_tree() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.close(w(1)).unwrap();
    assert!(t.is_empty());
    assert_eq!(t.focused_window(), None);
    check_tree(&t).unwrap();
}

#[test]
fn close_unknown_window_errors() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    assert!(matches!(t.close(w(99)), Err(CoreError::WindowNotFound(_))));
}

#[test]
fn close_split_collapses_and_focuses_remaining() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    t.insert_window(w(3), Orientation::Horizontal).unwrap(); // right of 2

    t.close(w(2)).unwrap();
    // 1 | 3 remain, tiled over the full screen.
    assert_eq!(t.windows(), vec![w(1), w(3)]);
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(0, 0, 960, 1080));
    assert_eq!(t.rect_of(w(3)).unwrap(), Rect::new(960, 0, 960, 1080));
    check_tree(&t).unwrap();
}

#[test]
fn close_subtree_adopts_whole_subtree() {
    //      root
    //   1 |  split(2 | split(3 | 4))
    // Closing 2 removes split(2|3) but keeps 3 and 4 in the collapsed
    // structure: result is 1 | 3 | 4 tiled exactly.
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    t.insert_window(w(3), Orientation::Horizontal).unwrap();
    t.insert_window(w(4), Orientation::Horizontal).unwrap();

    t.close(w(2)).unwrap();
    let rects: Vec<Rect> = t
        .windows()
        .into_iter()
        .map(|win| t.rect_of(win).unwrap())
        .collect();
    assert_eq!(rects.iter().map(|r| r.area()).sum::<u64>(), SCREEN.area());
    assert_eq!(t.windows().len(), 3);
    check_tree(&t).unwrap();
}

#[test]
fn closing_many_in_random_order_keeps_tree_valid() {
    let mut t = tree();
    for i in 1..=8 {
        t.insert_window(w(i), Orientation::Horizontal).unwrap();
    }
    // Close in a non-trivial order.
    for i in [5, 1, 7, 3, 8, 2, 6, 4] {
        t.close(w(i)).unwrap();
        check_tree(&t).unwrap();
    }
    assert!(t.is_empty());
}

// ---------------------------------------------------------------------------
// Moving windows
// ---------------------------------------------------------------------------

#[test]
fn move_window_swaps_positions() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();

    let before1 = t.rect_of(w(1)).unwrap();
    let before2 = t.rect_of(w(2)).unwrap();

    t.move_window(w(1), Direction::Right).unwrap();

    // Window 1 is now where 2 was and vice versa.
    assert_eq!(t.rect_of(w(1)).unwrap(), before2);
    assert_eq!(t.rect_of(w(2)).unwrap(), before1);
    assert_eq!(t.focused_window(), Some(w(1)));
    check_tree(&t).unwrap();
}

#[test]
fn move_without_target_errors() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    assert!(matches!(
        t.move_window(w(1), Direction::Right),
        Err(CoreError::NoFocusTarget(_))
    ));
}

#[test]
fn move_window_vertical_swap() {
    // Two windows stacked vertically (top/bottom)
    let mut t = tree();
    t.insert_window(w(1), Orientation::Vertical).unwrap();
    t.insert_window(w(2), Orientation::Vertical).unwrap();

    let before1 = t.rect_of(w(1)).unwrap();
    let before2 = t.rect_of(w(2)).unwrap();

    t.move_window(w(1), Direction::Down).unwrap();

    // Window 1 is now where 2 was and vice versa.
    assert_eq!(t.rect_of(w(1)).unwrap(), before2);
    assert_eq!(t.rect_of(w(2)).unwrap(), before1);
    assert_eq!(t.focused_window(), Some(w(1)));
    check_tree(&t).unwrap();
}

#[test]
fn move_window_up_swap() {
    // Two windows stacked vertically (top/bottom)
    let mut t = tree();
    t.insert_window(w(1), Orientation::Vertical).unwrap();
    t.insert_window(w(2), Orientation::Vertical).unwrap();

    let before1 = t.rect_of(w(1)).unwrap();
    let before2 = t.rect_of(w(2)).unwrap();

    t.focus_window(w(2)).unwrap();
    t.move_window(w(2), Direction::Up).unwrap();

    // Window 2 is now where 1 was and vice versa.
    assert_eq!(t.rect_of(w(2)).unwrap(), before1);
    assert_eq!(t.rect_of(w(1)).unwrap(), before2);
    assert_eq!(t.focused_window(), Some(w(2)));
    check_tree(&t).unwrap();
}

#[test]
fn move_window_nested_mixed_layout() {
    // Create a nested layout: horizontal split, then vertical split on right side
    // Layout:
    //   1 | 2
    //       ---
    //       3
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap(); // 1 fills screen
    t.insert_window(w(2), Orientation::Horizontal).unwrap(); // 1 | 2
    t.insert_window(w(3), Orientation::Vertical).unwrap(); // 1 | 2/3 (vertical stack on right)

    // Initial layout:
    // 1: left half (0, 0, 960, 1080)
    // 2: top right (960, 0, 960, 540)
    // 3: bottom right (960, 540, 960, 540)

    // Focus window 2 (top right) and move it Down -> should swap with 3
    t.focus_window(w(2)).unwrap();
    t.move_window(w(2), Direction::Down).unwrap();

    // After move: 2 and 3 swapped vertically
    assert_eq!(t.rect_of(w(2)).unwrap(), Rect::new(960, 540, 960, 540));
    assert_eq!(t.rect_of(w(3)).unwrap(), Rect::new(960, 0, 960, 540));
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(0, 0, 960, 1080)); // unchanged
    assert_eq!(t.focused_window(), Some(w(2)));
    check_tree(&t).unwrap();
}

#[test]
fn move_window_four_window_grid() {
    // Create a 2x2 grid layout:
    // 1 | 2
    // ---+---
    // 3 | 4
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap(); // 1
    t.insert_window(w(2), Orientation::Horizontal).unwrap(); // 1 | 2
    t.focus_window(w(1)).unwrap();
    t.insert_window(w(3), Orientation::Vertical).unwrap(); // 1/3 | 2
    t.focus_window(w(2)).unwrap();
    t.insert_window(w(4), Orientation::Vertical).unwrap(); // 1/3 | 2/4

    // Layout:
    // 1: top-left (0, 0, 960, 540)
    // 3: bottom-left (0, 540, 960, 540)
    // 2: top-right (960, 0, 960, 540)
    // 4: bottom-right (960, 540, 960, 540)

    // Move window 1 Right -> should swap with 2
    t.focus_window(w(1)).unwrap();
    t.move_window(w(1), Direction::Right).unwrap();
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(960, 0, 960, 540));
    assert_eq!(t.rect_of(w(2)).unwrap(), Rect::new(0, 0, 960, 540));
    assert_eq!(t.focused_window(), Some(w(1)));
    check_tree(&t).unwrap();

    // Move window 1 Down -> should swap with 3 (now at top-left)
    t.focus_window(w(1)).unwrap(); // w(1) is now at top-right
    // Actually w(1) is at top-right, so Down should go to 4 (bottom-right)
    t.move_window(w(1), Direction::Down).unwrap();
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(960, 540, 960, 540));
    assert_eq!(t.rect_of(w(4)).unwrap(), Rect::new(960, 0, 960, 540));
    assert_eq!(t.focused_window(), Some(w(1)));
    check_tree(&t).unwrap();

    // Move window 1 Left -> should swap with 3 (bottom-left)
    t.focus_window(w(1)).unwrap(); // w(1) is at bottom-right
    t.move_window(w(1), Direction::Left).unwrap();
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(0, 540, 960, 540));
    assert_eq!(t.rect_of(w(3)).unwrap(), Rect::new(960, 540, 960, 540));
    assert_eq!(t.focused_window(), Some(w(1)));
    check_tree(&t).unwrap();

    // Move window 1 Up -> should swap with 2 (top-left)
    t.focus_window(w(1)).unwrap(); // w(1) is at bottom-left
    t.move_window(w(1), Direction::Up).unwrap();
    assert_eq!(t.rect_of(w(1)).unwrap(), Rect::new(0, 0, 960, 540));
    assert_eq!(t.rect_of(w(2)).unwrap(), Rect::new(0, 540, 960, 540));
    assert_eq!(t.focused_window(), Some(w(1)));
    check_tree(&t).unwrap();
}

// ---------------------------------------------------------------------------
// Resizing
// ---------------------------------------------------------------------------

#[test]
fn resize_grow_enlarges_focused_side() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    t.focus_window(w(1)).unwrap(); // focus the left window

    t.resize(Direction::Right, 0.1).unwrap();
    let w1 = t.rect_of(w(1)).unwrap().width;
    assert!(
        w1 > 960,
        "focused left window must grow rightward, got {w1}"
    );

    // Shrinking back must shrink it again.
    for _ in 0..20 {
        t.resize(Direction::Left, 0.1).unwrap();
    }
    let w1 = t.rect_of(w(1)).unwrap().width;
    assert!(w1 < 960, "focused left window must shrink, got {w1}");
    check_tree(&t).unwrap();
}

#[test]
fn resize_is_clamped() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    t.insert_window(w(2), Orientation::Horizontal).unwrap();
    t.focus_window(w(1)).unwrap();

    for _ in 0..50 {
        t.resize(Direction::Right, 0.1).unwrap();
    }
    let r1 = t.rect_of(w(1)).unwrap();
    let r2 = t.rect_of(w(2)).unwrap();
    // The focused (first) side grew to the 95 % clamp, the other shrank.
    assert!(r1.width > r2.width);
    assert!(r1.width <= (SCREEN.width as f64 * 0.95) as u32 + 1);
    check_tree(&t).unwrap();
}

#[test]
fn resize_without_split_errors() {
    let mut t = tree();
    t.insert_window(w(1), Orientation::Horizontal).unwrap();
    assert!(matches!(
        t.resize(Direction::Right, 0.05),
        Err(CoreError::CannotResize)
    ));
}

// ---------------------------------------------------------------------------
// Degenerate geometry
// ---------------------------------------------------------------------------

#[test]
fn chained_inserts_never_produce_zero_sized_windows() {
    // i3-style chain: every new window splits the focused one (focus follows
    // the newest window), so the leaves shrink fast. On a 1280x1024 screen a
    // naive "always split the focused leaf" strategy produces 0-pixel windows
    // around the 23rd insert. Splits must happen where there is room instead.
    let mut t = Tree::with_screen(Rect::new(0, 0, 1280, 1024));
    for i in 0..30u32 {
        let orientation = if i % 2 == 0 {
            Orientation::Vertical
        } else {
            Orientation::Horizontal
        };
        t.insert_window(w(i + 1), orientation).unwrap();
        for (_, r) in t.rects() {
            assert!(
                !r.is_degenerate(),
                "zero-sized window rect after inserting window {}",
                i + 1
            );
        }
        check_tree(&t).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Property tests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    Insert { orientation: Orientation },
    Close { window: u32 },
    Focus { window: u32 },
    Move { window: u32, direction: Direction },
    Resize { direction: Direction },
}

fn any_orientation() -> impl Strategy<Value = Orientation> {
    prop::sample::select(vec![Orientation::Horizontal, Orientation::Vertical])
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
        any_orientation().prop_map(|o| Op::Insert { orientation: o }),
        (1..12u32).prop_map(|window| Op::Close { window }),
        (1..12u32).prop_map(|window| Op::Focus { window }),
        (1..12u32, any_direction()).prop_map(|(window, d)| Op::Move {
            window,
            direction: d
        }),
        any_direction().prop_map(|d| Op::Resize { direction: d }),
    ]
}

proptest! {
    /// A random sequence of operations must always keep the tree valid:
    /// invariants hold after every single op, the set of managed windows
    /// matches inserts-minus-closes, and all rects tile the screen exactly.
    #[test]
    fn random_ops_keep_tree_valid(ops in prop::collection::vec(any_op(), 1..60)) {
        let mut t = tree();
        let mut managed: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut next_id = 1u32;

        for op in ops {
            match op {
                Op::Insert { orientation } => {
                    // Insert always uses fresh ids; the op pool's window
                    // numbers are only meaningful for Close/Focus/Move.
                    let win = w(next_id);
                    managed.insert(next_id);
                    next_id += 1;
                    let _ = t.insert_window(win, orientation);
                }
                Op::Close { window } => {
                    let win = w(window);
                    if managed.remove(&window) {
                        let _ = t.close(win);
                    }
                }
                Op::Focus { window } => {
                    let _ = t.focus_window(w(window));
                }
                Op::Move { window, direction } => {
                    let _ = t.move_window(w(window), direction);
                }
                Op::Resize { direction } => {
                    let _ = t.resize(direction, 0.05);
                }
            }

            // Invariants after every op.
            let inv = t.check_invariants();
            prop_assert!(inv.is_ok(), "invariants violated after op: {inv:?}");

            let expected: std::collections::BTreeSet<u32> = managed.clone();
            let actual: std::collections::BTreeSet<u32> =
                t.windows().iter().map(|WindowId(n)| *n).collect();
            prop_assert_eq!(expected, actual, "managed windows must match inserts-minus-closes");

            // Layout must tile the screen exactly (no gaps, no overlaps).
            if !t.is_empty() {
                let total: u64 = t.rects().iter().map(|(_, r)| r.area()).sum();
                prop_assert_eq!(total, SCREEN.area(), "layout must tile the screen");
            }

            // No window may receive a zero-sized rect (invisible windows).
            prop_assert!(
                t.rects().iter().all(|(_, r)| !r.is_degenerate()),
                "zero-sized window rect after op"
            );
        }
    }

    /// Closing every window one by one always ends in the empty tree, no
    /// matter the insertion order or orientation pattern.
    #[test]
    fn close_all_empties_tree(
        orientations in prop::collection::vec(any_orientation(), 1..16)
    ) {
        let mut t = tree();
        let mut ids = Vec::new();
        for (i, o) in orientations.into_iter().enumerate() {
            let id = i as u32 + 1;
            ids.push(w(id));
            t.insert_window(w(id), o).unwrap();
            t.check_invariants().unwrap();
        }
        for id in ids {
            t.close(id).unwrap();
            t.check_invariants().unwrap();
        }
        assert!(t.is_empty());
    }

    /// split_rect always tiles the parent exactly for any size/percent.
    #[test]
    fn split_rect_tiles_parent(
        width in 2u32..2000,
        height in 2u32..2000,
        percent in 0.0f64..1.0,
        orientation in any_orientation(),
    ) {
        let parent = Rect::new(0, 0, width, height);
        let (a, b) = i3neu_wm_core::split_rect(parent, orientation, percent);
        let sum = if orientation == Orientation::Horizontal {
            (a.width as u64) + (b.width as u64)
        } else {
            (a.height as u64) + (b.height as u64)
        };
        let expected = if orientation == Orientation::Horizontal {
            width as u64
        } else {
            height as u64
        };
        prop_assert_eq!(sum, expected);
        prop_assert!(!a.is_degenerate());
        prop_assert!(!b.is_degenerate());
    }
}
