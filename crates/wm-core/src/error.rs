//! The error type shared by the public container/session-facing API.
//!
//! `CoreError` predates the n-ary container tree; it is kept as the stable
//! error surface that the session layer and the WM speak. The conversion
//! from [`crate::container::ContainerError`] maps every container failure
//! onto the closest semantic variant so upstream code keeps working.

use thiserror::Error;

use crate::model::WindowId;
use crate::rect::Direction;

/// Errors produced by window-management operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("window {} is not managed by this tree", .0.0)]
    WindowNotFound(WindowId),
    #[error("window {} is already managed", .0.0)]
    DuplicateWindow(WindowId),
    #[error("no window is focused")]
    NoFocus,
    #[error("no focus target in direction {0:?}")]
    NoFocusTarget(Direction),
    #[error("cannot resize: no split container above the focused window")]
    CannotResize,
    #[error("internal tree inconsistency")]
    InvalidTree,
    #[error("screen area exhausted: no room left for another window")]
    ScreenFull,
}

impl From<crate::container::ContainerError> for CoreError {
    fn from(error: crate::container::ContainerError) -> Self {
        use crate::container::ContainerError as C;
        use crate::layout::LayoutError;

        match error {
            C::NodeNotFound(_) => CoreError::InvalidTree,
            C::WindowNotFound(window) => CoreError::WindowNotFound(window),
            C::DuplicateWindow(window) => CoreError::DuplicateWindow(window),
            C::NoFocus => CoreError::NoFocus,
            C::NoParent | C::ShareTooSmall | C::CannotResize => CoreError::CannotResize,
            C::NotContainer(_) | C::InvalidTree => CoreError::InvalidTree,
            C::TooManyChildren { .. } => CoreError::ScreenFull,
            C::NoTarget(direction) => CoreError::NoFocusTarget(direction),
            C::Layout(LayoutError::AreaTooSmall) => CoreError::ScreenFull,
            C::Layout(_) => CoreError::InvalidTree,
        }
    }
}
