//! Geometry primitives: rectangles, orientations, directions, and the pure
//! split-rect computation.

use serde::{Deserialize, Serialize};

/// A screen rectangle. `x`/`y` are signed (X11 coordinates), width/height
/// unsigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// Create a new rectangle.
    ///
    /// `const` so full-screen rects can be declared as constants in tests
    /// (e.g. `const FULL: Rect = Rect::new(0, 0, 1280, 720)`).
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Center of the rectangle as integer coordinates (rounded down).
    pub fn center(&self) -> (i64, i64) {
        (
            self.x as i64 + (self.width as i64 / 2),
            self.y as i64 + (self.height as i64 / 2),
        )
    }

    /// Right edge (exclusive) as i64.
    pub fn right_edge(&self) -> i64 {
        self.x as i64 + self.width as i64
    }

    /// Bottom edge (exclusive) as i64.
    pub fn bottom_edge(&self) -> i64 {
        self.y as i64 + self.height as i64
    }

    /// Area in pixels.
    pub fn area(&self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// True if the rectangle is degenerate (zero width or height).
    pub fn is_degenerate(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Extent of the rectangle along the given orientation (width for
    /// `Horizontal`, height for `Vertical`).
    pub fn extent(&self, orientation: Orientation) -> u32 {
        match orientation {
            Orientation::Horizontal => self.width,
            Orientation::Vertical => self.height,
        }
    }
}

/// How a split container divides its area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// Children side by side (left/right).
    Horizontal,
    /// Children stacked (top/bottom).
    Vertical,
}

/// Cardinal direction for focus/move/resize actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Smallest share a split child may receive (5 %).
pub const MIN_PERCENT: f64 = 0.05;

/// Largest share a split child may receive (95 %).
pub const MAX_PERCENT: f64 = 0.95;

/// Split a rectangle into two child rectangles.
///
/// `percent` is the share of the *first* child. The result is clamped so that
/// with a total size of at least 2 px both children get at least 1 px. The
/// function is pure: same inputs always produce the same outputs, and the two
/// children tile the parent rectangle exactly (no gaps, no overlaps).
pub fn split_rect(rect: Rect, orientation: Orientation, percent: f64) -> (Rect, Rect) {
    let percent = percent.clamp(MIN_PERCENT, MAX_PERCENT);
    match orientation {
        Orientation::Horizontal => {
            let total = rect.width;
            let mut first = (total as f64 * percent).round() as u32;
            first = first.clamp(0, total);
            if total >= 2 {
                first = first.clamp(1, total - 1);
            }
            let second = total - first;
            (
                Rect::new(rect.x, rect.y, first, rect.height),
                Rect::new(
                    rect.x.wrapping_add(first as i32),
                    rect.y,
                    second,
                    rect.height,
                ),
            )
        }
        Orientation::Vertical => {
            let total = rect.height;
            let mut first = (total as f64 * percent).round() as u32;
            first = first.clamp(0, total);
            if total >= 2 {
                first = first.clamp(1, total - 1);
            }
            let second = total - first;
            (
                Rect::new(rect.x, rect.y, rect.width, first),
                Rect::new(
                    rect.x,
                    rect.y.wrapping_add(first as i32),
                    rect.width,
                    second,
                ),
            )
        }
    }
}

/// Smallest total extent such that splitting it at `percent` (the share of the
/// first child) gives a first child of at least `m1` and a second child of at
/// least `m2` pixels.
///
/// This is the inverse of [`split_rect`]: it answers "how much room do I need
/// to host a new split without starving the existing children?". Used to decide
/// where a new window may be inserted. Returns a value ≥ `max(m1, m2)`; with a
/// skewed `percent` it can exceed `m1 + m2`.
pub fn min_split_extent(m1: u32, m2: u32, percent: f64) -> u32 {
    let percent = percent.clamp(MIN_PERCENT, MAX_PERCENT);
    // Need round(total * percent) >= m1 and total - round(total * percent) >= m2.
    // The bounds below are *necessary* (never miss a valid total), so the loop
    // starts just below the answer and steps up until the exact checks pass.
    // Both bounds only apply for their minimum >= 2: for minimum <= 1 the
    // clamping of split_rect (first in [1, total-1]) guarantees the result
    // anyway, which can make the true minimum much smaller than the bound.
    let from_first = if m1 >= 2 {
        ((m1 as f64 - 0.5) / percent).ceil().max(0.0) as u32
    } else {
        0
    };
    let from_second = if m2 >= 2 {
        ((m2 as f64 - 0.5) / (1.0 - percent)).ceil().max(0.0) as u32
    } else {
        0
    };
    let mut total = from_first.max(from_second).max(m1.max(m2)).max(2);
    loop {
        let first = split_first_extent(total, percent);
        let second = total - first;
        if first >= m1 && second >= m2 {
            return total;
        }
        total += 1;
    }
}

/// The first child's extent when splitting `total` at `percent` (mirrors the
/// clamping inside [`split_rect`], restricted to one dimension).
pub fn split_first_extent(total: u32, percent: f64) -> u32 {
    let mut first = (total as f64 * percent).round() as u32;
    first = first.clamp(0, total);
    if total >= 2 {
        first = first.clamp(1, total - 1);
    }
    first
}

/// Smallest split percent in `[MIN_PERCENT, MAX_PERCENT]` whose first child is
/// at least `min_first` pixels, or `None` if no such percent exists.
///
/// The second child always ends up with at least one pixel (the clamping in
/// [`split_rect`] guarantees it for `total >= 2`), so this answers "how much of
/// `total` must the first child get to avoid starving it?". Returns `None` when
/// even the maximum percent cannot guarantee `min_first` after clamping.
///
/// The returned value is the analytical infimum `(min_first - 0.5) / total`
/// clamped into the allowed range, bumped by at most one rounding step if float
/// rounding lands just below the boundary.
pub fn min_percent_for_first(total: u32, min_first: u32) -> Option<f64> {
    if total < 2 {
        return None;
    }
    // split_rect clamps the first child to [1, total - 1]: a minimum above
    // that can never be met.
    if min_first > total - 1 {
        return None;
    }
    // The first child is clamped to at least one pixel, so any minimum <= 1 is
    // met by the smallest allowed percent.
    if min_first <= 1 {
        return Some(MIN_PERCENT);
    }
    // round(total * p) >= min_first  <=>  total * p >= min_first - 0.5
    let mut p = ((min_first as f64 - 0.5) / total as f64).max(MIN_PERCENT);
    if p > MAX_PERCENT {
        return None;
    }
    // Guard against the float landing just below the rounding boundary.
    while split_first_extent(total, p) < min_first {
        p += 1.0 / total as f64;
        if p > MAX_PERCENT {
            return None;
        }
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_split_half() {
        let (a, b) = split_rect(Rect::new(0, 0, 100, 50), Orientation::Horizontal, 0.5);
        assert_eq!(a, Rect::new(0, 0, 50, 50));
        assert_eq!(b, Rect::new(50, 0, 50, 50));
    }

    #[test]
    fn vertical_split_half() {
        let (a, b) = split_rect(Rect::new(10, 20, 100, 60), Orientation::Vertical, 0.5);
        assert_eq!(a, Rect::new(10, 20, 100, 30));
        assert_eq!(b, Rect::new(10, 50, 100, 30));
    }

    #[test]
    fn children_tile_parent_exactly() {
        for width in [2u32, 3, 7, 100, 1919, 1920] {
            for percent in [0.05, 0.3, 0.5, 0.77, 0.95] {
                let parent = Rect::new(0, 0, width, 1080);
                let (a, b) = split_rect(parent, Orientation::Horizontal, percent);
                assert_eq!(a.width + b.width, width);
                assert_eq!(a.y, b.y);
                assert_eq!(a.x + a.width as i32, b.x, "no gap/overlap horizontally");
                assert!(!a.is_degenerate());
                assert!(!b.is_degenerate());
            }
        }
    }

    #[test]
    fn percent_is_clamped() {
        let (a, _) = split_rect(Rect::new(0, 0, 100, 100), Orientation::Horizontal, 0.0);
        assert_eq!(a.width, 5); // clamped to MIN_PERCENT
        let (a, _) = split_rect(Rect::new(0, 0, 100, 100), Orientation::Horizontal, 1.0);
        assert_eq!(a.width, 95); // clamped to MAX_PERCENT
    }

    #[test]
    fn center_and_edges() {
        let r = Rect::new(10, 20, 100, 50);
        assert_eq!(r.center(), (60, 45));
        assert_eq!(r.right_edge(), 110);
        assert_eq!(r.bottom_edge(), 70);
        assert_eq!(r.area(), 5000);
    }

    #[test]
    fn extent_follows_orientation() {
        let r = Rect::new(0, 0, 1280, 1024);
        assert_eq!(r.extent(Orientation::Horizontal), 1280);
        assert_eq!(r.extent(Orientation::Vertical), 1024);
    }

    #[test]
    fn min_split_extent_basic() {
        // Two 1 px children need a 2 px total.
        assert_eq!(min_split_extent(1, 1, 0.5), 2);
        // 1 + 5 needs 10: round(10*0.5)=5 >= 1, 10-5=5 >= 5.
        assert_eq!(min_split_extent(1, 5, 0.5), 10);
        // 100 + 1 needs 199: round(199*0.5)=100 >= 100, 99 >= 1.
        assert_eq!(min_split_extent(100, 1, 0.5), 199);
        // Skewed percent: the small side needs room for its own share.
        // 0.05 * t >= 100 -> t = 1991 (round(1891.45) = 1891, second = 100).
        assert_eq!(min_split_extent(1, 100, 0.95), 1991);
    }

    #[test]
    fn min_split_extent_is_minimal_and_sufficient() {
        // For random-ish (m1, m2, percent): the result tiles into >= (m1, m2)
        // and one pixel less does not.
        for m1 in [1u32, 2, 3, 7, 50, 100] {
            for m2 in [1u32, 2, 5, 13, 60] {
                for percent in [0.05, 0.25, 0.5, 0.75, 0.95] {
                    let t = min_split_extent(m1, m2, percent);
                    let first = split_first_extent(t, percent);
                    assert!(first >= m1, "m1={m1} m2={m2} p={percent}");
                    assert!(t - first >= m2, "m1={m1} m2={m2} p={percent}");
                    if t > 2 {
                        let first = split_first_extent(t - 1, percent);
                        assert!(first < m1 || t - 1 - first < m2);
                    }
                }
            }
        }
    }

    #[test]
    fn min_percent_for_first_is_sufficient_and_minimal() {
        for total in 2..=500u32 {
            // The largest first child any percent can produce.
            let max_first = split_first_extent(total, MAX_PERCENT);
            for min_first in 1..=total {
                match min_percent_for_first(total, min_first) {
                    Some(p) => {
                        assert!((MIN_PERCENT..=MAX_PERCENT).contains(&p));
                        // Sufficient: the returned percent really works.
                        assert!(
                            split_first_extent(total, p) >= min_first,
                            "total={total} min_first={min_first} p={p}"
                        );
                        // Minimal: one rounding step below (with slack for the
                        // float guard) must be insufficient, unless that would
                        // fall below MIN_PERCENT.
                        let one_step_below = p - 1.0 / total as f64 - 1e-9;
                        if one_step_below >= MIN_PERCENT {
                            assert!(
                                split_first_extent(total, one_step_below) < min_first,
                                "total={total} min_first={min_first} p={p}"
                            );
                        }
                    }
                    None => {
                        // split_first_extent is non-decreasing in percent, so
                        // failing at MAX_PERCENT proves no percent works.
                        assert!(max_first < min_first);
                    }
                }
            }
        }
    }
}
