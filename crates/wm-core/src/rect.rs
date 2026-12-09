//! Geometry primitives: rectangles, orientations, directions, and the pure
//! split-rect computation.

/// A screen rectangle. `x`/`y` are signed (X11 coordinates), width/height
/// unsigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// Create a new rectangle.
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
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
}

/// How a split container divides its area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
}
