//! Bounded, single-owner desktop policy independent of display protocols and rendering.
//! Window handles carry generations; removed handles cannot address replacement windows.
//! Geometry uses checked signed coordinates and positive dimensions. Focus changes immediately.
//! Unplugged outputs retain windows until an output returns; detached windows are never visible.
//! Every collection is bounded and owned by the event-loop thread; this crate performs no I/O.

/// Maximum number of managed windows, bounding client-driven allocation and work.
pub const MAX_WINDOWS: usize = 4096;
/// Maximum number of outputs.
pub const MAX_OUTPUTS: usize = 32;

/// A desktop operation rejected before changing state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PolicyError {
    /// Coordinates overflow or dimensions are zero.
    #[error("invalid rectangle")]
    InvalidGeometry,
    /// A bounded collection has reached its limit.
    #[error("desktop capacity reached")]
    Capacity,
    /// The supplied output does not exist.
    #[error("unknown output")]
    UnknownOutput,
    /// The supplied window was removed or never existed.
    #[error("stale window handle")]
    UnknownWindow,
    /// A window can't be its own ancestor.
    #[error("window parents form a cycle")]
    ParentCycle,
    /// Minimum or maximum window dimensions are inconsistent or exceed the coordinate range.
    #[error("invalid size constraints")]
    InvalidSizeConstraints,
    /// The operation needs a snapped window.
    #[error("window is not tiled")]
    NotTiled,
}

mod geometry;
mod tiles;
mod windows;
mod workspaces;

pub use geometry::{Rect, ResizeEdge, SizeConstraints};
pub use tiles::TileDrop;
pub use windows::{CASCADE_STEP, OutputId, Placement, Snap, Window, WindowId, WindowManager};
pub use workspaces::{Side, WorkspaceId};
