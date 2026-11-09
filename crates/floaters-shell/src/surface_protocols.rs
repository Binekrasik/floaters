//! The shell's private Wayland protocols, bound on the connection that commits its buffers: Alt+Tab
//! session names and per-surface effects.
//!
//! GPUI owns the Wayland connection and presents from inside its window draw. Requests sent here
//! during render reach the compositor before that draw's commit, on the same socket, so the name
//! is applied with the buffer that shows it. This module only adds requests to that connection: it
//! binds its global once, at startup, on a queue of its own, and never dispatches GPUI's queue.
//!
//! Ownership: the App owns the one [`Namer`] as a global, and each overlay view owns the
//! [`SessionName`] of its window. Everything runs on the GPUI main thread.
//!
//! Invariants the `unsafe` blocks and the send paths rely on:
//! - GPUI's `Window` is owned by the App, so a `&Window` proves the App, and with it GPUI's platform
//!   and Wayland connection, is alive for the borrow. Every send therefore takes a `&Window`.
//! - GPUI can replace its display connection only through a display-mode switch, which it refuses
//!   while a window is open, and the shell never requests one. A window's connection is therefore
//!   the one the namer bound while any window exists. A window's own handles also fail once GPUI
//!   has dropped its connection, and [`live_identity`] turns that into an error before any send.
//! - The foreign [`Backend`] and proxies reach the `wl_display` only through this module, which
//!   checks [`live_identity`] first. Their destructors would touch the display GPUI may already
//!   have disconnected, so [`NamerBinding`] keeps the namer in a [`ManuallyDrop`] and never runs them.
#![allow(
    unsafe_code,
    reason = "GPUI exposes its Wayland connection and surface only as raw pointers"
)]

use anyhow::{Context as _, Result, anyhow, ensure};
use floaters_protocols::client::{
    floaters_shell_surface_effects_v1::{self, FloatersShellSurfaceEffectsV1},
    floaters_shell_surface_manager_v1::FloatersShellSurfaceManagerV1,
    floaters_switcher_content_manager_v1::FloatersSwitcherContentManagerV1,
    floaters_switcher_surface_content_v1::FloatersSwitcherSurfaceContentV1,
};
use floaters_ui::Rect;
use gpui::{App, Context, Global, Render, Window, WindowHandle, WindowId};
use raw_window_handle::{
    HasDisplayHandle as _, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use std::{
    cell::RefCell, ffi::c_void, marker::PhantomData, mem::ManuallyDrop, ptr::NonNull, rc::Rc,
};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::{
    Connection, EventQueue, Proxy, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_surface::WlSurface},
};

/// The queue owner for this module's objects, whose interfaces deliver no events.
struct NoEvents;

delegate_noop!(NoEvents: ignore FloatersSwitcherContentManagerV1);
delegate_noop!(NoEvents: ignore FloatersSwitcherSurfaceContentV1);
delegate_noop!(NoEvents: ignore FloatersShellSurfaceManagerV1);
delegate_noop!(NoEvents: ignore FloatersShellSurfaceEffectsV1);

impl wayland_client::Dispatch<wl_registry::WlRegistry, GlobalListContents> for NoEvents {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _contents: &GlobalListContents,
        _connection: &Connection,
        _queue: &wayland_client::QueueHandle<Self>,
    ) {
    }
}

/// A window as GPUI's Wayland connection knows it, read fresh for each send.
///
/// The pointers are only compared and only dereferenced by the `unsafe` blocks that hold the
/// `&Window` they came from.
#[derive(Clone, Copy, PartialEq, Eq)]
struct WindowIdentity {
    window: WindowId,
    display: NonNull<c_void>,
    surface: NonNull<c_void>,
}

/// Reads `window`'s Wayland identity.
///
/// # Errors
/// When the window is not on Wayland, or GPUI has dropped the window's connection or surface.
fn live_identity(window: &Window) -> Result<WindowIdentity> {
    let display = window
        .display_handle()
        .context("read GPUI's display handle")?;
    let RawDisplayHandle::Wayland(display) = display.as_raw() else {
        return Err(anyhow!("GPUI window is not on Wayland"));
    };
    let surface = HasWindowHandle::window_handle(window).context("read GPUI's window handle")?;
    let RawWindowHandle::Wayland(surface) = surface.as_raw() else {
        return Err(anyhow!("GPUI window is not on Wayland"));
    };
    Ok(WindowIdentity {
        window: window.window_handle().window_id(),
        display: display.display,
        surface: surface.surface,
    })
}

/// The App-owned binding to GPUI's connection and the session-name manager.
///
/// Owned by the App as a [`NamerBinding`] global and never dropped. Private to this module, so only
/// the checked paths below can reach its proxies. The raw pointer field keeps it on the main thread:
/// libwayland's queues are thread-safe, but this module's `&Window` proofs hold only there.
struct Namer {
    display: NonNull<c_void>,
    connection: Connection,
    manager: FloatersSwitcherContentManagerV1,
    /// Absent when the compositor predates shaped effects.
    effects_manager: Option<FloatersShellSurfaceManagerV1>,
    queue: EventQueue<NoEvents>,
    /// Window-owned handles retire here; a later live window proves destruction can touch the display.
    retired_effects: Rc<RefCell<Vec<FloatersShellSurfaceEffectsV1>>>,
    _main_thread: PhantomData<*mut ()>,
}

impl Namer {
    /// Binds the manager on GPUI's connection, blocking for one roundtrip.
    ///
    /// Call before windows draw, so no draw ever waits on the compositor. A failure drops the
    /// partial binding while `window` still proves the display is alive.
    ///
    /// # Errors
    /// When the window is not on Wayland, or the compositor lacks the protocol.
    fn bind(window: &Window) -> Result<Self> {
        let identity = live_identity(window)?;
        // SAFETY: `identity.display` is GPUI's live `wl_display`, proven by the borrow of `window`
        // above. The backend made here is dropped only on this function's error paths, while that
        // borrow lasts, and otherwise lives in a `NamerBinding`, which never runs its destructor.
        let backend = unsafe { Backend::from_foreign_display(identity.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<NoEvents>(&connection)
            .context("read Wayland globals on GPUI's connection")?;
        let manager = globals
            .bind(&queue.handle(), 1..=1, ())
            .context("bind the session-name protocol")?;
        let effects_manager = globals.bind(&queue.handle(), 1..=1, ()).ok();
        Ok(Self {
            display: identity.display,
            connection,
            manager,
            effects_manager,
            queue,
            retired_effects: Rc::default(),
            _main_thread: PhantomData,
        })
    }

    /// Starts naming the session for `window`'s surface.
    ///
    /// # Errors
    /// When `window` is not on the connection this namer bound, or its `wl_surface` cannot be used.
    fn for_window(&self, window: &Window) -> Result<SessionName> {
        let identity = live_identity(window)?;
        ensure!(
            identity.display == self.display,
            "the window is on another Wayland connection"
        );
        // SAFETY: `identity.surface` is `window`'s live `wl_surface` proxy on the connection this
        // namer bound, proven by `live_identity` and the check above, and it does not outlive this
        // call; the created object keeps only the wire reference.
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), identity.surface.as_ptr().cast()) }
                .context("wrap GPUI's wl_surface")?;
        let surface = WlSurface::from_id(&self.connection, id).context("use GPUI's wl_surface")?;
        Ok(SessionName {
            content: self
                .manager
                .get_surface_content(&surface, &self.queue.handle(), ()),
            window: identity,
        })
    }

    /// Starts describing the effects of `window`'s surface, when the compositor offers them.
    ///
    /// # Errors
    /// Same as [`Self::for_window`].
    fn effects_for_window(&self, window: &Window) -> Result<Option<SurfaceEffects>> {
        let Some(manager) = &self.effects_manager else {
            return Ok(None);
        };
        let identity = live_identity(window)?;
        ensure!(
            identity.display == self.display,
            "the window is on another Wayland connection"
        );
        for effects in self.retired_effects.borrow_mut().drain(..) {
            effects.destroy();
        }
        // SAFETY: as in `for_window`: `identity.surface` is `window`'s live `wl_surface` proxy on
        // this connection, and it does not outlive this call.
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), identity.surface.as_ptr().cast()) }
                .context("wrap GPUI's wl_surface")?;
        let surface = WlSurface::from_id(&self.connection, id).context("use GPUI's wl_surface")?;
        Ok(Some(SurfaceEffects {
            effects: manager.get_surface_effects(&surface, &self.queue.handle(), ()),
            window: identity,
            last: None,
            previews: None,
            retired_effects: Rc::clone(&self.retired_effects),
        }))
    }
}

/// What the App knows about the session-name protocol: set once, by the first overlay that asks.
enum NamerBinding {
    /// Binding failed; overlays stay unnamed.
    Unavailable,
    Bound(ManuallyDrop<Namer>),
}

impl Global for NamerBinding {}

/// Starts naming sessions for `window`'s overlay surface, binding the protocol on first use.
///
/// Without a name the compositor treats the overlay as unknown and draws without it, so a failure
/// here is logged and otherwise harmless.
pub(crate) fn for_window(window: &Window, cx: &mut App) -> Option<SessionName> {
    ensure_bound(window, cx);
    let NamerBinding::Bound(namer) = cx.global::<NamerBinding>() else {
        return None;
    };
    namer
        .for_window(window)
        .inspect_err(|error| eprintln!("floaters-shell: name an Alt+Tab buffer: {error:#}"))
        .ok()
}

/// Binds the protocols on `window`'s connection the first time any view asks.
fn ensure_bound(window: &Window, cx: &mut App) {
    if !cx.has_global::<NamerBinding>() {
        let binding = Namer::bind(window).map_or_else(
            |error| {
                eprintln!("floaters-shell: name Alt+Tab buffers: {error:#}");
                NamerBinding::Unavailable
            },
            |namer| NamerBinding::Bound(ManuallyDrop::new(namer)),
        );
        cx.set_global(binding);
    }
}

/// Starts describing the effects of `window`'s surface, or `None` without the protocol.
pub(crate) fn effects_for_window(window: &Window, cx: &mut App) -> Option<SurfaceEffects> {
    ensure_bound(window, cx);
    let NamerBinding::Bound(namer) = cx.global::<NamerBinding>() else {
        return None;
    };
    namer
        .effects_for_window(window)
        .inspect_err(|error| eprintln!("floaters-shell: describe surface effects: {error:#}"))
        .ok()
        .flatten()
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
}

/// A view that describes its window's surface through [`SurfaceEffects`].
pub(crate) trait EffectsOwner: Render + 'static {
    fn surface_effects(&self) -> Option<&SurfaceEffects>;
}

/// Asks the compositor to give `window` keyboard focus or take it back.
///
/// Deferred, because a view handling its own input is already borrowed by GPUI. Requests travel on
/// the Wayland connection, so they cannot be lost to a queue, and are ordered with the buffers.
pub(crate) fn request_focus<V: EffectsOwner>(
    window: WindowHandle<V>,
    focused: bool,
    cx: &mut Context<'_, crate::shell::Shell>,
) {
    cx.defer(move |cx| {
        // An error means the window already closed, which ends its focus anyway.
        let _ = window.update(cx, |view, window, _| {
            if let Some(effects) = view.surface_effects() {
                effects.set_keyboard_focus(window, focused);
            }
        });
    });
}

/// One surface's effect requests, sent only on change.
///
/// Blur, motion and previews are double-buffered in the compositor, so sending from render attaches
/// them to the buffer this render presents.
pub(crate) struct SurfaceEffects {
    effects: FloatersShellSurfaceEffectsV1,
    window: WindowIdentity,
    last: Option<(BlurRequest, bool)>,
    previews: Option<Vec<PreviewRequest>>,
    retired_effects: Rc<RefCell<Vec<FloatersShellSurfaceEffectsV1>>>,
}

impl Drop for SurfaceEffects {
    fn drop(&mut self) {
        // Destruction waits for a live window, since this view can outlive its Wayland connection.
        self.retired_effects.borrow_mut().push(self.effects.clone());
    }
}

impl SurfaceEffects {
    /// Asks for `blur` and transition behavior on `window`'s next commit, if they changed.
    pub(crate) fn apply(&mut self, window: &Window, blur: BlurRequest, reduced_motion: bool) {
        if !live_identity(window).is_ok_and(|identity| identity == self.window) {
            return;
        }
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

    /// Declares the window previews `window`'s next commit shows, if they changed.
    pub(crate) fn set_previews(&mut self, window: &Window, previews: &[PreviewRequest]) {
        if !live_identity(window).is_ok_and(|identity| identity == self.window)
            || self.previews.as_deref() == Some(previews)
        {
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
            );
        }
    }

    /// Takes or releases keyboard focus for this surface alone.
    pub(crate) fn set_keyboard_focus(&self, window: &Window, focused: bool) {
        if live_identity(window).is_ok_and(|identity| identity == self.window) {
            self.effects.set_keyboard_focus(u32::from(focused));
        }
    }

    /// Runs this surface's close transition. Returns whether the request was sent.
    pub(crate) fn dismiss(&self, window: &Window) -> bool {
        let live = live_identity(window).is_ok_and(|identity| identity == self.window);
        if live {
            self.effects.dismiss();
        }
        live
    }
}

/// Names the session one overlay surface shows.
///
/// Owned by the window's view and usable only with that live window. It holds no surface pointer it
/// dereferences and sends nothing on drop, so it can outlive the connection harmlessly; the
/// compositor reclaims the object with the client.
pub(crate) struct SessionName {
    content: FloatersSwitcherSurfaceContentV1,
    window: WindowIdentity,
}

impl SessionName {
    /// Whether `window` is still the one this name was made for, on the same connection and surface.
    fn is_live_for(&self, window: &Window) -> bool {
        live_identity(window).is_ok_and(|identity| identity == self.window)
    }

    /// Declares that `window`'s next committed buffer shows the session with these IDs. Does nothing
    /// for any other window; the compositor then keeps treating the buffer as it did.
    pub(crate) fn set(&self, window: &Window, chrome: u64, selected: u64) {
        if !self.is_live_for(window) {
            return;
        }
        let (chrome_hi, chrome_lo) = split(chrome);
        let (selected_hi, selected_lo) = split(selected);
        self.content
            .set_session(chrome_hi, chrome_lo, selected_hi, selected_lo);
    }

    /// Declares that `window`'s next committed buffer shows no session, with the same check as
    /// [`set`](Self::set).
    pub(crate) fn clear(&self, window: &Window) {
        if self.is_live_for(window) {
            self.content.clear_session();
        }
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
    use super::{NamerBinding, for_window, split};
    use gpui::{
        AnyWindowHandle, App, AppContext as _, Application, AsyncApp, Bounds, Context, QuitMode,
        Render, Window, WindowBounds, WindowOptions, div, point, prelude::*, px, size,
    };
    use std::{cell::RefCell, rc::Rc, time::Duration};

    #[test]
    fn the_halves_are_high_then_low() {
        assert_eq!(split(0x0123_4567_89ab_cdef), (0x0123_4567, 0x89ab_cdef));
        assert_eq!(split(u64::MAX), (u32::MAX, u32::MAX));
    }

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            div()
        }
    }

    fn open_blank(cx: &mut App) -> anyhow::Result<AnyWindowHandle> {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(64.0), px(64.0)),
            ))),
            focus: false,
            ..WindowOptions::default()
        };
        let handle = cx.open_window(options, |_, cx| cx.new(|_| Blank))?;
        Ok(handle.into())
    }

    fn name_for(handle: AnyWindowHandle, cx: &mut AsyncApp) -> anyhow::Result<super::SessionName> {
        handle
            .update(cx, |_, window, cx| for_window(window, cx))?
            .ok_or_else(|| anyhow::anyhow!("the compositor offers no session-name protocol"))
    }

    fn set(
        name: &super::SessionName,
        handle: AnyWindowHandle,
        cx: &mut AsyncApp,
        chrome: u64,
    ) -> anyhow::Result<()> {
        handle.update(cx, |_, window, _| name.set(window, chrome, 1))?;
        Ok(())
    }

    /// Exercises the real GPUI window, `wl_display` and protocol: a removed window's name stays
    /// harmless, a replacement window names its own surface, and names never cross windows.
    async fn removal_and_replacement(cx: &mut AsyncApp) -> anyhow::Result<()> {
        let first = cx.update(open_blank)?;
        let second = cx.update(open_blank)?;
        let first_effects = first
            .update(cx, |_, window, cx| super::effects_for_window(window, cx))?
            .expect("the compositor offers surface effects");
        let first_name = name_for(first, cx)?;
        let second_name = name_for(second, cx)?;
        set(&first_name, first, cx, 1)?;
        anyhow::ensure!(
            first.update(cx, |_, window, _| first_name.is_live_for(window))?,
            "a name is live for its own window"
        );
        anyhow::ensure!(
            !second.update(cx, |_, window, _| first_name.is_live_for(window))?,
            "a name is refused for another window"
        );

        first.update(cx, |_, window, _| window.remove_window())?;
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        drop(first_effects);
        second
            .update(cx, |_, window, cx| super::effects_for_window(window, cx))?
            .expect("a live window retires the removed window's effects");
        let replacement = cx.update(open_blank)?;
        let replacement_name = name_for(replacement, cx)?;
        set(&replacement_name, replacement, cx, 2)?;
        set(&second_name, second, cx, 3)?;
        anyhow::ensure!(
            !replacement.update(cx, |_, window, _| first_name.is_live_for(window))?,
            "the removed window's name is refused for its replacement"
        );
        // A name outliving its window must not touch the wire when it drops.
        drop(first_name);

        cx.update(|cx| {
            let NamerBinding::Bound(namer) = cx.global::<NamerBinding>() else {
                anyhow::bail!("the namer did not bind");
            };
            namer
                .connection
                .roundtrip()
                .map(|_| ())
                .map_err(anyhow::Error::from)
        })
    }

    /// Run inside a floaters compositor; see `scripts/session-name-smoke.py`.
    #[test]
    #[ignore = "needs a running floaters compositor on WAYLAND_DISPLAY"]
    fn a_name_is_bound_to_its_live_window_across_removal_and_replacement() {
        let outcome: Rc<RefCell<anyhow::Result<()>>> =
            Rc::new(RefCell::new(Err(anyhow::anyhow!("did not run"))));
        let result = Rc::clone(&outcome);
        Application::with_platform(gpui_linux::current_platform(false))
            .with_quit_mode(QuitMode::Explicit)
            .run(move |cx| {
                cx.spawn(async move |cx| {
                    let outcome = removal_and_replacement(cx).await;
                    *result.borrow_mut() = outcome;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        outcome
            .borrow_mut()
            .as_ref()
            .expect("lifecycle test passes");
    }
}
