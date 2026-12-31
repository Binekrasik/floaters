//! Wayland events, routed to the shell.
use super::{
    DisplayId, DisplayInfo, RuntimeState, SurfaceId,
    context::{ShellContext, TRAY_DRAG_MIME},
    input,
    input::{DragEvent, PointerButton, PointerEvent},
    surface::Scale,
};
use smithay_client_toolkit::{
    compositor::CompositorHandler,
    data_device_manager::{
        WritePipe,
        data_device::{DataDeviceData, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::DataSourceHandler,
    },
    output::{OutputHandler, OutputInfo, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{
            KeyEvent as SctkKeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers,
            RawModifiers, RepeatInfo,
        },
        pointer::{AxisScroll, PointerEvent as SctkPointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{
        wl_data_device::WlDataDevice, wl_data_device_manager::DndAction,
        wl_data_source::WlDataSource, wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer,
        wl_pointer::WlPointer, wl_seat::WlSeat, wl_surface::WlSurface, wl_touch::WlTouch,
    },
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_v1, wp_fractional_scale_v1::WpFractionalScaleV1,
};

pub(super) fn describe_output(info: &OutputInfo) -> Option<DisplayInfo> {
    let origin = info.logical_position.unwrap_or(info.location);
    let size = info.logical_size.or_else(|| {
        let mode = info.modes.iter().find(|mode| mode.current)?;
        let scale = info.scale_factor.max(1);
        Some((mode.dimensions.0 / scale, mode.dimensions.1 / scale))
    })?;
    let width = u32::try_from(size.0).ok()?;
    let height = u32::try_from(size.1).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(DisplayInfo {
        id: DisplayId(info.id),
        origin: (i64::from(origin.0), i64::from(origin.1)),
        size: (width, height),
    })
}

impl ProvidesRegistryState for RuntimeState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.inner.globals.registry
    }
    registry_handlers![OutputState, SeatState];
}

impl CompositorHandler for RuntimeState {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        factor: i32,
    ) {
        let Some(id) = self.surface_for(surface) else {
            return;
        };
        let has_fractional = self
            .inner
            .surfaces
            .get(&id)
            .is_some_and(|surface| surface.fractional.is_some());
        if !has_fractional {
            self.set_scale(id, Scale::Integer(factor));
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wayland_client::protocol::wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        if let Some(id) = self.surface_for(surface)
            && let Some(surface) = self.inner.surfaces.get_mut(&id)
        {
            surface.frame_pending = false;
            if surface.animating {
                surface.dirty = true;
            }
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl OutputHandler for RuntimeState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.inner.globals.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.sync_outputs(None);
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.sync_outputs(None);
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.sync_outputs(Some(&output));
    }
}

impl LayerShellHandler for RuntimeState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        let Some(id) = self.surface_for(layer.wl_surface()) else {
            return;
        };
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        cx.close_layer(id);
        self.shell.surface_closed(id, &mut cx);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(id) = self.surface_for(layer.wl_surface()) else {
            return;
        };
        let (width, height) = configure.new_size;
        let scale = if let Some(surface) = self.inner.surfaces.get_mut(&id) {
            if width > 0 && height > 0 {
                surface.size = Some((width, height));
            }
            surface.dirty = true;
            surface.respond = true;
            surface.scale.factor()
        } else {
            return;
        };
        if width > 0 && height > 0 {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .surface_configured(id, width, height, scale, &mut cx);
        }
    }
}

impl SeatHandler for RuntimeState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.inner.globals.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        self.add_seat(seat);
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let index = self.add_seat(seat.clone());
        match capability {
            Capability::Keyboard if self.inner.seats[index].keyboard.is_none() => {
                match self.inner.globals.seats.get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    self.loop_handle.clone(),
                    Box::new(|state, keyboard, event| {
                        state.key(keyboard, &event, true, true);
                    }),
                ) {
                    Ok(keyboard) => self.inner.seats[index].keyboard = Some(keyboard),
                    Err(error) => eprintln!("floaters-shell: bind keyboard: {error}"),
                }
            }
            Capability::Pointer if self.inner.seats[index].pointer.is_none() => {
                match self.inner.globals.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => self.inner.seats[index].pointer = Some(pointer),
                    Err(error) => eprintln!("floaters-shell: bind pointer: {error}"),
                }
            }
            Capability::Touch if self.inner.seats[index].touch.is_none() => {
                match self.inner.globals.seats.get_touch(qh, &seat) {
                    Ok(touch) => self.inner.seats[index].touch = Some(touch),
                    Err(error) => eprintln!("floaters-shell: bind touch: {error}"),
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let Some(index) = self.seat_index(&seat) else {
            return;
        };
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.inner.seats[index].keyboard.take() {
                    keyboard.release();
                }
                if let Some(previous) = self.inner.seats[index].keyboard_focus.take() {
                    self.refocus(previous);
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self.inner.seats[index].pointer.take() {
                    pointer.release();
                }
                if let Some(previous) = self.inner.seats[index].pointer_focus.take() {
                    let mut cx = ShellContext {
                        inner: &mut self.inner,
                    };
                    self.shell
                        .handle_pointer(previous, PointerEvent::Leave, &mut cx);
                }
            }
            Capability::Touch => {
                if let Some(touch) = self.inner.seats[index].touch.take() {
                    touch.release();
                }
                let surfaces: Vec<SurfaceId> = self.inner.seats[index]
                    .touch_points
                    .drain()
                    .map(|(_, (id, _))| id)
                    .collect();
                for previous in surfaces {
                    let mut cx = ShellContext {
                        inner: &mut self.inner,
                    };
                    self.shell
                        .handle_pointer(previous, PointerEvent::Leave, &mut cx);
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        if let Some(index) = self.seat_index(&seat) {
            let entry = self.inner.seats.remove(index);
            if let Some(keyboard) = entry.keyboard {
                keyboard.release();
            }
            if let Some(pointer) = entry.pointer {
                pointer.release();
            }
            if let Some(touch) = entry.touch {
                touch.release();
            }
            if let Some(previous) = entry.keyboard_focus {
                self.refocus(previous);
            }
            if let Some(previous) = entry.pointer_focus {
                let mut cx = ShellContext {
                    inner: &mut self.inner,
                };
                self.shell
                    .handle_pointer(previous, PointerEvent::Leave, &mut cx);
            }
        }
    }
}

impl RuntimeState {
    /// Sends a key's press, repeat or release to the surface with the keyboard.
    fn key(&mut self, keyboard: &WlKeyboard, event: &SctkKeyEvent, pressed: bool, repeat: bool) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let Some(focused) = self.inner.seats[seat].keyboard_focus else {
            return;
        };
        let modifiers = self.inner.seats[seat].modifiers;
        let event = input::from_sctk(event, pressed, repeat, modifiers);
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell.handle_key(focused, &event, &mut cx);
    }
}

impl KeyboardHandler for RuntimeState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let target = self.surface_for(surface);
        let previous = self.inner.seats[seat].keyboard_focus;
        self.inner.seats[seat].keyboard_focus = target;
        if let Some(previous) = previous
            && Some(previous) != target
        {
            self.refocus(previous);
        }
        if let Some(target) = target {
            self.refocus(target);
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
    ) {
        let Some(seat) = self.keyboard_seat(keyboard) else {
            return;
        };
        let target = self.surface_for(surface);
        if self.inner.seats[seat].keyboard_focus == target {
            self.inner.seats[seat].keyboard_focus = None;
            if let Some(target) = target {
                self.refocus(target);
            }
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.key(keyboard, &event, true, false);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.key(keyboard, &event, true, true);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.key(keyboard, &event, false, false);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _: RawModifiers,
        _: u32,
    ) {
        if let Some(seat) = self.keyboard_seat(keyboard) {
            self.inner.seats[seat].modifiers = floaters_ui::keys::modifiers(modifiers);
        }
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: RepeatInfo,
    ) {
    }
}

impl PointerHandler for RuntimeState {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[SctkPointerEvent],
    ) {
        let seat_idx = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.pointer.as_ref() == Some(pointer));
        for event in events {
            let Some(id) = self.surface_for(&event.surface) else {
                continue;
            };
            #[expect(
                clippy::cast_possible_truncation,
                reason = "surface pointer coordinates are small logical positions"
            )]
            let (x, y) = (event.position.0 as f32, event.position.1 as f32);
            let translated = match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(seat) = seat_idx {
                        self.inner.seats[seat].pointer_focus = Some(id);
                    }
                    Some(PointerEvent::Enter { x, y })
                }
                PointerEventKind::Leave { .. } => {
                    if let Some(seat) = seat_idx
                        && self.inner.seats[seat].pointer_focus == Some(id)
                    {
                        self.inner.seats[seat].pointer_focus = None;
                    }
                    Some(PointerEvent::Leave)
                }
                PointerEventKind::Motion { .. } => Some(PointerEvent::Motion { x, y }),
                PointerEventKind::Press { serial, button, .. } => {
                    let parsed = PointerButton::from_linux(button);
                    if let Some(seat) = seat_idx
                        && parsed == Some(PointerButton::Left)
                    {
                        self.inner.seats[seat].last_pointer_press = Some((id, serial));
                    }
                    parsed.map(|button| PointerEvent::Press { button, x, y })
                }
                PointerEventKind::Release { button, .. } => {
                    let parsed = PointerButton::from_linux(button);
                    if let Some(seat) = seat_idx
                        && parsed == Some(PointerButton::Left)
                    {
                        self.inner.seats[seat].last_pointer_press = None;
                    }
                    parsed.map(|button| PointerEvent::Release { button, x, y })
                }
                PointerEventKind::Axis {
                    time,
                    horizontal,
                    vertical,
                    source,
                } => scroll_event(x, y, time, &horizontal, &vertical, source),
            };
            if let Some(translated) = translated {
                let mut cx = ShellContext {
                    inner: &mut self.inner,
                };
                self.shell.handle_pointer(id, translated, &mut cx);
            }
        }
    }
}

/// A Wayland axis frame as a [`PointerEvent::Scroll`], or `None` when it moves nothing.
///
/// Wheels scroll in lines, from high-resolution steps when the compositor sends them; fingers
/// and continuous devices scroll in pixels. Wayland's positive vertical axis scrolls down.
fn scroll_event(
    x: f32,
    y: f32,
    time_ms: u32,
    horizontal: &AxisScroll,
    vertical: &AxisScroll,
    source: Option<wl_pointer::AxisSource>,
) -> Option<PointerEvent> {
    use thornyui_widgets::{ScrollSource, ScrollUnit};
    #[expect(clippy::cast_precision_loss, reason = "step counts are small")]
    let steps = |axis: &AxisScroll| {
        if axis.value120 != 0 {
            axis.value120 as f32 / 120.0
        } else {
            axis.discrete as f32
        }
    };
    #[expect(clippy::cast_possible_truncation, reason = "axis deltas are small")]
    let pixels = |axis: &AxisScroll| axis.absolute as f32;
    let source = match source {
        Some(wl_pointer::AxisSource::Finger) => ScrollSource::Finger,
        Some(wl_pointer::AxisSource::Continuous) => ScrollSource::Continuous,
        _ => ScrollSource::Wheel,
    };
    let stepped =
        source == ScrollSource::Wheel && (steps(horizontal) != 0.0 || steps(vertical) != 0.0);
    let (unit, delta_x, delta_y) = if stepped {
        (ScrollUnit::Lines, steps(horizontal), steps(vertical))
    } else {
        (ScrollUnit::Pixels, pixels(horizontal), pixels(vertical))
    };
    let moves = delta_x.abs() > f32::EPSILON || delta_y.abs() > f32::EPSILON;
    (moves || horizontal.stop || vertical.stop).then_some(PointerEvent::Scroll(input::Scroll {
        x,
        y,
        delta_x,
        delta_y,
        unit,
        source,
        stop_x: horizontal.stop,
        stop_y: vertical.stop,
        time_ms,
    }))
}

impl TouchHandler for RuntimeState {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        serial: u32,
        _: u32,
        surface: WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        let Some(surface_id) = self.surface_for(&surface) else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface touch coordinates are small logical positions"
        )]
        let (x, y) = (position.0 as f32, position.1 as f32);
        let first_on_surface = !self.inner.seats[seat_idx]
            .touch_points
            .values()
            .any(|(existing, _)| *existing == surface_id);
        self.inner.seats[seat_idx]
            .touch_points
            .insert(id, (surface_id, (x, y)));
        if first_on_surface {
            self.inner.seats[seat_idx].last_touch_press = Some((surface_id, serial));
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_pointer(surface_id, PointerEvent::Enter { x, y }, &mut cx);
            self.shell.handle_pointer(
                surface_id,
                PointerEvent::Press {
                    button: PointerButton::Left,
                    x,
                    y,
                },
                &mut cx,
            );
        }
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        let Some((surface_id, (x, y))) = self.inner.seats[seat_idx].touch_points.remove(&id) else {
            return;
        };
        let remaining = self.inner.seats[seat_idx]
            .touch_points
            .values()
            .any(|(existing, _)| *existing == surface_id);
        if !remaining {
            if self.inner.seats[seat_idx]
                .last_touch_press
                .is_some_and(|(surface, _)| surface == surface_id)
            {
                self.inner.seats[seat_idx].last_touch_press = None;
            }
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_pointer(
                surface_id,
                PointerEvent::Release {
                    button: PointerButton::Left,
                    x,
                    y,
                },
                &mut cx,
            );
            self.shell
                .handle_pointer(surface_id, PointerEvent::Leave, &mut cx);
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface touch coordinates are small logical positions"
        )]
        let (x, y) = (position.0 as f32, position.1 as f32);
        let Some(surface_id) =
            self.inner.seats[seat_idx]
                .touch_points
                .get_mut(&id)
                .map(|(surface_id, pos)| {
                    *pos = (x, y);
                    *surface_id
                })
        else {
            return;
        };
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell
            .handle_pointer(surface_id, PointerEvent::Motion { x, y }, &mut cx);
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64) {}

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, touch: &WlTouch) {
        let Some(seat_idx) = self
            .inner
            .seats
            .iter()
            .position(|seat| seat.touch.as_ref() == Some(touch))
        else {
            return;
        };
        let surfaces: Vec<SurfaceId> = self.inner.seats[seat_idx]
            .touch_points
            .drain()
            .map(|(_, (id, _))| id)
            .collect();
        self.inner.seats[seat_idx].last_touch_press = None;
        for surface_id in surfaces {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_pointer(surface_id, PointerEvent::Leave, &mut cx);
        }
    }
}

impl RuntimeState {
    /// Tells the shell where the item that `seat` drags over it is, if there is one.
    fn item_dragged_to(&mut self, seat: usize, x: f32, y: f32) {
        if let Some(surface) = self.inner.seats[seat].item_over {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.item_dragged_to(surface, x, y, &mut cx);
        }
    }
}

impl DataDeviceHandler for RuntimeState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
        wl_surface: &WlSurface,
    ) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        let Some(offer) = data_device
            .data::<DataDeviceData>()
            .and_then(DataDeviceData::drag_offer)
        else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface drag coordinates are small logical positions"
        )]
        let (x, y) = (x as f32, y as f32);
        let has_tray_mime =
            offer.with_mime_types(|mimes| mimes.iter().any(|mime| mime == TRAY_DRAG_MIME));
        let surface = self.surface_for(wl_surface);
        let target =
            surface.filter(|&surface| has_tray_mime && self.shell.accepts_tray_drag(surface));
        if let Some(surface) = target {
            offer.accept_mime_type(offer.serial, Some(TRAY_DRAG_MIME.to_owned()));
            offer.set_actions(DndAction::Move, DndAction::Move);
            self.inner.seats[seat_idx].active_offer = Some((surface, offer));
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_tray_drag(DragEvent::Enter { surface, x, y }, &mut cx);
        } else {
            offer.accept_mime_type(offer.serial, None);
            offer.set_actions(DndAction::None, DndAction::None);
            self.inner.seats[seat_idx].active_offer = None;
            self.inner.seats[seat_idx].item_over = surface.filter(|_| !has_tray_mime);
            self.item_dragged_to(seat_idx, x, y);
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, data_device: &WlDataDevice) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        if self.inner.seats[seat_idx].active_offer.take().is_some() {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_tray_drag(DragEvent::Leave, &mut cx);
        }
        if self.inner.seats[seat_idx].item_over.take().is_some() {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.item_drag_left(&mut cx);
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface drag coordinates are small logical positions"
        )]
        let (x, y) = (x as f32, y as f32);
        self.item_dragged_to(seat_idx, x, y);
        let Some((surface, _)) = self.inner.seats[seat_idx].active_offer.as_ref() else {
            return;
        };
        let surface = *surface;
        let mut cx = ShellContext {
            inner: &mut self.inner,
        };
        self.shell
            .handle_tray_drag(DragEvent::Motion { surface, x, y }, &mut cx);
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
    ) {
        let Some(seat_idx) = self.inner.seats.iter().position(|seat| {
            seat.data_device
                .as_ref()
                .is_some_and(|device| device.inner() == data_device)
        }) else {
            return;
        };
        let Some((surface, offer)) = self.inner.seats[seat_idx].active_offer.take() else {
            return;
        };
        let latest = data_device
            .data::<DataDeviceData>()
            .and_then(DataDeviceData::drag_offer);
        let (x, y) = latest
            .as_ref()
            .map_or((offer.x, offer.y), |current| (current.x, current.y));
        #[expect(
            clippy::cast_possible_truncation,
            reason = "surface drag coordinates are small logical positions"
        )]
        let (x, y) = (x as f32, y as f32);
        {
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell
                .handle_tray_drag(DragEvent::Drop { surface, x, y }, &mut cx);
        }
        offer.finish();
        offer.destroy();
    }
}

impl DataOfferHandler for RuntimeState {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for RuntimeState {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: String,
        _: WritePipe,
    ) {
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .inner
            .active_drag
            .as_ref()
            .is_some_and(|drag| drag.source.inner() == source)
        {
            self.inner.active_drag = None;
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_tray_drag(DragEvent::Ended, &mut cx);
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .inner
            .active_drag
            .as_ref()
            .is_some_and(|drag| drag.source.inner() == source)
        {
            self.inner.active_drag = None;
            let mut cx = ShellContext {
                inner: &mut self.inner,
            };
            self.shell.handle_tray_drag(DragEvent::Ended, &mut cx);
        }
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

impl ShmHandler for RuntimeState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.inner.globals.shm
    }
}

impl Dispatch<WpFractionalScaleV1, SurfaceId> for RuntimeState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        id: &SurfaceId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
        {
            state.set_scale(*id, Scale::Fractional(scale));
        }
    }
}
