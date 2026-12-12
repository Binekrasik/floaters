//! The shell's per-surface requests: blur shape, motion, window previews, focus and dismissal.
//!
//! Blur, motion and previews are double-buffered through smithay's cached state, so they apply with
//! the buffer that draws them, in commit order and past any fence wait. The renderer and the layer
//! code read [`effects`] and [`previews`]. Focus and dismissal act immediately on the one surface
//! that asked, so a closing popup can never take effect on its replacement.
use crate::protocol::State;
use floaters_ipc::MAX_PREVIEW_CARDS;
use floaters_protocols::server::{
    floaters_shell_surface_effects_v1::{self, FloatersShellSurfaceEffectsV1},
    floaters_shell_surface_manager_v1::{self, FloatersShellSurfaceManagerV1},
};
use smithay::{
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
        protocol::wl_surface::WlSurface,
    },
    wayland::compositor::{Cacheable, with_states},
};

/// How a surface asked to be filtered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Blur {
    /// Filter behind the whole surface when its namespace is selected.
    #[default]
    Surface,
    /// Never filter behind this surface.
    Disabled,
    /// Filter inside a rounded rectangle in surface-local logical pixels.
    Region {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        radius: u32,
    },
}

/// Which open and close transition a surface asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Motion {
    /// The namespace's transition.
    #[default]
    Default,
    /// Open and close immediately.
    None,
}

/// The effects applied by a surface's most recent commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Effects {
    pub(crate) blur: Blur,
    pub(crate) motion: Motion,
}

/// A live window image over a surface, in surface-local logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviewSlot {
    /// Opaque window ID from the desktop snapshot.
    pub(crate) window: u64,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Image opacity, 0 to 255.
    pub(crate) opacity: u8,
}

/// Pending requests; only the fields a request touched replace the current state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PendingEffects {
    blur: Option<Blur>,
    motion: Option<Motion>,
    /// Bounded by [`MAX_PREVIEW_CARDS`], which `add_preview` enforces.
    previews: Option<Vec<PreviewSlot>>,
}

impl Cacheable for PendingEffects {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        std::mem::take(self)
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        into.blur = self.blur.or(into.blur);
        into.motion = self.motion.or(into.motion);
        if self.previews.is_some() {
            into.previews = self.previews;
        }
    }
}

pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, FloatersShellSurfaceManagerV1, _>(1, ());
}

/// The effects of `surface`'s last commit; surfaces that never asked get the defaults.
pub(crate) fn effects(surface: &WlSurface) -> Effects {
    with_states(surface, |states| {
        let mut cached = states.cached_state.get::<PendingEffects>();
        let current = cached.current();
        Effects {
            blur: current.blur.unwrap_or_default(),
            motion: current.motion.unwrap_or_default(),
        }
    })
}

/// The window previews `surface`'s last commit declared.
pub(crate) fn previews(surface: &WlSurface) -> Vec<PreviewSlot> {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<PendingEffects>()
            .current()
            .previews
            .clone()
            .unwrap_or_default()
    })
}

/// Whole-value window IDs travel as two wire halves, high then low.
fn window_id(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

impl GlobalDispatch<FloatersShellSurfaceManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<FloatersShellSurfaceManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<FloatersShellSurfaceManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &FloatersShellSurfaceManagerV1,
        request: floaters_shell_surface_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        // Only `Destroy` remains in version 1, and it needs no work here.
        if let floaters_shell_surface_manager_v1::Request::GetSurfaceEffects { id, surface } =
            request
        {
            data_init.init(id, surface.downgrade());
        }
    }
}

impl Dispatch<FloatersShellSurfaceEffectsV1, Weak<WlSurface>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &FloatersShellSurfaceEffectsV1,
        request: floaters_shell_surface_effects_v1::Request,
        surface: &Weak<WlSurface>,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // A client can destroy the wl_surface first; the state then has nowhere to go.
        let Ok(surface) = surface.upgrade() else {
            return;
        };
        match request {
            floaters_shell_surface_effects_v1::Request::SetBlurRegion {
                x,
                y,
                width,
                height,
                radius,
            } => with_pending(&surface, |pending| {
                pending.blur = Some(if width == 0 || height == 0 {
                    Blur::Disabled
                } else {
                    Blur::Region {
                        x,
                        y,
                        width,
                        height,
                        radius,
                    }
                });
            }),
            floaters_shell_surface_effects_v1::Request::DisableBlur => {
                with_pending(&surface, |pending| pending.blur = Some(Blur::Disabled));
            }
            floaters_shell_surface_effects_v1::Request::UseSurfaceBlur => {
                with_pending(&surface, |pending| pending.blur = Some(Blur::Surface));
            }
            floaters_shell_surface_effects_v1::Request::SetMotion { motion } => {
                let motion = match motion {
                    WEnum::Value(floaters_shell_surface_effects_v1::Motion::None) => Motion::None,
                    WEnum::Value(_) | WEnum::Unknown(_) => Motion::Default,
                };
                with_pending(&surface, |pending| pending.motion = Some(motion));
            }
            floaters_shell_surface_effects_v1::Request::ClearPreviews => {
                with_pending(&surface, |pending| pending.previews = Some(Vec::new()));
            }
            floaters_shell_surface_effects_v1::Request::AddPreview {
                window_hi,
                window_lo,
                x,
                y,
                width,
                height,
                opacity,
            } => {
                let slot = PreviewSlot {
                    window: window_id(window_hi, window_lo),
                    x,
                    y,
                    width,
                    height,
                    opacity: u8::try_from(opacity).unwrap_or(u8::MAX),
                };
                let accepted = with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<PendingEffects>();
                    let previews = cached.pending().previews.get_or_insert_with(Vec::new);
                    let room = previews.len() < MAX_PREVIEW_CARDS;
                    if room {
                        previews.push(slot);
                    }
                    room
                });
                if !accepted {
                    resource.post_error(
                        floaters_shell_surface_effects_v1::Error::TooManyPreviews,
                        "a surface holds at most 64 previews",
                    );
                }
            }
            floaters_shell_surface_effects_v1::Request::SetKeyboardFocus { focused } => {
                state.set_shell_focus(&surface, focused != 0);
            }
            floaters_shell_surface_effects_v1::Request::Dismiss => {
                state.dismiss_layer(&surface);
            }
            // Only `Destroy` remains in version 1, and the generated enum is non-exhaustive.
            _ => {}
        }
    }
}

fn with_pending(surface: &WlSurface, update: impl FnOnce(&mut PendingEffects)) {
    with_states(surface, |states| {
        update(states.cached_state.get::<PendingEffects>().pending());
    });
}
