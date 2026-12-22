//! Display settings for a Floaters session.
//!
//! A standalone window in the spirit of the Windows XP and Vista display control panels: the
//! monitors drawn as numbered rectangles to arrange, the selected monitor's resolution, refresh
//! rate, scale, orientation and colour options below, and OK, Cancel and Apply. Nothing changes
//! before Apply or OK, which send every staged setting to the compositor as one
//! `config.apply` over its private IPC socket.
//!
//! - [`layout`]: arrangement rules (no overlap, 64 px shared edges, the primary at the origin).
//! - [`model`]: applied and staged settings of every output, and the patch Apply sends.
//! - [`ipc`]: the compositor connection on a worker thread.
//! - [`apply`]: what OK, Cancel and Apply do while a change is on its way.
//! - [`app`]: the window.
pub mod app;
pub mod appearance;
pub mod apply;
pub mod arrangement;
pub mod dropdown;
pub mod ipc;
pub mod layout;
pub mod model;
