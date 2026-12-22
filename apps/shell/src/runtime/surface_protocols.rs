//! The shell's private Wayland protocols, bound on the connection that commits its buffers:
//! Alt+Tab session names and per-surface effects.
//!
//! Because the shell owns its Wayland connection, these protocols bind directly on the main
//! event queue with no foreign-display pointers or `unsafe` code. Double-buffered requests
//! (backdrop blur shape, motion, window previews and switcher session names) are sent right
//! before a surface commits its next buffer, on the same socket, so they apply atomically with
//! that frame.
use floaters_protocols::client::{
    floaters_shell_surface_effects_v1::{self, FloatersShellSurfaceEffectsV1},
    floaters_shell_surface_manager_v1::FloatersShellSurfaceManagerV1,
    floaters_switcher_content_manager_v1::FloatersSwitcherContentManagerV1,
    floaters_switcher_surface_content_v1::FloatersSwitcherSurfaceContentV1,
};
use thornyui::Rect;
use wayland_client::{
    Dispatch, Proxy, QueueHandle,
    globals::{BindError, GlobalList},
    protocol::wl_surface::WlSurface,
};

/// Bound globals for the shell's private compositor protocols.
#[derive(Default)]
pub(crate) struct ProtocolManagers {
    switcher_content: Option<FloatersSwitcherContentManagerV1>,
    shell_surface: Option<FloatersShellSurfaceManagerV1>,
}

impl ProtocolManagers {
    /// Binds whichever private protocols the compositor advertises.
    pub(crate) fn bind<D>(globals: &GlobalList, qh: &QueueHandle<D>) -> Self
    where
        D: Dispatch<FloatersSwitcherContentManagerV1, ()>
            + Dispatch<FloatersShellSurfaceManagerV1, ()>
            + 'static,
    {
        let switcher_content =
            match globals.bind::<FloatersSwitcherContentManagerV1, _, _>(qh, 1..=2, ()) {
                Ok(manager) => Some(manager),
                Err(BindError::NotPresent) => None,
                Err(error) => {
                    eprintln!("floaters-shell: bind the session-name protocol: {error}");
                    None
                }
            };
        let shell_surface = match globals.bind::<FloatersShellSurfaceManagerV1, _, _>(qh, 1..=1, ())
        {
            Ok(manager) => Some(manager),
            Err(BindError::NotPresent) => None,
            Err(error) => {
                eprintln!("floaters-shell: bind the surface-effects protocol: {error}");
                None
            }
        };
        Self {
            switcher_content,
            shell_surface,
        }
    }

    /// Creates a [`SessionName`] object for `surface`, when the compositor offers the protocol.
    pub(crate) fn session_name<D>(
        &self,
        surface: &WlSurface,
        qh: &QueueHandle<D>,
    ) -> Option<SessionName>
    where
        D: Dispatch<FloatersSwitcherSurfaceContentV1, ()> + 'static,
    {
        let manager = self.switcher_content.as_ref()?;
        Some(SessionName {
            content: manager.get_surface_content(surface, qh, ()),
        })
    }

    /// Creates a [`SurfaceEffects`] object for `surface`, when the compositor offers the protocol.
    pub(crate) fn surface_effects<D>(
        &self,
        surface: &WlSurface,
        qh: &QueueHandle<D>,
    ) -> Option<SurfaceEffects>
    where
        D: Dispatch<FloatersShellSurfaceEffectsV1, ()> + 'static,
    {
        let manager = self.shell_surface.as_ref()?;
        Some(SurfaceEffects {
            effects: manager.get_surface_effects(surface, qh, ()),
            last: None,
            previews: None,
        })
    }
}

/// What a surface's next commit should apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlurRequest {
    /// Clip filtering to this surface-local rounded rectangle.
    Region {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        radius: u32,
    },
    /// Never filter behind the surface.
    Off,
    /// Filter the whole surface, the rectangular fallback.
    Surface,
}

/// A live window image declared with a picker's buffer, in surface-local logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviewRequest {
    pub(crate) window: u64,
    pub(crate) slot: Rect,
    /// Image opacity, 0 to 255.
    pub(crate) opacity: u8,
}

/// One surface's effect requests, sent only on change.
///
/// Blur, motion and previews are double-buffered in the compositor, so sending before frame
/// presentation attaches them to the buffer that commit presents.
pub(crate) struct SurfaceEffects {
    effects: FloatersShellSurfaceEffectsV1,
    last: Option<(BlurRequest, bool)>,
    previews: Option<Vec<PreviewRequest>>,
}

impl Drop for SurfaceEffects {
    fn drop(&mut self) {
        self.effects.destroy();
    }
}

impl SurfaceEffects {
    /// Asks for `blur` and transition behavior on the surface's next commit, if they changed.
    pub(crate) fn apply(&mut self, blur: BlurRequest, reduced_motion: bool) {
        if self.last == Some((blur, reduced_motion)) {
            return;
        }
        self.last = Some((blur, reduced_motion));
        self.effects.set_motion(if reduced_motion {
            floaters_shell_surface_effects_v1::Motion::None
        } else {
            floaters_shell_surface_effects_v1::Motion::Default
        });
        match blur {
            BlurRequest::Region {
                x,
                y,
                width,
                height,
                radius,
            } => self.effects.set_blur_region(x, y, width, height, radius),
            BlurRequest::Off => self.effects.disable_blur(),
            BlurRequest::Surface => self.effects.use_surface_blur(),
        }
    }

    /// Declares the window previews the surface's next commit shows, if they changed.
    pub(crate) fn set_previews(&mut self, previews: &[PreviewRequest]) {
        if self.previews.as_deref() == Some(previews) {
            return;
        }
        self.previews = Some(previews.to_vec());
        self.effects.clear_previews();
        for preview in previews.iter().take(floaters_ipc::MAX_PREVIEW_CARDS) {
            let (window_hi, window_lo) = split(preview.window);
            let slot = preview.slot;
            self.effects.add_preview(
                window_hi,
                window_lo,
                slot.x,
                slot.y,
                slot.width,
                slot.height,
                u32::from(preview.opacity),
            );
        }
    }

    /// Takes or releases keyboard focus for this surface alone.
    pub(crate) fn set_keyboard_focus(&self, focused: bool) {
        self.effects.set_keyboard_focus(u32::from(focused));
    }

    /// Runs this surface's close transition.
    pub(crate) fn dismiss(&self) {
        self.effects.dismiss();
    }
}

/// The Alt+Tab session an overlay buffer shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NamedSession {
    /// [`floaters_ipc::Switcher::chrome`] of the session.
    pub(crate) chrome: u64,
    /// [`floaters_ipc::Switcher::selected`] of the session.
    pub(crate) selected: u64,
    /// A card drawn smaller around its centre: its window and its size in 65536ths.
    pub(crate) shrunk: Option<(u64, u32)>,
}

/// Names the session one overlay surface shows.
pub(crate) struct SessionName {
    content: FloatersSwitcherSurfaceContentV1,
}

impl Drop for SessionName {
    fn drop(&mut self) {
        self.content.destroy();
    }
}

impl SessionName {
    /// Declares that the surface's next committed buffer shows `session`.
    pub(crate) fn set(&self, session: NamedSession) {
        let (chrome_hi, chrome_lo) = split(session.chrome);
        let (selected_hi, selected_lo) = split(session.selected);
        self.content
            .set_session(chrome_hi, chrome_lo, selected_hi, selected_lo);
        if let Some((window, scale)) = session.shrunk
            && self.content.version() >= 2
        {
            let (window_hi, window_lo) = split(window);
            self.content.set_shrunk_card(window_hi, window_lo, scale);
        }
    }

    /// Declares that the surface's next committed buffer shows no session.
    pub(crate) fn clear(&self) {
        self.content.clear_session();
    }
}

/// The halves a 64-bit value crosses the wire in, high then low.
fn split(value: u64) -> (u32, u32) {
    let hi = u32::try_from(value >> 32).expect("shifted value fits in 32 bits");
    let lo = u32::try_from(value & u64::from(u32::MAX)).expect("masked value fits in 32 bits");
    (hi, lo)
}

#[cfg(test)]
mod tests {
    use super::{BlurRequest, NamedSession, ProtocolManagers, split};
    use floaters_protocols::client::{
        floaters_shell_surface_effects_v1::FloatersShellSurfaceEffectsV1,
        floaters_shell_surface_manager_v1::FloatersShellSurfaceManagerV1,
        floaters_switcher_content_manager_v1::FloatersSwitcherContentManagerV1,
        floaters_switcher_surface_content_v1::FloatersSwitcherSurfaceContentV1,
    };
    use wayland_client::{
        Connection, Dispatch, QueueHandle, delegate_noop,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_compositor::WlCompositor, wl_registry, wl_surface::WlSurface},
    };

    #[test]
    fn the_halves_are_high_then_low() {
        assert_eq!(split(0x0123_4567_89ab_cdef), (0x0123_4567, 0x89ab_cdef));
        assert_eq!(split(u64::MAX), (u32::MAX, u32::MAX));
    }

    struct Probe;

    fn named(chrome: u64, selected: u64) -> NamedSession {
        NamedSession {
            chrome,
            selected,
            shrunk: None,
        }
    }

    delegate_noop!(Probe: ignore WlCompositor);
    delegate_noop!(Probe: ignore WlSurface);
    delegate_noop!(Probe: ignore FloatersSwitcherContentManagerV1);
    delegate_noop!(Probe: ignore FloatersSwitcherSurfaceContentV1);
    delegate_noop!(Probe: ignore FloatersShellSurfaceManagerV1);
    delegate_noop!(Probe: ignore FloatersShellSurfaceEffectsV1);

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    /// Run inside a floaters compositor; see `tests/smoke/shell/session_name.py`.
    #[test]
    #[ignore = "needs a running floaters compositor on WAYLAND_DISPLAY"]
    fn a_name_is_bound_to_its_live_window_across_removal_and_replacement() {
        let connection = Connection::connect_to_env().expect("connect to floaters compositor");
        let (globals, mut queue) =
            registry_queue_init::<Probe>(&connection).expect("read Wayland globals");
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).expect("bind wl_compositor");
        let managers = ProtocolManagers::bind(&globals, &qh);

        let first = compositor.create_surface(&qh, ());
        let second = compositor.create_surface(&qh, ());
        let mut first_effects = managers
            .surface_effects(&first, &qh)
            .expect("the compositor offers surface effects");
        let first_name = managers
            .session_name(&first, &qh)
            .expect("the compositor offers session names");
        let second_name = managers
            .session_name(&second, &qh)
            .expect("second session name");

        first_effects.apply(BlurRequest::Surface, false);
        first_name.set(named(1, 1));
        first.commit();
        second_name.set(named(3, 1));
        second.commit();
        queue.roundtrip(&mut Probe).expect("first roundtrip");

        drop(first_effects);
        drop(first_name);
        first.destroy();

        let replacement = compositor.create_surface(&qh, ());
        let replacement_name = managers
            .session_name(&replacement, &qh)
            .expect("replacement session name");
        replacement_name.set(named(2, 1));
        replacement.commit();
        queue.roundtrip(&mut Probe).expect("replacement roundtrip");

        drop(replacement_name);
        drop(second_name);
        replacement.destroy();
        second.destroy();
        queue.roundtrip(&mut Probe).expect("cleanup roundtrip");
    }
}
