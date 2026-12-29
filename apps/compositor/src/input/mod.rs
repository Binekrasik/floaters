//! Input dispatch and interactive geometry run on the protocol owner, without frame timers.
pub(crate) mod actions;
pub(crate) mod batch;
mod corners;
mod devices;
mod dialogs;
mod geometry;
mod interaction;
mod keyboard;
pub(crate) mod keyboard_layouts;
mod pointer;
pub(crate) mod pointer_constraints;
pub(crate) mod stylus;
pub(crate) mod swipe;
mod targets;
#[cfg(test)]
mod tests;
pub(crate) mod touch;

pub(crate) use geometry::{interaction_geometry, restored_drag_geometry, rounded_i32};
pub(crate) use interaction::Interaction;
pub(crate) use pointer::TitleBarClick;
pub(crate) use targets::{SurfaceTarget, resize_edge};
