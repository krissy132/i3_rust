//! Pure layout calculation for n-ary container trees.
//!
//! This module is the boundary between the structural tree and a display
//! server. It turns percentages plus layout metrics into pixel rectangles,
//! decoration rectangles and a stacking order. It performs no I/O and knows
//! nothing about X11 or Win32.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::model::{Layout, NodeId, WindowId};
use crate::rect::{Direction, Rect, split_first_extent};

/// Pixel metrics used while turning a tree into a frame.
///
/// All values are measured in pixels. They are deliberately backend-neutral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutMetrics {
    /// Space reserved around the root layout.
    pub outer_gap: u32,
    /// Space between adjacent children of a split container.
    pub inner_gap: u32,
    /// Border drawn around each client window.
    pub frame_width: u32,
    /// Thickness of the title strip used by stacked and tabbed layouts.
    pub title_bar_size: u32,
}

impl LayoutMetrics {
    /// Metrics without gaps, frames or title bars.
    pub const NONE: Self = Self {
        outer_gap: 0,
        inner_gap: 0,
        frame_width: 0,
        title_bar_size: 0,
    };
}

/// A decoration rectangle belonging to one child of an overlay container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoration {
    /// Rectangle occupied by the decoration.
    pub rect: Rect,
    /// Whether this child is the focused child of its parent.
    pub focused: bool,
}

/// The calculated result of laying out one tree.
///
/// Rectangles are products of this calculation; they are never stored in the
/// structural tree itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LayoutFrame {
    /// Allocated area for every node, including containers and leaves.
    pub node_rects: BTreeMap<NodeId, Rect>,
    /// Client area for every leaf window.
    pub window_rects: BTreeMap<WindowId, Rect>,
    /// Title-bar decorations for stacked and tabbed containers.
    pub decorations: BTreeMap<NodeId, Decoration>,
    /// Client stacking order, from bottom to top.
    pub stacking_order: Vec<WindowId>,
}

impl LayoutFrame {
    /// The rectangle allocated to a node.
    pub fn node_rect(&self, node: NodeId) -> Option<Rect> {
        self.node_rects.get(&node).copied()
    }

    /// The client rectangle of a window.
    pub fn window_rect(&self, window: WindowId) -> Option<Rect> {
        self.window_rects.get(&window).copied()
    }

    /// Whether the window is the topmost client in the frame.
    pub fn is_topmost(&self, window: WindowId) -> bool {
        self.stacking_order.last() == Some(&window)
    }
}

/// Why a layout could not be calculated.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutError {
    /// The requested root does not exist.
    #[error("layout root node {0} does not exist")]
    NodeNotFound(NodeId),
    /// The tree contains an invalid reference or cycle.
    #[error("cannot lay out an inconsistent tree")]
    InvalidTree,
    /// The requested decorations do not fit into the available area.
    #[error("layout area is too small for the requested gaps, frames and title bars")]
    AreaTooSmall,
}

/// Calculate the frame for `root` inside `area`.
///
/// `root` may be any node, not only the tree root. This makes the calculator
/// reusable for previews and for calculating one subtree independently.
pub fn calculate_layout(
    tree: &crate::container::ContainerTree,
    root: NodeId,
    area: Rect,
    metrics: LayoutMetrics,
) -> Result<LayoutFrame, LayoutError> {
    if tree.node(root).is_none() {
        return Err(LayoutError::NodeNotFound(root));
    }

    let mut frame = LayoutFrame::default();
    render_node(tree, root, area, metrics, true, &mut frame)?;
    frame.stacking_order = stacking_order(tree, root);
    Ok(frame)
}

fn render_node(
    tree: &crate::container::ContainerTree,
    node: NodeId,
    area: Rect,
    metrics: LayoutMetrics,
    root: bool,
    frame: &mut LayoutFrame,
) -> Result<(), LayoutError> {
    let Some(model) = tree.node(node) else {
        return Err(LayoutError::NodeNotFound(node));
    };
    frame.node_rects.insert(node, area);

    if model.is_leaf() {
        let content = if root {
            inset(area, metrics.outer_gap)?
        } else {
            area
        };
        let Some(window) = model.client else {
            return Err(LayoutError::InvalidTree);
        };
        frame
            .window_rects
            .insert(window, inset(content, metrics.frame_width)?);
        return Ok(());
    }

    let children = model.children.clone();
    let layout = model.layout;
    let content = if root {
        inset(area, metrics.outer_gap)?
    } else {
        area
    };

    match layout {
        Layout::SplitHorizontal | Layout::SplitVertical => {
            let slots = split_slots(tree, &children, content, layout, metrics.inner_gap)?;
            for (child, slot) in children.into_iter().zip(slots) {
                render_node(tree, child, slot, metrics, false, frame)?;
            }
        }
        Layout::Stacked | Layout::Tabbed => {
            let (client_area, strip) = overlay_areas(content, layout, metrics.title_bar_size)?;
            let decorations =
                title_bar_rects(strip, &children, tree, layout, metrics.title_bar_size)?;
            for child in &children {
                frame.decorations.insert(
                    *child,
                    Decoration {
                        rect: decorations[child],
                        focused: tree.focused_child(*child).is_some(),
                    },
                );
            }
            for child in children {
                render_node(tree, child, client_area, metrics, false, frame)?;
            }
        }
    }
    Ok(())
}

fn split_slots(
    tree: &crate::container::ContainerTree,
    children: &[NodeId],
    area: Rect,
    layout: Layout,
    inner_gap: u32,
) -> Result<Vec<Rect>, LayoutError> {
    if children.is_empty() {
        return Ok(Vec::new());
    }
    let orientation = layout.orientation().ok_or(LayoutError::InvalidTree)?;
    let count = children.len() as u32;
    let total = area.extent(orientation);
    let gaps = inner_gap.saturating_mul(count.saturating_sub(1));
    let available = total.saturating_sub(gaps);
    if available < count {
        return Err(LayoutError::AreaTooSmall);
    }

    let weights: Vec<f64> = children
        .iter()
        .map(|child| {
            tree.node(*child)
                .map(|node| node.percent)
                .ok_or(LayoutError::InvalidTree)
        })
        .collect::<Result<_, _>>()?;
    let weight_sum: f64 = weights.iter().sum();
    if !weight_sum.is_finite() || weight_sum <= 0.0 {
        return Err(LayoutError::InvalidTree);
    }

    let extents = if children.len() == 2 {
        // Preserve the legacy binary split rounding exactly. This is also
        // what makes a v1 -> v2 snapshot migration pixel-identical.
        let first = split_first_extent(available, weights[0] / weight_sum);
        vec![first, available - first]
    } else {
        allocate_extents(available, &weights, weight_sum)
    };
    let mut slots = Vec::with_capacity(children.len());
    let mut offset = 0u32;
    for (index, extent) in extents.into_iter().enumerate() {
        let slot = match orientation {
            crate::rect::Orientation::Horizontal => Rect::new(
                area.x.saturating_add(offset as i32),
                area.y,
                extent,
                area.height,
            ),
            crate::rect::Orientation::Vertical => Rect::new(
                area.x,
                area.y.saturating_add(offset as i32),
                area.width,
                extent,
            ),
        };
        slots.push(slot);
        offset = offset.saturating_add(extent);
        if index + 1 < children.len() {
            offset = offset.saturating_add(inner_gap);
        }
    }
    Ok(slots)
}

/// Allocate an integer extent to every weight while preserving the total.
///
/// Every child receives one pixel first. The remaining pixels are distributed
/// proportionally, using the largest-remainder method for deterministic
/// rounding. The caller has already checked that one pixel per child fits.
fn allocate_extents(total: u32, weights: &[f64], weight_sum: f64) -> Vec<u32> {
    if weights.is_empty() {
        return Vec::new();
    }
    let count = weights.len() as u32;
    debug_assert!(total >= count);
    let remaining = total.saturating_sub(count);
    let exact: Vec<f64> = weights
        .iter()
        .map(|weight| remaining as f64 * *weight / weight_sum)
        .collect();
    let mut result: Vec<u32> = exact.iter().map(|value| value.floor() as u32 + 1).collect();
    let mut leftover = total.saturating_sub(result.iter().sum::<u32>());

    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by(|left, right| {
        let left_fraction = exact[*left] - exact[*left].floor();
        let right_fraction = exact[*right] - exact[*right].floor();
        right_fraction
            .total_cmp(&left_fraction)
            .then_with(|| left.cmp(right))
    });
    for index in order {
        if leftover == 0 {
            break;
        }
        result[index] += 1;
        leftover -= 1;
    }
    result
}

fn overlay_areas(
    area: Rect,
    layout: Layout,
    title_bar_size: u32,
) -> Result<(Rect, Rect), LayoutError> {
    match layout {
        Layout::Stacked => {
            if title_bar_size > area.width {
                return Err(LayoutError::AreaTooSmall);
            }
            let strip = Rect::new(area.x, area.y, title_bar_size, area.height);
            let client = Rect::new(
                area.x.saturating_add(title_bar_size as i32),
                area.y,
                area.width.saturating_sub(title_bar_size),
                area.height,
            );
            Ok((client, strip))
        }
        Layout::Tabbed => {
            if title_bar_size > area.height {
                return Err(LayoutError::AreaTooSmall);
            }
            let strip = Rect::new(area.x, area.y, area.width, title_bar_size);
            let client = Rect::new(
                area.x,
                area.y.saturating_add(title_bar_size as i32),
                area.width,
                area.height.saturating_sub(title_bar_size),
            );
            Ok((client, strip))
        }
        Layout::SplitHorizontal | Layout::SplitVertical => Err(LayoutError::InvalidTree),
    }
}

fn title_bar_rects(
    strip: Rect,
    children: &[NodeId],
    tree: &crate::container::ContainerTree,
    layout: Layout,
    title_bar_size: u32,
) -> Result<BTreeMap<NodeId, Rect>, LayoutError> {
    if children.is_empty() {
        return Ok(BTreeMap::new());
    }
    let total = match layout {
        Layout::Stacked => strip.height,
        Layout::Tabbed => strip.width,
        Layout::SplitHorizontal | Layout::SplitVertical => return Err(LayoutError::InvalidTree),
    };
    if total < children.len() as u32 {
        return Err(LayoutError::AreaTooSmall);
    }
    let weights: Vec<f64> = children
        .iter()
        .map(|child| {
            tree.node(*child)
                .map(|node| node.percent)
                .ok_or(LayoutError::InvalidTree)
        })
        .collect::<Result<_, _>>()?;
    let weight_sum: f64 = weights.iter().sum();
    if !weight_sum.is_finite() || weight_sum <= 0.0 {
        return Err(LayoutError::InvalidTree);
    }
    let extents = allocate_extents(total, &weights, weight_sum);

    let mut result = BTreeMap::new();
    let mut offset = 0u32;
    for (child, extent) in children.iter().zip(extents) {
        let rect = match layout {
            Layout::Stacked => Rect::new(
                strip.x,
                strip.y.saturating_add(offset as i32),
                title_bar_size,
                extent,
            ),
            Layout::Tabbed => Rect::new(
                strip.x.saturating_add(offset as i32),
                strip.y,
                extent,
                title_bar_size,
            ),
            Layout::SplitHorizontal | Layout::SplitVertical => unreachable!(),
        };
        result.insert(*child, rect);
        offset = offset.saturating_add(extent);
    }
    Ok(result)
}

fn stacking_order(tree: &crate::container::ContainerTree, node: NodeId) -> Vec<WindowId> {
    let Some(model) = tree.node(node) else {
        return Vec::new();
    };
    if model.is_leaf() {
        return model.client.into_iter().collect();
    }

    let child_stacks: Vec<(NodeId, Vec<WindowId>)> = model
        .children
        .iter()
        .map(|child| (*child, stacking_order(tree, *child)))
        .collect();

    if !model.layout.is_overlay() {
        return child_stacks
            .into_iter()
            .flat_map(|(_, stack)| stack)
            .collect();
    }

    let focused_child = model.focus_order.first().copied();
    let mut result = Vec::new();
    for (child, stack) in &child_stacks {
        if Some(*child) != focused_child {
            result.extend(stack.iter().copied());
        }
    }
    if let Some((_, stack)) = child_stacks
        .iter()
        .find(|(child, _)| Some(*child) == focused_child)
    {
        result.extend(stack.iter().copied());
    }
    result
}

/// Return the direction in which `target` lies relative to `source`.
///
/// This helper is shared by focus and structural movement so both use the
/// same notion of "nearest in that direction".
pub(crate) fn directional_score(source: Rect, target: Rect, direction: Direction) -> Option<i64> {
    let (sx, sy) = source.center();
    let (tx, ty) = target.center();
    let dx = tx - sx;
    let dy = ty - sy;
    let (primary, secondary, in_direction) = match direction {
        Direction::Right => (dx, dy.abs(), dx > 0 && dx > dy.abs()),
        Direction::Left => (-dx, dy.abs(), dx < 0 && (-dx) > dy.abs()),
        Direction::Down => (dy, dx.abs(), dy > 0 && dy > dx.abs()),
        Direction::Up => (-dy, dx.abs(), dy < 0 && (-dy) > dx.abs()),
    };
    in_direction.then_some(primary * 1000 + secondary)
}

fn inset(rect: Rect, amount: u32) -> Result<Rect, LayoutError> {
    let consumed = amount.checked_mul(2).ok_or(LayoutError::AreaTooSmall)?;
    if rect.width <= consumed || rect.height <= consumed {
        return Err(LayoutError::AreaTooSmall);
    }
    Ok(Rect::new(
        rect.x.saturating_add(amount as i32),
        rect.y.saturating_add(amount as i32),
        rect.width - consumed,
        rect.height - consumed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::ContainerTree;
    use crate::rect::Orientation;

    #[test]
    fn extents_always_sum_to_the_available_total() {
        let extents = allocate_extents(101, &[0.333, 0.333, 0.334], 1.0);
        assert_eq!(extents.iter().sum::<u32>(), 101);
        assert!(extents.iter().all(|extent| *extent > 0));
    }

    #[test]
    fn directional_score_rejects_diagonal_targets() {
        let source = Rect::new(0, 0, 10, 10);
        let target = Rect::new(20, 20, 10, 10);
        assert_eq!(directional_score(source, target, Direction::Right), None);
    }

    #[test]
    fn layout_of_a_single_leaf_uses_the_full_area() {
        let mut tree = ContainerTree::with_screen(Rect::new(0, 0, 100, 50));
        let window = tree
            .open_window(WindowId(1), Orientation::Horizontal)
            .unwrap();
        let frame = calculate_layout(&tree, window, tree.screen(), LayoutMetrics::NONE).unwrap();
        assert_eq!(frame.window_rect(WindowId(1)), Some(tree.screen()));
    }
}
