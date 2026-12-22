//! What shell code can ask of the runtime while it handles an event.
use super::{
    ActiveDrag, BackgroundResult, DisplayId, DisplayInfo, LayerSpec, RuntimeInner, SurfaceId,
    TimerAction, TimerEntry, TimerId,
    draw::apply_input_region,
    surface,
    surface::{AppliedScale, Frames, Scale, Surface},
};
use floaters_ui::shm::Buffers;
use smithay_client_toolkit::shell::WaylandSurface;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui::{Bounds, Image, Rect, Rgba, Scene, TextSystem, geometry::coordinate};
use wayland_client::{Proxy, protocol::wl_data_device_manager::DndAction};

/// Private MIME type for internal tray-icon drag-and-drop operations.
pub(super) const TRAY_DRAG_MIME: &str = "application/x-floaters-tray-item";

/// Capability handle passed to [`Shell`](crate::app::Shell) methods during event handling.
pub(crate) struct ShellContext<'a> {
    pub(super) inner: &'a mut RuntimeInner,
}

impl ShellContext<'_> {
    pub(crate) fn displays(&self) -> &[DisplayInfo] {
        &self.inner.displays
    }

    pub(crate) fn display(&self, id: DisplayId) -> Option<&DisplayInfo> {
        self.inner.displays.iter().find(|display| display.id == id)
    }

    pub(crate) fn open_layer(&mut self, spec: LayerSpec) -> SurfaceId {
        let id = SurfaceId(self.inner.next_surface_id);
        self.inner.next_surface_id += 1;
        let qh = &self.inner.qh;
        let wl_surface = self.inner.globals.compositor.create_surface(qh);
        let output = self.inner.wl_outputs.get(&spec.display);
        let layer = self.inner.globals.layer_shell.create_layer_surface(
            qh,
            wl_surface,
            spec.layer,
            Some(spec.namespace),
            output,
        );
        layer.set_anchor(spec.anchor);
        layer.set_size(spec.size.0, spec.size.1);
        layer.set_exclusive_zone(spec.exclusive_zone);
        layer.set_margin(spec.margin.0, spec.margin.1, spec.margin.2, spec.margin.3);
        layer.set_keyboard_interactivity(spec.keyboard);

        let wl_surface = layer.wl_surface().clone();
        let viewport = self
            .inner
            .globals
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&wl_surface, qh, ()));
        let fractional = self
            .inner
            .globals
            .fractional_scale
            .as_ref()
            .map(|fs| fs.get_fractional_scale(&wl_surface, qh, id));
        let effects = spec
            .has_effects
            .then(|| {
                self.inner
                    .globals
                    .protocols
                    .surface_effects(&wl_surface, qh)
            })
            .flatten();
        let session_name = spec
            .has_session_name
            .then(|| self.inner.globals.protocols.session_name(&wl_surface, qh))
            .flatten();
        let a11y = spec
            .a11y
            .then(|| self.inner.a11y.create_surface(id, spec.title));

        if let Some(region) = &spec.input_region {
            apply_input_region(&self.inner.globals.compositor, &wl_surface, Some(region));
        }

        layer.commit();

        let wl_id = wl_surface.id();
        self.inner.surface_by_wl.insert(wl_id, id);
        self.inner.surfaces.insert(
            id,
            Surface {
                target: None,
                software: Buffers::default(),
                effects,
                session_name,
                last_session_name: surface::LastSessionName::Unset,
                viewport,
                fractional,
                a11y,
                layer,
                frames: Frames::default(),
                size: None,
                scale: Scale::Integer(1),
                applied_scale: AppliedScale::default(),
                input_region: spec.input_region,
                input_region_applied: true,
                frame_pending: false,
                animating: false,
                anim_retry: None,
                dirty: true,
                respond: false,
                focused: false,
                dismissed: false,
            },
        );
        id
    }

    pub(crate) fn close_layer(&mut self, id: SurfaceId) {
        if let Some(surface) = self.inner.surfaces.remove(&id) {
            self.inner.surface_by_wl.remove(&surface.wl_surface().id());
            for seat in &mut self.inner.seats {
                seat.forget(id);
            }
            drop(surface);
        }
    }

    pub(crate) fn dismiss_layer(&mut self, id: SurfaceId) -> bool {
        let Some(surface) = self.inner.surfaces.get_mut(&id) else {
            return false;
        };
        let Some(effects) = &surface.effects else {
            return false;
        };
        effects.dismiss();
        surface.dismissed = true;
        surface.animating = false;
        true
    }

    pub(crate) fn resize_layer(&mut self, id: SurfaceId, size: (u32, u32), exclusive_zone: i32) {
        if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            surface.layer.set_size(size.0, size.1);
            surface.layer.set_exclusive_zone(exclusive_zone);
            surface.layer.commit();
        }
    }

    /// Moves and resizes a top-left anchored popup to `rect`, in output coordinates.
    ///
    /// The new size and margins go out with the next drawn buffer, so the compositor never shows
    /// the old picture in the new place.
    pub(crate) fn place_layer(&mut self, id: SurfaceId, rect: Rect) {
        if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            surface.layer.set_size(rect.width, rect.height);
            surface.layer.set_margin(
                i32::try_from(rect.y).unwrap_or(0),
                0,
                0,
                i32::try_from(rect.x).unwrap_or(0),
            );
            // Without a size nothing is drawn, as a buffer before the first configure is a
            // protocol error.
            if surface.size.is_some() && rect.width > 0 && rect.height > 0 {
                surface.size = Some((rect.width, rect.height));
            }
            surface.dirty = true;
        }
    }

    pub(crate) fn set_keyboard_focus(&mut self, id: SurfaceId, focused: bool) {
        if let Some(surface) = self.inner.surfaces.get(&id)
            && let Some(effects) = &surface.effects
        {
            effects.set_keyboard_focus(focused);
        }
    }

    pub(crate) fn mark_dirty(&mut self, id: SurfaceId) {
        if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            surface.dirty = true;
        }
    }

    pub(crate) fn mark_all_dirty(&mut self) {
        for surface in self.inner.surfaces.values_mut() {
            surface.dirty = true;
        }
    }

    pub(crate) fn text_mut(&mut self) -> &mut TextSystem {
        &mut self.inner.text
    }

    pub(crate) fn schedule_after(&mut self, delay: Duration, action: TimerAction) -> TimerId {
        let id = TimerId(self.inner.next_timer_id);
        self.inner.next_timer_id += 1;
        self.inner.timers.push(TimerEntry {
            id,
            at: Instant::now() + delay,
            action,
        });
        id
    }

    pub(crate) fn cancel_timer(&mut self, id: TimerId) {
        self.inner.timers.retain(|entry| entry.id != id);
    }

    pub(crate) fn spawn_background(
        &mut self,
        task: impl FnOnce() -> BackgroundResult + Send + 'static,
    ) {
        self.inner
            .bg_tasks
            .spawn(self.inner.bg_sender.clone(), self.inner.ping.clone(), task);
    }

    /// Starts a system-wide Wayland drag-and-drop operation for a tray icon, pinning `icon`
    /// centered at the pointer hotspot across all outputs.
    pub(crate) fn start_tray_drag(
        &mut self,
        origin: SurfaceId,
        icon: &Arc<Image>,
        logical_size: u32,
    ) -> bool {
        let Some(ddm) = &self.inner.globals.data_device_manager else {
            return false;
        };
        let Some(origin_wl) = self
            .inner
            .surfaces
            .get(&origin)
            .map(|surface| surface.wl_surface().clone())
        else {
            return false;
        };
        let Some((seat_index, serial)) = self.inner.seats.iter().enumerate().find_map(|(i, s)| {
            s.data_device.as_ref()?;
            let serial = s
                .last_pointer_press
                .filter(|(surface, _)| *surface == origin)
                .or_else(|| s.last_touch_press.filter(|(surface, _)| *surface == origin))
                .map(|(_, serial)| serial)?;
            Some((i, serial))
        }) else {
            return false;
        };
        let Some(data_device) = self.inner.seats[seat_index].data_device.as_ref() else {
            return false;
        };
        let qh = &self.inner.qh;
        let source = ddm.create_drag_and_drop_source(qh, [TRAY_DRAG_MIME], DndAction::Move);
        let icon_surface = self.inner.globals.compositor.create_surface(qh);
        apply_input_region(&self.inner.globals.compositor, &icon_surface, Some(&[]));
        source.start_drag(data_device, &origin_wl, Some(&icon_surface), serial);

        let scale = 2_u32;
        let physical = logical_size.saturating_mul(scale).max(1);
        let size = coordinate(logical_size);
        let mut scene = Scene::new(coordinate(scale));
        scene.image(Bounds::new(0.0, 0.0, size, size), icon, 1.0);
        icon_surface.set_buffer_scale(i32::try_from(scale).unwrap_or(2));
        let half = i32::try_from(logical_size / 2).unwrap_or(8);
        let mut buffers = Buffers::default();
        match buffers.attach_at(
            &self.inner.globals.shm,
            &icon_surface,
            (physical, physical),
            (-half, -half),
            &scene,
            Rgba::TRANSPARENT,
        ) {
            Ok(()) => icon_surface.commit(),
            Err(error) => eprintln!("floaters-shell: draw the drag icon: {error}"),
        }
        self.inner.active_drag = Some(ActiveDrag {
            source,
            icon_surface,
            _icon_buffers: buffers,
        });
        true
    }

    /// Aborts any active Wayland tray drag and destroys its drag-icon surface.
    pub(crate) fn cancel_tray_drag(&mut self) {
        self.inner.active_drag = None;
    }

    pub(crate) fn quit(&mut self, error: Option<anyhow::Error>) {
        if error.is_some() {
            self.inner.failure = error;
        }
        self.inner.exit = true;
    }
}
