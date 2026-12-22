//! Wayland protocol handlers that keep their own state beside [`State`](crate::state::State).
pub(crate) mod commit_timing;
pub(crate) mod fifo;
pub(crate) mod layers;
pub(crate) mod shell_surface;
pub(crate) mod surface_scale;
pub(crate) mod tearing;
pub(crate) mod toplevel_drag;
pub(crate) mod toplevel_icon;
pub(crate) mod xdg_output;
