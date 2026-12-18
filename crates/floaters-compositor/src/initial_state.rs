//! Maximized and fullscreen requests from toplevels that have no window yet.
//!
//! A client may ask for either before its first buffer: SDL does it right after the initial
//! configure, others before it. [`State::request_initial_state`] keeps the request on the
//! surface and answers it with a configure, so the first buffer already has the final size, and
//! [`State::apply_initial_state`] hands it to the window policy once the window maps.
//!
//! Without such a request the configure leaves the size to the client. Java clients depend on it:
//! a dialog that has just sized itself ignores any other size, and then never draws its first frame.
//!
//! The policy then has no floating size to restore, because the client never had one. Until the
//! client picks it, [`client_sizes_window`] makes the configure leave the size open.
use crate::{protocol::State, scene::TITLE_HEIGHT};
use floaters_core::{OutputId, Placement, Rect, WindowId};
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode, shell::server::xdg_toplevel,
        },
        wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    wayland::{compositor, shell::xdg::ToplevelSurface},
};
use std::cell::Cell;

/// What a toplevel without a window has asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InitialState {
    pub(crate) maximized: bool,
    pub(crate) fullscreen: bool,
    /// The output a fullscreen request named.
    pub(crate) output: Option<OutputId>,
}

#[derive(Default)]
struct Requested(Cell<InitialState>);

/// The floating geometry the policy made up for a window that opened maximized or fullscreen.
#[derive(Default)]
struct UnsizedRestore(Cell<Option<Rect>>);

/// Whether `window` is back at the floating geometry the policy made up for it, so that the
/// client should choose its size.
pub(crate) fn client_sizes_window(surface: &WlSurface, window: &floaters_core::Window) -> bool {
    window.placement() == Placement::Floating
        && compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<UnsizedRestore>()
                .is_some_and(|restore| restore.0.get() == Some(window.geometry()))
        })
}

impl State {
    /// The policy output behind a client's `wl_output`, or `None` for one that is gone.
    pub(crate) fn requested_output(&self, output: &WlOutput) -> Option<OutputId> {
        let output = Output::from_resource(output)?;
        self.layer_outputs()
            .into_iter()
            .find_map(|(id, _, candidate)| (candidate == output).then_some(id))
    }

    /// Changes what a toplevel without a window asks for, and configures it accordingly when it
    /// has had its initial configure. The initial configure carries the state otherwise.
    pub(crate) fn request_initial_state(
        &self,
        surface: &ToplevelSurface,
        change: impl FnOnce(&mut InitialState),
    ) {
        let requested = compositor::with_states(surface.wl_surface(), |states| {
            let cell = &states.data_map.get_or_insert(Requested::default).0;
            let mut requested = cell.get();
            change(&mut requested);
            cell.set(requested);
            requested
        });
        self.configure_initial_state(surface, requested);
    }

    fn configure_initial_state(&self, surface: &ToplevelSurface, requested: InitialState) {
        let output = requested
            .output
            .filter(|_| requested.fullscreen)
            .or_else(|| self.policy.primary_output());
        let area = output.and_then(|output| {
            if requested.fullscreen {
                self.policy.output_bounds(output)
            } else if requested.maximized {
                self.policy.work_area(output)
            } else {
                None
            }
        });
        surface.with_pending_state(|pending| {
            let title =
                if !requested.fullscreen && pending.decoration_mode == Some(Mode::ServerSide) {
                    TITLE_HEIGHT
                } else {
                    0
                };
            let size = area.and_then(|area| {
                let width = i32::try_from(area.width()).ok()?;
                let height = i32::try_from(area.height()).ok()?;
                Some((width, height.saturating_sub(title).max(1)))
            });
            pending.size = size.map(Into::into);
            for (state, on) in [
                (xdg_toplevel::State::Fullscreen, requested.fullscreen),
                (
                    xdg_toplevel::State::Maximized,
                    requested.maximized && !requested.fullscreen,
                ),
            ] {
                if on {
                    pending.states.set(state);
                } else {
                    pending.states.unset(state);
                }
            }
        });
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }

    /// Places a window that just mapped where its client asked before it had one.
    pub(crate) fn apply_initial_state(&mut self, id: WindowId, surface: &WlSurface) {
        let requested = compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<Requested>()
                .map(|requested| requested.0.take())
        })
        .unwrap_or_default();
        if requested.maximized
            && let Err(error) = self.policy.maximize(id)
        {
            tracing::debug!(?error, "maximize a new window");
        }
        if requested.fullscreen {
            self.fullscreen_window(id, requested.output);
        }
        let restore = (requested != InitialState::default())
            .then(|| self.policy.window(id))
            .flatten()
            .map(floaters_core::Window::restore_geometry);
        compositor::with_states(surface, |states| {
            states
                .data_map
                .get_or_insert(UnsizedRestore::default)
                .0
                .set(restore);
        });
    }

    /// Makes a window fullscreen on `output`, or on its own output without one.
    pub(crate) fn fullscreen_window(&mut self, id: WindowId, output: Option<OutputId>) {
        let result = match output {
            Some(output) => self.policy.fullscreen_on(id, output),
            None => self.policy.set_fullscreen(id, true),
        };
        if let Err(error) = result {
            tracing::debug!(?error, "fullscreen request");
        }
    }
}

/// `frame` centred in `area`, or at its corner along an axis where it doesn't fit.
pub(crate) fn centred(area: Rect, frame: (u32, u32)) -> Option<Rect> {
    let x = i64::from(area.x()) + i64::from(area.width().saturating_sub(frame.0)) / 2;
    let y = i64::from(area.y()) + i64::from(area.height().saturating_sub(frame.1)) / 2;
    Rect::new(
        i32::try_from(x).ok()?,
        i32::try_from(y).ok()?,
        frame.0,
        frame.1,
    )
    .ok()
}
