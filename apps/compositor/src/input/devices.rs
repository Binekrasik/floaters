//! Libinput events and device configuration.
use super::{geometry::rounded_i32, swipe};
use crate::state::State;
use floaters_core::Rect;
use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisSource, Event, GestureBeginEvent, GestureEndEvent,
            GesturePinchUpdateEvent, InputEvent, KeyboardKeyEvent, PointerAxisEvent,
            PointerButtonEvent, PointerMotionEvent, ProximityState, Switch, SwitchState,
            SwitchToggleEvent, TabletToolButtonEvent, TabletToolEvent, TabletToolProximityEvent,
            TabletToolTipEvent, TabletToolTipState, TouchEvent,
        },
        libinput::LibinputInputBackend,
    },
    input::pointer::{AxisFrame, RelativeMotionEvent},
    reexports::input::event::gesture::GestureEventCoordinates as _,
    utils::{Logical, Point},
    wayland::tablet_manager::TabletDescriptor,
};

impl State {
    #[expect(
        clippy::too_many_lines,
        reason = "libinput event dispatch covers keyboard, pointer, touch and stylus devices"
    )]
    pub(crate) fn process_input(&mut self, event: InputEvent<LibinputInputBackend>) {
        if !self.backend.as_ref().is_some_and(|backend| backend.active)
            && self.nested.is_none()
            && self.headless.is_none()
        {
            return;
        }
        match event {
            InputEvent::DeviceAdded { device } => {
                if device.has_capability(smithay::reexports::input::DeviceCapability::Keyboard) {
                    self.add_led_keyboard(device.clone());
                }
                self.configure_device(device);
            }
            InputEvent::DeviceRemoved { device } => {
                self.led_keyboards.retain(|keyboard| *keyboard != device);
                if device.has_capability(smithay::reexports::input::DeviceCapability::TabletTool) {
                    self.remove_tablet(&TabletDescriptor::from(&device));
                }
                tracing::info!(
                    device = device.name(),
                    sysname = device.sysname(),
                    "input device removed"
                );
            }
            InputEvent::Keyboard { event } => {
                self.trace_input_dispatch(event.time());
                self.keyboard_input(event.key_code(), event.state(), event.time_msec());
            }
            InputEvent::PointerMotion { event } => {
                self.reveal_pointer();
                self.record_input_dispatch(event.time());
                let delta = event.delta();
                tracing::trace!(dx = delta.x, dy = delta.y, "native pointer motion");
                self.device_motion(
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel: event.delta_unaccel(),
                        utime: event.time(),
                    },
                    event.time_msec(),
                );
            }
            InputEvent::PointerMotionAbsolute { event } => {
                self.reveal_pointer();
                self.record_input_dispatch(event.time());
                if let Some(position) = self.absolute_event_position(&event) {
                    self.motion(position, event.time_msec());
                }
            }
            InputEvent::PointerButton { event } => {
                self.reveal_pointer();
                self.button(event.button_code(), event.state(), event.time_msec());
            }
            InputEvent::PointerAxis { event } => {
                self.reveal_pointer();
                self.super_tap = None;
                if self.dialog_scroll(
                    event.amount(Axis::Horizontal).unwrap_or(0.0),
                    event.amount(Axis::Vertical).unwrap_or(0.0),
                ) {
                    return;
                }
                if !self.is_locked()
                    && (self.recovery_prompt.is_some()
                        || self.screenshot.is_some()
                        || self.is_window_operation_active())
                {
                    return;
                }
                let distance = (
                    event.amount(Axis::Horizontal).unwrap_or(0.0),
                    event.amount(Axis::Vertical).unwrap_or(0.0),
                );
                if self.overview_scroll(event.source(), distance, event.time_msec()) {
                    return;
                }
                if let Some(pointer) = self.seat.get_pointer() {
                    let mut frame = AxisFrame::new(event.time_msec()).source(event.source());
                    for axis in [Axis::Horizontal, Axis::Vertical] {
                        if let Some(value) = event.amount(axis) {
                            frame = frame
                                .value(axis, value)
                                .relative_direction(axis, event.relative_direction(axis));
                            if value == 0.0 && event.source() == AxisSource::Finger {
                                frame = frame.stop(axis);
                            }
                        }
                        if let Some(value) = event.amount_v120(axis)
                            && let Some(steps) = rounded_i32(value)
                        {
                            frame = frame.v120(axis, steps);
                        }
                    }
                    pointer.axis(self, frame);
                    pointer.frame(self);
                }
            }
            InputEvent::GestureSwipeBegin { event } => {
                if usize::try_from(GestureBeginEvent::fingers(&event)) == Ok(swipe::FINGERS) {
                    self.swipe_begin(swipe::Surface::Touchpad);
                }
            }
            InputEvent::GestureSwipeUpdate { event } => {
                self.record_input_dispatch(Event::time(&event));
                // Pointer acceleration would make the same movement travel differently far.
                let delta = (event.dx_unaccelerated(), event.dy_unaccelerated());
                self.swipe_update(delta.into(), event.time_msec());
            }
            InputEvent::GestureSwipeEnd { event } => {
                self.swipe_end(GestureEndEvent::cancelled(&event), event.time_msec());
            }
            InputEvent::GesturePinchBegin { event } => {
                self.overview_pinch_begin(event.time_msec());
            }
            InputEvent::GesturePinchUpdate { event } => {
                self.record_input_dispatch(Event::time(&event));
                let delta = GesturePinchUpdateEvent::delta(&event);
                let scale = GesturePinchUpdateEvent::scale(&event);
                self.overview_pinch_update(delta, scale, event.time_msec());
            }
            InputEvent::GesturePinchEnd { event } => {
                self.overview_pinch_end(event.time_msec());
            }
            InputEvent::GestureHoldBegin { event } => {
                self.overview_rest(event.time_msec());
            }
            InputEvent::SwitchToggle { event } => {
                if SwitchToggleEvent::switch(&event) == Some(Switch::Lid) {
                    let state = SwitchToggleEvent::state(&event);
                    self.set_lid_closed(state == SwitchState::On);
                }
            }
            InputEvent::TouchDown { event } => {
                self.record_input_dispatch(event.time());
                if let Some(position) = self.absolute_event_position(&event) {
                    self.touch_down(event.slot(), position, event.time_msec());
                }
            }
            InputEvent::TouchMotion { event } => {
                self.record_input_dispatch(event.time());
                if let Some(position) = self.absolute_event_position(&event) {
                    self.touch_motion(event.slot(), position, event.time_msec());
                }
            }
            InputEvent::TouchUp { event } => {
                self.record_input_dispatch(event.time());
                self.touch_up(event.slot(), event.time_msec());
            }
            InputEvent::TouchCancel { event } => {
                self.record_input_dispatch(event.time());
                self.touch_cancel();
            }
            InputEvent::TouchFrame { .. } => {
                self.touch_frame();
            }
            InputEvent::TabletToolProximity { event } => {
                self.record_input_dispatch(event.time());
                let tablet = TabletDescriptor::from(&event.device());
                let tool = event.tool();
                let in_proximity = event.state() == ProximityState::In;
                let position = self
                    .absolute_event_position(&event)
                    .unwrap_or(self.pointer_location);
                let axes = extract_stylus_axes(&event);
                self.stylus_proximity(
                    tablet,
                    tool,
                    position,
                    in_proximity,
                    axes,
                    event.time_msec(),
                );
            }
            InputEvent::TabletToolAxis { event } => {
                self.record_input_dispatch(event.time());
                if let Some(position) = self.absolute_event_position(&event) {
                    let tablet = TabletDescriptor::from(&event.device());
                    let tool = event.tool();
                    let axes = extract_stylus_axes(&event);
                    self.stylus_motion(tablet, tool, position, axes, event.time_msec());
                }
            }
            InputEvent::TabletToolTip { event } => {
                self.record_input_dispatch(event.time());
                if let Some(position) = self.absolute_event_position(&event) {
                    let tablet = TabletDescriptor::from(&event.device());
                    let tool = event.tool();
                    let down = TabletToolTipEvent::tip_state(&event) == TabletToolTipState::Down;
                    let axes = extract_stylus_axes(&event);
                    self.stylus_tip(tablet, tool, position, down, axes, event.time_msec());
                }
            }
            InputEvent::TabletToolButton { event } => {
                self.record_input_dispatch(event.time());
                let tablet = TabletDescriptor::from(&event.device());
                let tool = event.tool();
                self.stylus_button(
                    tablet,
                    tool,
                    TabletToolButtonEvent::button(&event),
                    TabletToolButtonEvent::button_state(&event),
                    event.time_msec(),
                );
            }
            _ => {}
        }
    }

    /// Takes the time of a pointer, touch or stylus event as the pointer position's age.
    fn record_input_dispatch(&mut self, event_time_usec: u64) {
        self.pointer_sample = Some(std::time::Duration::from_micros(event_time_usec));
        self.trace_input_dispatch(event_time_usec);
    }

    fn trace_input_dispatch(&mut self, event_time_usec: u64) {
        if self.latency.enabled {
            let now = std::time::Duration::from_micros(self.clock.now().as_micros());
            self.latency.record(
                crate::frame::latency::Metric::InputDispatch,
                now.saturating_sub(std::time::Duration::from_micros(event_time_usec)),
            );
        }
    }

    /// The area an absolute device's coordinates span.
    ///
    /// A device bound to an output through udev's `WL_OUTPUT` spans that output. Otherwise a
    /// tablet or an `OpenTabletDriver` device spans the bounding box of every output, and any
    /// other absolute device, such as a touchscreen, spans the first output.
    ///
    /// `OpenTabletDriver` measures its display area from the top-left corner of that bounding
    /// box, so its devices' range covers the bounding box even in absolute mode, whose device
    /// is a plain absolute pointer rather than a tablet.
    fn output_area_for_device(&self, device: &smithay::reexports::input::Device) -> Option<Rect> {
        if let Some(target_name) = device.output_name()
            && let Some(backend) = &self.backend
            && let Some(area) = backend
                .outputs
                .iter()
                .find(|output| output.output.name() == target_name)
                .and_then(|output| Some(output.mapping()?.area))
        {
            return Some(area);
        }
        let mut areas = self.each_output_area().map(|(_, area)| area);
        if is_open_tablet_driver(device.name())
            || device.has_capability(smithay::reexports::input::DeviceCapability::TabletTool)
        {
            layout_bounds(areas)
        } else {
            areas.next()
        }
    }

    fn absolute_event_position<E: AbsolutePositionEvent<LibinputInputBackend>>(
        &self,
        event: &E,
    ) -> Option<Point<f64, Logical>> {
        let area = self.output_area_for_device(&event.device())?;
        let width = i32::try_from(area.width()).ok()?;
        let height = i32::try_from(area.height()).ok()?;
        let position = Point::from((
            f64::from(area.x()) + event.x_transformed(width),
            f64::from(area.y()) + event.y_transformed(height),
        ));
        (position.x.is_finite() && position.y.is_finite()).then_some(position)
    }

    /// Tracks a keyboard for LED updates and lights the LEDs of the locks already on.
    fn add_led_keyboard(&mut self, mut device: smithay::reexports::input::Device) {
        if let Some(keyboard) = self.seat.get_keyboard() {
            device.led_update(keyboard.led_state().into());
        }
        self.led_keyboards.push(device);
    }

    fn configure_device(&self, mut device: smithay::reexports::input::Device) {
        let tap_fingers = device.config_tap_finger_count();
        if tap_fingers > 0 {
            if let Err(error) = device
                .config_tap_set_button_map(smithay::reexports::input::TapButtonMap::LeftRightMiddle)
            {
                tracing::warn!(
                    device = device.name(),
                    ?error,
                    "set touchpad tap button map"
                );
            }
            if let Err(error) = device.config_tap_set_enabled(true) {
                tracing::warn!(
                    device = device.name(),
                    ?error,
                    "enable touchpad tap-to-click"
                );
            }
        }
        if device
            .config_scroll_methods()
            .contains(&smithay::reexports::input::ScrollMethod::TwoFinger)
            && device.config_scroll_has_natural_scroll()
            && let Err(error) = device.config_scroll_set_natural_scroll_enabled(true)
        {
            tracing::warn!(
                device = device.name(),
                ?error,
                "enable touchpad natural scrolling"
            );
        }
        // Keyboards and mice with extra keys also have pointer devices that never move it.
        if device.config_accel_is_available() {
            if let Some(profile) = self.pointer_settings.profile
                && let Err(error) = device.config_accel_set_profile(profile)
            {
                tracing::warn!(?error, "set pointer acceleration profile");
            }
            if let Some(speed) = self.pointer_settings.speed
                && let Err(error) = device.config_accel_set_speed(speed)
            {
                tracing::warn!(?error, "set pointer speed");
            }
        }
        if device.has_capability(smithay::reexports::input::DeviceCapability::TabletTool) {
            self.register_tablet(&TabletDescriptor::from(&device));
        }
        tracing::info!(
            device = device.name(),
            sysname = device.sysname(),
            pointer = device.has_capability(smithay::reexports::input::DeviceCapability::Pointer),
            keyboard = device.has_capability(smithay::reexports::input::DeviceCapability::Keyboard),
            touch = device.has_capability(smithay::reexports::input::DeviceCapability::Touch),
            tablet_tool = device.has_capability(smithay::reexports::input::DeviceCapability::TabletTool),
            acceleration = ?device.config_accel_profile(),
            speed = device.config_accel_speed(),
            tap_fingers,
            tap_enabled = device.config_tap_enabled(),
            tap_button_map = ?device.config_tap_button_map(),
            natural_scroll = device.config_scroll_natural_scroll_enabled(),
            "input device added"
        );
    }
}

/// Whether `name` is one of the virtual devices `OpenTabletDriver` creates: the artist-mode
/// `OpenTabletDriver Virtual Artist Tablet` and the absolute-mode `OpenTabletDriver Virtual
/// Tablet`.
pub(super) fn is_open_tablet_driver(name: &str) -> bool {
    name.starts_with("OpenTabletDriver Virtual ")
}

/// The smallest rectangle containing every area, or `None` when there are none.
pub(super) fn layout_bounds(areas: impl IntoIterator<Item = Rect>) -> Option<Rect> {
    let mut areas = areas.into_iter();
    let first = areas.next()?;
    let edges = |area: Rect| {
        (
            i64::from(area.x()),
            i64::from(area.y()),
            i64::from(area.x()) + i64::from(area.width()),
            i64::from(area.y()) + i64::from(area.height()),
        )
    };
    let (left, top, right, bottom) = areas.fold(edges(first), |bounds, area| {
        let (left, top, right, bottom) = edges(area);
        (
            bounds.0.min(left),
            bounds.1.min(top),
            bounds.2.max(right),
            bounds.3.max(bottom),
        )
    });
    Rect::new(
        i32::try_from(left).ok()?,
        i32::try_from(top).ok()?,
        u32::try_from(right - left).ok()?,
        u32::try_from(bottom - top).ok()?,
    )
    .ok()
}

fn extract_stylus_axes<E: TabletToolEvent<LibinputInputBackend>>(
    event: &E,
) -> crate::input::stylus::StylusAxes {
    crate::input::stylus::StylusAxes {
        pressure: event.pressure_has_changed().then(|| event.pressure()),
        distance: event.distance_has_changed().then(|| event.distance()),
        tilt: event.tilt_has_changed().then(|| event.tilt()),
        rotation: event.rotation_has_changed().then(|| event.rotation()),
        slider: event.slider_has_changed().then(|| event.slider_position()),
        wheel: event
            .wheel_has_changed()
            .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
    }
}
