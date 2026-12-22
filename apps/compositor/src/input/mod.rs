//! Input dispatch and interactive geometry run on the protocol owner, without frame timers.
pub(crate) mod actions;
pub(crate) mod keyboard_layouts;
pub(crate) mod pointer_constraints;
pub(crate) mod stylus;
pub(crate) mod touch;

use crate::{
    input::actions::Action,
    scene::{
        content_origin, content_size_matches, surface_geometry, title_height,
        window_content_viewport, window_geometry_origin,
    },
    state::State,
    window::tiling::TileDrag,
};
use floaters_core::{Placement, Rect, ResizeEdge, Snap, WindowId};
use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputEvent, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
            ProximityState, TabletToolButtonEvent, TabletToolEvent, TabletToolProximityEvent,
            TabletToolTipEvent, TabletToolTipState, TouchEvent,
        },
        libinput::LibinputInputBackend,
    },
    desktop::{PopupManager, WindowSurfaceType, utils::under_from_surface_tree},
    input::{
        keyboard::FilterResult,
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData,
            MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
        },
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
    wayland::tablet_manager::TabletDescriptor,
};
use std::time::Duration;

const RESTORE_DRAG_THRESHOLD: f64 = 8.0;
const DOUBLE_CLICK_INTERVAL_MS: u32 = 400;
/// How long a volume key is held before it repeats.
const KEY_REPEAT_DELAY: Duration = Duration::from_millis(400);
/// Time between repeats of a held volume key.
const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(80);

pub(crate) struct TitleBarClick {
    id: WindowId,
    position: Point<f64, Logical>,
    time: u32,
}

impl TitleBarClick {
    fn is_near(&self, position: Point<f64, Logical>) -> bool {
        let delta = position - self.position;
        delta.x.hypot(delta.y) < RESTORE_DRAG_THRESHOLD
    }
}

pub(crate) struct Interaction {
    pub(crate) id: WindowId,
    geometry: Rect,
    pointer: Point<f64, Logical>,
    placement: Placement,
    edge: Option<ResizeEdge>,
    source: InteractionSource,
    moved: bool,
}

impl Interaction {
    pub(crate) fn is_resizing(&self, id: WindowId) -> bool {
        self.id == id && self.edge.is_some()
    }

    pub(crate) fn is_moving(&self, id: WindowId) -> bool {
        self.id == id && self.edge.is_none()
    }

    /// The drag of a tiled window with the pointer at `position`, once it has moved further than a
    /// click does.
    fn tile_drag(&self, position: Point<f64, Logical>) -> Option<TileDrag> {
        (self.moved && self.edge.is_none() && matches!(self.placement, Placement::Snapped(_)))
            .then_some(TileDrag {
                id: self.id,
                grabbed: self.geometry,
                start: self.pointer,
                position,
            })
    }

    pub(crate) fn reanchor(&mut self, id: WindowId, geometry: Rect, pointer: Point<f64, Logical>) {
        if self.is_moving(id) {
            self.geometry = geometry;
            self.pointer = pointer;
        }
    }
}

#[derive(Clone, Copy)]
enum InteractionSource {
    Client,
    Compositor { button: u32 },
}

impl InteractionSource {
    fn button(self) -> u32 {
        match self {
            Self::Client => 0x110,
            Self::Compositor { button } => button,
        }
    }
}

/// Pointer grab held while the compositor owns a window move, resize, caption hold, or
/// secure-prompt move. Clears client pointer focus on install and drops all pointer events
/// until the compositor unsets it.
struct InteractionGrab {
    start_data: GrabStartData<State>,
}

impl PointerGrab<State> for InteractionGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        _event: &RelativeMotionEvent,
    ) {
    }

    fn button(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &ButtonEvent,
    ) {
    }

    fn axis(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _details: AxisFrame,
    ) {
    }

    fn frame(&mut self, _data: &mut State, _handle: &mut PointerInnerHandle<'_, State>) {}

    fn gesture_swipe_begin(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GestureSwipeBeginEvent,
    ) {
    }

    fn gesture_swipe_update(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GestureSwipeUpdateEvent,
    ) {
    }

    fn gesture_swipe_end(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GestureSwipeEndEvent,
    ) {
    }

    fn gesture_pinch_begin(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GesturePinchBeginEvent,
    ) {
    }

    fn gesture_pinch_update(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GesturePinchUpdateEvent,
    ) {
    }

    fn gesture_pinch_end(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GesturePinchEndEvent,
    ) {
    }

    fn gesture_hold_begin(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GestureHoldBeginEvent,
    ) {
    }

    fn gesture_hold_end(
        &mut self,
        _data: &mut State,
        _handle: &mut PointerInnerHandle<'_, State>,
        _event: &GestureHoldEndEvent,
    ) {
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut State) {}
}

pub(crate) enum SurfaceTarget {
    Surface {
        focus: (WlSurface, Point<f64, Logical>),
        window: Option<WindowId>,
    },
    Decoration(WindowId, crate::window::decorations::Hit),
}

fn caption_hover_from(target: Option<&SurfaceTarget>) -> Option<(WindowId, Action)> {
    match target {
        Some(SurfaceTarget::Decoration(id, crate::window::decorations::Hit::Caption(action))) => {
            Some((*id, *action))
        }
        _ => None,
    }
}

/// The shortcut for a key. Locking also works on layouts whose L key types another script.
fn key_action(
    modifiers: &smithay::input::keyboard::ModifiersState,
    key: &smithay::input::keyboard::KeysymHandle<'_>,
) -> Option<Action> {
    crate::input::actions::shortcut(modifiers, key.modified_sym().raw()).or_else(|| {
        key.raw_latin_sym_or_raw_current_sym()
            .and_then(|symbol| crate::input::actions::shortcut(modifiers, symbol.raw()))
            .filter(|action| *action == Action::Lock)
    })
}

pub(crate) fn resize_edge(edge: xdg_toplevel::ResizeEdge) -> Option<ResizeEdge> {
    match edge {
        xdg_toplevel::ResizeEdge::Top => Some(ResizeEdge::Top),
        xdg_toplevel::ResizeEdge::Bottom => Some(ResizeEdge::Bottom),
        xdg_toplevel::ResizeEdge::Left => Some(ResizeEdge::Left),
        xdg_toplevel::ResizeEdge::Right => Some(ResizeEdge::Right),
        xdg_toplevel::ResizeEdge::TopLeft => Some(ResizeEdge::TopLeft),
        xdg_toplevel::ResizeEdge::TopRight => Some(ResizeEdge::TopRight),
        xdg_toplevel::ResizeEdge::BottomLeft => Some(ResizeEdge::BottomLeft),
        xdg_toplevel::ResizeEdge::BottomRight => Some(ResizeEdge::BottomRight),
        _ => None,
    }
}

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
                self.keyboard_input(event.key_code(), event.state(), event.time_msec());
            }
            InputEvent::PointerMotion { event } => {
                self.reveal_pointer();
                let now = std::time::Duration::from_micros(self.clock.now().as_micros());
                self.pointer_sample = Some(std::time::Duration::from_micros(event.time()));
                self.latency.record(
                    crate::frame::latency::Metric::InputDispatch,
                    now.saturating_sub(self.pointer_sample.expect("input timestamp set")),
                );
                let delta = event.delta();
                tracing::trace!(dx = delta.x, dy = delta.y, "native pointer motion");
                self.relative_motion(&RelativeMotionEvent {
                    delta,
                    delta_unaccel: event.delta_unaccel(),
                    utime: event.time(),
                });
                self.motion(self.pointer_location + delta, event.time_msec());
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
                if !self.is_locked()
                    && (self.recovery_prompt.is_some()
                        || self.screenshot.is_some()
                        || self.is_window_operation_active())
                {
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

    fn record_input_dispatch(&mut self, event_time_usec: u64) {
        let now = std::time::Duration::from_micros(self.clock.now().as_micros());
        let sample = std::time::Duration::from_micros(event_time_usec);
        self.pointer_sample = Some(sample);
        self.latency.record(
            crate::frame::latency::Metric::InputDispatch,
            now.saturating_sub(sample),
        );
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
        let mut areas = self.output_areas().into_iter().map(|(_, area)| area);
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
        if device.has_capability(smithay::reexports::input::DeviceCapability::Pointer) {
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

    /// Handles a key from any backend: runs shortcuts and forwards the rest to clients.
    ///
    /// XKB turns Caps Lock on when its key goes down but off only when it comes back up. A press
    /// that turns it off is therefore followed by its release right away, and the real release is
    /// dropped. Clients and Xwayland run their own XKB state, so they see the same early release.
    #[expect(
        clippy::too_many_lines,
        reason = "the keyboard filter and its shortcut, tap and modal handling share one closure"
    )]
    pub(crate) fn keyboard_input(
        &mut self,
        keycode: smithay::backend::input::Keycode,
        state: KeyState,
        time: u32,
    ) {
        if self.early_releases.remove(&keycode) && state == KeyState::Released {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.record_input_serial(
            serial,
            keyboard.current_focus().and_then(|focus| {
                smithay::wayland::seat::WaylandFocus::wl_surface(&focus)
                    .map(std::borrow::Cow::into_owned)
            }),
        );
        let suppressed = state == KeyState::Released && self.shortcut_keys.remove(&keycode);
        let tapped_super = state == KeyState::Released && self.super_tap == Some(keycode);
        if state == KeyState::Released {
            self.super_tap = None;
        }
        // The lock screen or a secure prompt gets every key; whatever waits beneath gets none.
        let locked = self.is_locked();
        let isolated = locked || self.secure.is_active();
        let modal = !isolated && (self.recovery_prompt.is_some() || self.confirm.is_some());
        let shooting = !isolated && self.screenshot.is_some();
        let mut screenshot_cancel = false;
        let exit_prompt = self.exit_prompt_open();
        let card = self.confirm.is_some() && !exit_prompt;
        let mut wait = false;
        let mut confirm_exit = false;
        let mut card_choice = None;
        let mut configuration_recovery = false;
        let switcher_open = self.switcher.is_open();
        let mut switcher_key = None;
        let layouts_open = self.keyboard_layouts.is_open();
        let mut layout_key = None;
        let mut volume_key = false;
        let caps_was_on = keyboard.modifier_state().caps_lock;
        let mut turns_caps_off = false;
        let action = keyboard.input(
            self,
            keycode,
            state,
            serial,
            time,
            |data, modifiers, key| {
                if state == KeyState::Released {
                    return if suppressed {
                        FilterResult::Intercept(None)
                    } else {
                        FilterResult::Forward
                    };
                }
                turns_caps_off = caps_was_on
                    && key.modified_sym().raw() == smithay::input::keyboard::keysyms::KEY_Caps_Lock;
                if isolated {
                    // Only VT and keyboard layout switching work over the lock screen or a
                    // prompt, and locking over a prompt; every other key goes to the lock
                    // screen or the prompt, which holds keyboard focus.
                    let action = key_action(modifiers, &key);
                    if matches!(action, Some(Action::SwitchVt(_))) && data.native_session.is_some()
                        || !locked && action == Some(Action::Lock)
                    {
                        return FilterResult::Intercept(action);
                    }
                    if data.keyboard_layouts.switchable() {
                        layout_key = key.raw_code().raw().checked_sub(8).and_then(|evdev| {
                            crate::input::keyboard_layouts::SwitcherKey::classify(
                                modifiers,
                                evdev,
                                key.modified_sym().raw(),
                                layouts_open,
                            )
                        });
                        if layout_key.is_some() {
                            return FilterResult::Intercept(None);
                        }
                    }
                    data.super_tap = None;
                    return FilterResult::Forward;
                }
                if crate::input::actions::is_recovery_shortcut(modifiers, key.modified_sym().raw())
                {
                    configuration_recovery = true;
                    return FilterResult::Intercept(None);
                }
                // The volume keys work over everything but a secure prompt.
                // XKB keycodes are evdev codes offset by 8.
                let volume = key
                    .raw_code()
                    .raw()
                    .checked_sub(8)
                    .and_then(crate::input::actions::volume_shortcut)
                    .filter(|_| data.taskbar_mapped());
                if volume.is_some() {
                    data.super_tap = None;
                    volume_key = true;
                    return FilterResult::Intercept(volume);
                }
                let action = key_action(modifiers, &key).filter(|action| {
                    !matches!(action, Action::SwitchVt(_)) || data.native_session.is_some()
                });
                let action = action
                    .filter(|action| !matches!(action, Action::Shell(_)) || data.taskbar_mapped())
                    .or_else(|| {
                        data.taskbar_mapped()
                            .then(|| {
                                // XKB keycodes are evdev codes offset by 8.
                                let evdev = key.raw_code().raw().checked_sub(8)?;
                                crate::input::actions::digit_shortcut(modifiers, evdev)
                            })
                            .flatten()
                    });
                // A tap only counts when Super went down alone and nothing else interrupts it.
                data.super_tap = (state == KeyState::Pressed
                    && !modal
                    && !switcher_open
                    && matches!(
                        key.modified_sym().raw(),
                        smithay::input::keyboard::keysyms::KEY_Super_L
                            | smithay::input::keyboard::keysyms::KEY_Super_R
                    )
                    && !(modifiers.ctrl || modifiers.alt || modifiers.shift)
                    && data.super_tap.is_none()
                    && data.shortcut_keys.is_empty())
                .then_some(keycode);
                if modal {
                    if matches!(
                        action,
                        Some(Action::Exit | Action::SwitchVt(_) | Action::Lock)
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    let symbol = key.modified_sym().raw();
                    if card {
                        card_choice = match symbol {
                            smithay::input::keyboard::keysyms::KEY_Escape => {
                                Some(crate::overlays::confirm::Choice::Revert)
                            }
                            smithay::input::keyboard::keysyms::KEY_Return
                            | smithay::input::keyboard::keysyms::KEY_KP_Enter => {
                                Some(crate::overlays::confirm::Choice::Keep)
                            }
                            _ => None,
                        };
                    } else if exit_prompt {
                        wait = symbol == smithay::input::keyboard::keysyms::KEY_Escape;
                        confirm_exit = matches!(
                            symbol,
                            smithay::input::keyboard::keysyms::KEY_Return
                                | smithay::input::keyboard::keysyms::KEY_KP_Enter
                        );
                    } else {
                        wait = matches!(
                            symbol,
                            smithay::input::keyboard::keysyms::KEY_Escape
                                | smithay::input::keyboard::keysyms::KEY_Return
                        );
                    }
                    return FilterResult::Intercept(None);
                }
                if shooting {
                    if matches!(
                        action,
                        Some(Action::Exit | Action::SwitchVt(_) | Action::Lock)
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    screenshot_cancel =
                        key.modified_sym().raw() == smithay::input::keyboard::keysyms::KEY_Escape;
                    return FilterResult::Intercept(None);
                }
                if switcher_open {
                    if matches!(
                        action,
                        Some(
                            Action::Exit
                                | Action::SwitchVt(_)
                                | Action::Lock
                                | Action::Workspace(_)
                                | Action::Screenshot
                        )
                    ) {
                        return FilterResult::Intercept(action);
                    }
                    switcher_key = Some((key.modified_sym().raw(), modifiers.shift));
                    return FilterResult::Intercept(None);
                }
                if layouts_open || data.keyboard_layouts.switchable() {
                    if layouts_open
                        && matches!(
                            action,
                            Some(Action::Exit | Action::SwitchVt(_) | Action::Lock)
                        )
                    {
                        return FilterResult::Intercept(action);
                    }
                    // XKB keycodes are evdev codes offset by 8.
                    layout_key = key.raw_code().raw().checked_sub(8).and_then(|evdev| {
                        crate::input::keyboard_layouts::SwitcherKey::classify(
                            modifiers,
                            evdev,
                            key.modified_sym().raw(),
                            layouts_open,
                        )
                    });
                    if layout_key.is_some() {
                        return FilterResult::Intercept(None);
                    }
                }
                action.map_or(FilterResult::Forward, |action| {
                    FilterResult::Intercept(Some(action))
                })
            },
        );
        if configuration_recovery {
            self.shortcut_keys.insert(keycode);
            if let Some(config) = &mut self.config {
                config.request_emergency_reset();
            }
        }
        if (modal || shooting) && state == KeyState::Pressed {
            self.shortcut_keys.insert(keycode);
        }
        if screenshot_cancel && state == KeyState::Pressed {
            self.cancel_screenshot();
        }
        if let Some((symbol, shift)) = switcher_key {
            self.shortcut_keys.insert(keycode);
            self.switcher_key(symbol, shift);
        }
        if let Some(key) = layout_key {
            self.shortcut_keys.insert(keycode);
            self.keyboard_layout_key(key);
        }
        if wait {
            self.recovery_wait();
        }
        if confirm_exit {
            self.confirm_exit();
        }
        if state == KeyState::Pressed
            && let Some(choice) = card_choice
        {
            self.confirm_choice(choice);
        }
        if state == KeyState::Pressed
            && let Some(Some(action)) = action
        {
            self.shortcut_keys.insert(keycode);
            if volume_key {
                self.repeat_while_held(keycode, action);
            }
            self.apply_action(action, None);
        }
        if !keyboard.modifier_state().alt {
            self.finish_switcher(true);
        }
        if !keyboard.modifier_state().logo {
            self.finish_keyboard_layout(true);
        }
        if tapped_super && self.taskbar_mapped() {
            self.publish_super_tap();
        }
        if turns_caps_off {
            self.keyboard_input(keycode, KeyState::Released, time);
            self.early_releases.insert(keycode);
        }
    }

    /// Runs `action` again and again until `keycode` is released or another volume key takes over.
    fn repeat_while_held(&mut self, keycode: smithay::backend::input::Keycode, action: Action) {
        if let Some(token) = self.key_repeat.take() {
            self.handle.remove(token);
        }
        let timer = Timer::from_duration(KEY_REPEAT_DELAY);
        match self.handle.insert_source(timer, move |_, (), state| {
            if !state.shortcut_keys.contains(&keycode) {
                state.key_repeat = None;
                return TimeoutAction::Drop;
            }
            state.apply_action(action, None);
            TimeoutAction::ToDuration(KEY_REPEAT_INTERVAL)
        }) {
            Ok(token) => self.key_repeat = Some(token),
            Err(error) => {
                tracing::warn!(error = ?error.error, "register volume key repeat timer");
            }
        }
    }

    pub(crate) fn release_keyboard_input(&mut self) {
        self.super_tap = None;
        self.finish_switcher(false);
        self.finish_keyboard_layout(false);
        if let Some(keyboard) = self.seat.get_keyboard() {
            let time = self.clock.now().as_millis();
            for keycode in keyboard.pressed_keys() {
                self.keyboard_input(keycode, KeyState::Released, time);
            }
        }
        self.shortcut_keys.clear();
        self.early_releases.clear();
    }
    pub(crate) fn caption_hover(&self) -> Option<(WindowId, Action)> {
        caption_hover_from(self.pointer_target().as_ref())
    }
    pub(crate) fn pointer_focus(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        match self.pointer_target()? {
            SurfaceTarget::Surface { focus, .. } => Some(focus),
            SurfaceTarget::Decoration(..) => None,
        }
    }

    fn pointer_target(&self) -> Option<SurfaceTarget> {
        self.target_at(self.pointer_location)
    }

    pub(crate) fn target_at(&self, position: Point<f64, Logical>) -> Option<SurfaceTarget> {
        if self.is_locked() {
            return self.lock_target_at(position);
        }
        if self.secure.is_active() {
            return self.secure_target_at(position);
        }
        if self.recovery_prompt.is_some()
            || self.confirm.is_some()
            || self.switcher.is_open()
            || self.screenshot.is_some()
        {
            return None;
        }
        if let Some(focus) = self.layer_focus_at(position, true) {
            return Some(SurfaceTarget::Surface {
                focus,
                window: None,
            });
        }
        if let Some(focus) = self.x11_popup_focus_at(position) {
            return Some(SurfaceTarget::Surface {
                focus,
                window: None,
            });
        }
        let dragged_toplevel = self.dragged_toplevel();
        let now = std::time::Instant::now();
        for window in self
            .policy
            .windows()
            .rev()
            .filter(|window| self.policy.is_visible(window.id()))
            .filter(|window| dragged_toplevel != Some(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            if !self.tracked_popups.is_empty()
                && let Some(focus) = window_popup_at(managed, window, position)
            {
                return Some(SurfaceTarget::Surface {
                    focus,
                    window: Some(window.id()),
                });
            }
            let viewport = window_content_viewport(&self.animations, managed, window, now);
            let (rect, window_point) =
                self.animations
                    .input_coordinates(window.id(), window.geometry(), position, now);
            // Input margins that clients keep around their geometry would cover the next tile's edge.
            if matches!(
                window.placement(),
                Placement::Maximized | Placement::Snapped(_)
            ) && !rect.contains(window_point.x, window_point.y)
            {
                continue;
            }
            let origin = content_origin(managed, rect, window.placement());
            if let Some(hit) = self.decoration_at(window, managed, rect, window_point) {
                return Some(SurfaceTarget::Decoration(window.id(), hit));
            }
            if viewport.is_some()
                || window.placement() == floaters_core::Placement::Maximized
                || !content_size_matches(managed, rect, window.placement())
            {
                if !rect.contains(window_point.x, window_point.y) {
                    continue;
                }
                let content = surface_geometry(managed.surface.wl_surface());
                if !content.to_f64().contains(window_point - origin.to_f64()) {
                    return None;
                }
            }
            if let Some((surface, location)) = under_from_surface_tree(
                managed.surface.wl_surface(),
                window_point,
                origin,
                WindowSurfaceType::ALL,
            ) {
                return Some(SurfaceTarget::Surface {
                    focus: (surface, position - (window_point - location.to_f64())),
                    window: Some(window.id()),
                });
            }
            if rect.contains(window_point.x, window_point.y) {
                return None;
            }
        }
        self.layer_focus_at(position, false)
            .map(|focus| SurfaceTarget::Surface {
                focus,
                window: None,
            })
    }

    /// What the compositor owns at `point` of a window drawn at `rect`. Clients aren't told which
    /// of their tiled edges can move, so the edges between tiles belong to the compositor whoever
    /// draws the decorations.
    fn decoration_at(
        &self,
        window: &floaters_core::Window,
        managed: &crate::state::ManagedWindow,
        rect: Rect,
        point: Point<f64, Logical>,
    ) -> Option<crate::window::decorations::Hit> {
        if self.pointer_constraint.is_some() {
            return None;
        }
        let placement = window.placement();
        if matches!(placement, Placement::Snapped(_))
            && let Some(edge) = crate::window::decorations::border_edge(rect, point.x, point.y)
                .and_then(|edge| self.policy.resizable_edge(window.id(), edge))
        {
            return Some(crate::window::decorations::Hit::Resize(edge));
        }
        let title = title_height(&managed.surface, placement);
        crate::window::decorations::hit(rect, placement, title, point.x, point.y)
    }

    /// The target of a touch or stylus press at `position`.
    ///
    /// Fingers and pens are less precise than a mouse, so floating windows also resize from an
    /// invisible band outside their edges, and server-side borders resize diagonally further
    /// from each corner. The band of a window yields to anything stacked above it.
    pub(crate) fn coarse_target_at(&self, position: Point<f64, Logical>) -> Option<SurfaceTarget> {
        if self.is_locked() {
            return self.lock_target_at(position);
        }
        if self.secure.is_active() {
            return self.secure_target_at(position);
        }
        let target = self.target_at(position);
        let now = std::time::Instant::now();
        match target {
            Some(SurfaceTarget::Decoration(id, crate::window::decorations::Hit::Resize(edge))) => {
                let edge = self
                    .policy
                    .window(id)
                    .and_then(|window| {
                        let (rect, point) =
                            self.animations
                                .input_coordinates(id, window.geometry(), position, now);
                        crate::window::decorations::coarse_edge(rect, point.x, point.y)
                            .and_then(|edge| self.policy.resizable_edge(id, edge))
                    })
                    .unwrap_or(edge);
                return Some(SurfaceTarget::Decoration(
                    id,
                    crate::window::decorations::Hit::Resize(edge),
                ));
            }
            Some(SurfaceTarget::Decoration(..)) => return target,
            Some(SurfaceTarget::Surface { .. }) | None => {}
        }
        if self.recovery_prompt.is_some()
            || self.switcher.is_open()
            || self.screenshot.is_some()
            || self.layer_focus_at(position, true).is_some()
            || self.x11_popup_focus_at(position).is_some()
        {
            return target;
        }
        let dragged_toplevel = self.dragged_toplevel();
        for window in self
            .policy
            .windows()
            .rev()
            .filter(|window| self.policy.is_visible(window.id()))
            .filter(|window| dragged_toplevel != Some(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            let (rect, point) =
                self.animations
                    .input_coordinates(window.id(), window.geometry(), position, now);
            if rect.contains(point.x, point.y)
                || (!self.tracked_popups.is_empty()
                    && window_popup_at(managed, window, position).is_some())
            {
                break;
            }
            if window.placement() == Placement::Floating
                && let Some(edge) = crate::window::decorations::coarse_edge(rect, point.x, point.y)
            {
                return Some(SurfaceTarget::Decoration(
                    window.id(),
                    crate::window::decorations::Hit::Resize(edge),
                ));
            }
        }
        target
    }

    pub(crate) fn surface_origin_for(&self, target: &WlSurface) -> Option<Point<f64, Logical>> {
        let mut offset: Point<i32, Logical> = (0, 0).into();
        let mut root = target.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            let delta = smithay::wayland::compositor::with_states(&root, |states| {
                states
                    .cached_state
                    .get::<smithay::wayland::compositor::SubsurfaceCachedState>()
                    .current()
                    .location
            });
            offset += delta;
            root = parent;
        }
        if self.is_locked() {
            return self
                .lock_surface_origin(&root)
                .map(|origin| origin + offset.to_f64());
        }
        if let Some(origin) = self.layer_surface_origin(&root) {
            return Some(origin + offset.to_f64());
        }
        if let Some(popup) = self
            .xwayland
            .popups
            .iter()
            .find(|popup| popup.surface == root && popup.visible(&self.policy, &self.windows))
        {
            return Some((popup.location() + offset).to_f64());
        }
        for window in self
            .policy
            .windows()
            .filter(|window| self.policy.is_visible(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            let now = std::time::Instant::now();
            let (rect, _) = self.animations.input_coordinates(
                window.id(),
                window.geometry(),
                (0.0, 0.0).into(),
                now,
            );
            let origin = content_origin(managed, rect, window.placement());
            if managed.surface.wl_surface() == &root {
                return Some((origin + offset).to_f64());
            }
            if !self.tracked_popups.is_empty() {
                let popup_origin = window_geometry_origin(managed, rect, window.placement());
                for (popup, popup_offset) in
                    PopupManager::popups_for_surface(managed.surface.wl_surface())
                {
                    if popup.wl_surface() == &root {
                        return Some(
                            (popup_origin + popup_offset - popup.geometry().loc + offset).to_f64(),
                        );
                    }
                }
            }
        }
        None
    }

    fn x11_popup_focus_at(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.xwayland
            .popups
            .iter()
            .rev()
            .filter(|popup| popup.visible(&self.policy, &self.windows))
            .find_map(|popup| {
                under_from_surface_tree(
                    &popup.surface,
                    position,
                    popup.location(),
                    WindowSurfaceType::ALL,
                )
                .map(|(surface, location)| (surface, location.to_f64()))
            })
    }

    pub(crate) fn update_pointer_cursor(&mut self) {
        self.update_pointer_cursor_with(None);
    }

    #[expect(
        clippy::option_option,
        reason = "None means compute target on demand; Some(target) reuses the caller's hit test"
    )]
    fn update_pointer_cursor_with(&mut self, known_target: Option<Option<&SurfaceTarget>>) {
        if self
            .popup_grab
            .as_ref()
            .is_some_and(smithay::desktop::PopupGrab::has_ended)
        {
            self.popup_grab = None;
        }
        let invalid_interaction = self.interaction.as_ref().is_some_and(|interaction| {
            !self.policy.is_visible(interaction.id)
                || self
                    .policy
                    .window(interaction.id)
                    .is_none_or(|window| window.placement() != interaction.placement)
        });
        let hidden_grab = self
            .pointer_grab_window()
            .is_some_and(|id| !self.policy.is_visible(id));
        let hidden_caption = self
            .caption_grab
            .is_some_and(|(id, _)| !self.policy.is_visible(id));
        if invalid_interaction || hidden_grab || hidden_caption {
            self.cancel_pointer_input();
        }
        if self
            .title_bar_click
            .as_ref()
            .is_some_and(|click| !self.policy.is_visible(click.id))
        {
            self.title_bar_click = None;
        }
        self.cursor_override = self.compositor_cursor_with(known_target);
        self.update_cursor();
    }

    /// Whether the compositor owns an interactive window move, resize, caption hold, or
    /// secure-prompt drag, so clients must not receive cursor updates.
    pub(crate) fn is_window_operation_active(&self) -> bool {
        self.interaction.is_some()
            || self.caption_grab.is_some()
            || self.secure.is_dragging()
            || self.touch.is_dragging()
    }

    /// Replaces any client pointer grab with a compositor-owned grab that clears pointer
    /// focus, drops stylus tablet focus, and lifts client touch points.
    pub(crate) fn install_interaction_grab(&mut self, button: u32, location: Point<f64, Logical>) {
        if let Some(pointer) = self.seat.get_pointer() {
            if pointer
                .current_focus()
                .is_some_and(|surface| self.is_x11_surface(&surface))
            {
                self.grab_x11_pointer();
            }
            pointer.set_grab(
                self,
                InteractionGrab {
                    start_data: GrabStartData {
                        focus: None,
                        button,
                        location,
                    },
                },
                SERIAL_COUNTER.next_serial(),
                Focus::Clear,
            );
        }
        self.clear_stylus_tablet_focus();
        self.lift_client_touches();
    }

    /// Drops ungrabbed pointer focus when a non-pointer drag (such as touch) takes over, so
    /// resting hover does not deliver motion while a window or prompt moves.
    pub(crate) fn clear_pointer_focus_if_ungrabbed(&mut self) {
        if let Some(pointer) = self.seat.get_pointer()
            && !pointer.is_grabbed()
            && let Some(surface) = pointer.current_focus()
        {
            if self.is_x11_surface(&surface) {
                self.grab_x11_pointer();
            }
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: self.pointer_location,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: self.clock.now().as_millis(),
                },
            );
            pointer.frame(self);
        }
    }

    /// Releases the compositor interaction grab without sending synthetic button releases to
    /// clients that already lost focus, while keeping Smithay's pressed-button list in sync.
    pub(crate) fn finish_interaction_grab(&mut self, button: u32, time: u32) {
        let was_tracked = self.pointer_buttons.remove(&button);
        let lingering: Vec<u32> = std::mem::take(&mut self.pointer_buttons)
            .into_iter()
            .collect();
        if let Some(pointer) = self.seat.get_pointer() {
            if was_tracked {
                pointer.button(
                    self,
                    &ButtonEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                        button,
                        state: ButtonState::Released,
                    },
                );
            }
            for other in &lingering {
                pointer.button(
                    self,
                    &ButtonEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                        button: *other,
                        state: ButtonState::Released,
                    },
                );
            }
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        self.release_x11_pointer_grab(true);
        self.consumed_buttons.extend(lingering);
    }

    /// A button in secure mode: it reaches the prompt when the pointer is over it, and nothing
    /// otherwise. No window, decoration or popup reacts.
    fn secure_button(&mut self, button: u32, state: ButtonState, time: u32) {
        if self.secure.is_moving() {
            match state {
                ButtonState::Pressed => {
                    self.consumed_buttons.insert(button);
                }
                ButtonState::Released => {
                    if self.pointer_buttons.remove(&button)
                        && let Some(pointer) = self.seat.get_pointer()
                    {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                serial: SERIAL_COUNTER.next_serial(),
                                time,
                                button,
                                state,
                            },
                        );
                    }
                    if self.pointer_buttons.is_empty() {
                        self.end_prompt_move(time);
                    }
                }
            }
            return;
        }
        if self.secure.is_dragging() {
            if state == ButtonState::Pressed {
                self.consumed_buttons.insert(button);
            }
            return;
        }
        self.isolated_button(button, state, time);
    }

    /// A button while the session is locked: it reaches the lock surface beneath the pointer,
    /// which also gets keyboard focus, and nothing otherwise.
    fn lock_button(&mut self, button: u32, state: ButtonState, time: u32) {
        if state == ButtonState::Pressed
            && let Some((surface, _)) = self.pointer_focus()
        {
            self.lock_surface_pressed(&surface);
        }
        self.isolated_button(button, state, time);
    }

    /// Sends a button to the surface beneath the pointer alone. No window, decoration or popup
    /// reacts.
    fn isolated_button(&mut self, button: u32, state: ButtonState, time: u32) {
        self.motion(self.pointer_location, time);
        let changed = match state {
            ButtonState::Pressed => self.pointer_buttons.insert(button),
            ButtonState::Released => self.pointer_buttons.remove(&button),
        };
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if !changed {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        pointer.button(
            self,
            &ButtonEvent {
                serial,
                time,
                button,
                state,
            },
        );
        pointer.frame(self);
    }

    pub(crate) fn cancel_pointer_input(&mut self) {
        if let Some(interaction) = self.interaction.take() {
            self.set_resizing(interaction.id, false);
            self.return_tile(interaction.id);
            self.mark_ipc_dirty();
        }
        if self.animations.tiling_preview.take().is_some() {
            self.request_redraw();
        }
        self.caption_grab = None;
        self.title_bar_click = None;
        self.release_pointer_constraint();
        if let Some(mut grab) = self.popup_grab.take() {
            grab.ungrab(smithay::desktop::PopupUngrabStrategy::All);
        }
        if let Some(pointer) = self.seat.get_pointer() {
            let serial = SERIAL_COUNTER.next_serial();
            let time = self.clock.now().as_millis();
            // Clear drag-and-drop targets before releasing buttons so interruption cannot perform a drop.
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: self.pointer_location,
                    serial,
                    time,
                },
            );
            for button in std::mem::take(&mut self.pointer_buttons) {
                pointer.button(
                    self,
                    &ButtonEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                        button,
                        state: ButtonState::Released,
                    },
                );
            }
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
            pointer.frame(self);
        }
        self.release_x11_pointer_grab(false);
        self.cursor_override = Some(CursorIcon::Default);
        self.update_cursor();
    }

    fn pointer_grab_window(&self) -> Option<WindowId> {
        let pointer = self.seat.get_pointer()?;
        let (mut surface, _) = pointer.grab_start_data()?.focus?;
        while let Some(parent) = smithay::wayland::compositor::get_parent(&surface) {
            surface = parent;
        }
        self.window_id(&surface)
    }

    pub(crate) fn cancel_window_pointer_input(&mut self, id: WindowId) {
        if self
            .title_bar_click
            .as_ref()
            .is_some_and(|click| click.id == id)
        {
            self.title_bar_click = None;
        }
        if self.interaction.as_ref().is_some_and(|grab| grab.id == id)
            || self.caption_grab.is_some_and(|(target, _)| target == id)
            || self.pointer_grab_window() == Some(id)
        {
            self.cancel_pointer_input();
        }
    }

    /// Compositor-owned cursor overrides that outrank drag-and-drop and need no pointer lock.
    pub(crate) fn high_priority_cursor_override(&self) -> Option<CursorIcon> {
        if self.screenshot.is_some() {
            return Some(CursorIcon::Crosshair);
        }
        if self.secure.is_moving() {
            return Some(CursorIcon::Grabbing);
        }
        self.interaction.as_ref().map(|interaction| {
            interaction.edge.map_or(
                CursorIcon::Grabbing,
                crate::window::decorations::resize_cursor,
            )
        })
    }

    #[expect(
        clippy::option_option,
        reason = "None means compute target on demand; Some(target) reuses the caller's hit test"
    )]
    fn compositor_cursor_with(
        &self,
        known_target: Option<Option<&SurfaceTarget>>,
    ) -> Option<CursorIcon> {
        if let Some(icon) = self.high_priority_cursor_override() {
            return Some(icon);
        }
        match self.dnd_cursor {
            crate::state::DndCursor::Grabbing => return Some(CursorIcon::Grabbing),
            crate::state::DndCursor::Hidden => return None,
            crate::state::DndCursor::Inactive => {}
        }
        if self.caption_grab.is_some() {
            return Some(CursorIcon::Default);
        }
        if self
            .seat
            .get_pointer()
            .is_some_and(|pointer| pointer.is_grabbed())
        {
            return None;
        }
        let computed;
        let target = if let Some(target) = known_target {
            target
        } else {
            computed = self.pointer_target();
            computed.as_ref()
        };
        match target {
            Some(SurfaceTarget::Decoration(_, hit)) => Some(hit.cursor()),
            Some(SurfaceTarget::Surface { .. }) => None,
            None => Some(CursorIcon::Default),
        }
    }

    pub(crate) fn surface_origin(&self, surface: &WlSurface) -> Option<Point<f64, Logical>> {
        self.pointer_focus()
            .filter(|(focused, _)| focused == surface)
            .map(|(_, origin)| origin)
    }

    pub(crate) fn motion(&mut self, position: Point<f64, Logical>, time: u32) {
        if !position.x.is_finite() || !position.y.is_finite() {
            return;
        }
        let dragging = self.interaction.is_some() || self.secure.is_moving();
        if !dragging || self.pointer_constraint.is_some() {
            self.sync_pointer_constraint();
        }
        let Some(position) = self.constrained_pointer_position(position) else {
            if let Some(pointer) = self.seat.get_pointer() {
                pointer.frame(self);
            }
            return;
        };
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        let old_caption = self.last_caption_hover;
        let old_cursor =
            crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location);
        self.pointer_location = position;
        self.switcher_motion();
        self.screenshot_motion();
        if self
            .title_bar_click
            .as_ref()
            .is_some_and(|click| !click.is_near(position))
        {
            self.title_bar_click = None;
        }
        self.update_interaction();
        self.update_toplevel_drag();
        self.update_prompt_move();
        let dragging = self.interaction.is_some() || self.secure.is_moving();
        // Resolve surface hit-testing once per motion event and share it across pointer focus,
        // compositor cursor selection, and caption hover tracking. During an active window or
        // prompt drag, focus is always None, cursor is fixed by the drag, and captions don't hover.
        let target = if dragging {
            None
        } else {
            self.pointer_target()
        };
        if let Some(pointer) = self.seat.get_pointer() {
            let focus = if dragging || self.is_window_operation_active() {
                None
            } else {
                match &target {
                    Some(SurfaceTarget::Surface { focus, .. }) => Some(focus.clone()),
                    Some(SurfaceTarget::Decoration(..)) | None => None,
                }
            };
            pointer.motion(
                self,
                focus,
                &MotionEvent {
                    location: self.pointer_location,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            pointer.frame(self);
        }
        if !dragging || self.pointer_constraint.is_some() {
            self.sync_pointer_constraint();
        }
        self.update_pointer_cursor_with(Some(target.as_ref()));
        self.request_cursor_update(old_cursor);
        let new_caption = caption_hover_from(target.as_ref());
        self.last_caption_hover = new_caption;
        if old_caption != new_caption {
            self.request_redraw();
        }
    }

    pub(crate) fn relative_motion(&mut self, event: &RelativeMotionEvent) {
        if !event.delta.x.is_finite()
            || !event.delta.y.is_finite()
            || !event.delta_unaccel.x.is_finite()
            || !event.delta_unaccel.y.is_finite()
            || self.is_window_operation_active()
        {
            return;
        }
        self.sync_pointer_constraint();
        if let Some(pointer) = self.seat.get_pointer() {
            let focus = self.pointer_motion_focus();
            pointer.relative_motion(self, focus, event);
        }
    }

    fn nearest_output_area(&self, position: Point<f64, Logical>) -> Option<Rect> {
        #[cfg(test)]
        if let Some((_, area)) = self.test_output_area {
            return Some(area);
        }
        let mut best: Option<(f64, Rect)> = None;
        let mut consider = |area: Rect| {
            let dist = distance(position, area);
            if best.is_none_or(|(best_dist, _)| dist.total_cmp(&best_dist).is_lt()) {
                best = Some((dist, area));
            }
        };
        if let Some(backend) = &self.backend {
            for (_, area) in backend.areas() {
                consider(area);
            }
        } else if let Some(headless) = &self.headless {
            for (_, area) in headless.areas() {
                consider(area);
            }
        } else if let Some(nested) = &self.nested {
            consider(nested.area());
        }
        best.map(|(_, area)| area)
    }

    pub(crate) fn clamp_pointer_position(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        if !position.x.is_finite() || !position.y.is_finite() {
            return None;
        }
        let area = self.nearest_output_area(position)?;
        Some(
            (
                position.x.clamp(
                    f64::from(area.x()),
                    f64::from(area.x()) + f64::from(area.width()) - 1.0,
                ),
                position.y.clamp(
                    f64::from(area.y()),
                    f64::from(area.y()) + f64::from(area.height()) - 1.0,
                ),
            )
                .into(),
        )
    }

    pub(crate) fn pointer_motion_focus(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        if self.is_window_operation_active() {
            None
        } else {
            self.pointer_focus()
        }
    }

    /// Handles a button press or release while a caption hold, window drag/resize, or touch drag
    /// owns pointer input. Returns `true` when the event was consumed.
    fn interaction_button(
        &mut self,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        button: u32,
        state: ButtonState,
        serial: Serial,
        time: u32,
    ) -> bool {
        if button == 0x110
            && state == ButtonState::Released
            && let Some((id, action)) = self.caption_grab.take()
        {
            self.finish_interaction_grab(button, time);
            if matches!(self.pointer_target(), Some(SurfaceTarget::Decoration(target, crate::window::decorations::Hit::Caption(hit))) if target == id && hit == action)
            {
                self.apply_action(action, Some(id));
            }
            self.motion(self.pointer_location, time);
            return true;
        }
        if self.caption_grab.is_some() {
            if state == ButtonState::Pressed {
                self.consumed_buttons.insert(button);
            }
            return true;
        }
        if state == ButtonState::Released
            && self
                .interaction
                .as_ref()
                .is_some_and(|interaction| interaction.source.button() == button)
            && let Some(interaction) = self.interaction.take()
        {
            self.set_resizing(interaction.id, false);
            if let Some(drag) = interaction.tile_drag(self.pointer_location) {
                self.release_tile(&drag);
            } else if interaction.edge.is_none() && interaction.moved {
                self.snap_at_pointer(interaction.id);
            }
            self.sync_animations();
            self.request_redraw();
            self.mark_ipc_dirty();
            self.finish_interaction_grab(button, time);
            self.motion(self.pointer_location, time);
            return true;
        }
        if self.interaction.is_some() {
            match state {
                ButtonState::Pressed => {
                    self.consumed_buttons.insert(button);
                }
                ButtonState::Released => {
                    if self.pointer_buttons.remove(&button) {
                        pointer.button(
                            self,
                            &ButtonEvent {
                                serial,
                                time,
                                button,
                                state,
                            },
                        );
                    }
                }
            }
            return true;
        }
        if self.touch.is_dragging() && state == ButtonState::Pressed {
            self.consumed_buttons.insert(button);
            return true;
        }
        false
    }

    pub(crate) fn button(&mut self, button: u32, state: ButtonState, time: u32) {
        self.super_tap = None;
        if state == ButtonState::Released && self.consumed_buttons.remove(&button) {
            return;
        }
        if self.is_locked() {
            self.lock_button(button, state, time);
            return;
        }
        if self.secure.is_active() {
            self.secure_button(button, state, time);
            return;
        }
        if self.screenshot_button(button, state) || self.switcher_button(button, state) {
            return;
        }
        // The exit prompt shows above the display confirmation card.
        if (self.exit_prompt_open() && self.recovery_button(button, state))
            || self.confirm_button(button, state)
            || self.recovery_button(button, state)
        {
            return;
        }
        if !self.is_window_operation_active() {
            self.motion(self.pointer_location, time);
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let previous_title_click = if state == ButtonState::Pressed {
            self.title_bar_click.take()
        } else {
            None
        };
        if self.interaction_button(&pointer, button, state, serial, time) {
            return;
        }
        if state == ButtonState::Pressed && !pointer.is_grabbed() {
            if self.dismiss_popups_outside() {
                self.consumed_buttons.insert(button);
                return;
            }
            if self.window_button_press(button, time, previous_title_click) {
                return;
            }
        }
        let changed = match state {
            ButtonState::Pressed => self.pointer_buttons.insert(button),
            ButtonState::Released => self.pointer_buttons.remove(&button),
        };
        if !changed {
            return;
        }
        self.record_input_serial(serial, pointer.current_focus());
        pointer.button(
            self,
            &ButtonEvent {
                serial,
                time,
                button,
                state,
            },
        );
        pointer.frame(self);
        self.update_pointer_cursor();
    }

    fn window_button_press(
        &mut self,
        button: u32,
        time: u32,
        previous_title_click: Option<TitleBarClick>,
    ) -> bool {
        if self.start_modifier_interaction(button) {
            return true;
        }
        match self.pointer_target() {
            Some(SurfaceTarget::Decoration(id, hit)) => {
                self.focus(id);
                if button == 0x111 && hit == crate::window::decorations::Hit::TitleBar {
                    self.publish_window_menu(id, self.pointer_location);
                    self.consumed_buttons.insert(button);
                    return true;
                }
                if button != 0x110 {
                    return false;
                }
                match hit {
                    crate::window::decorations::Hit::Caption(action) => {
                        self.caption_grab = Some((id, action));
                        self.install_interaction_grab(button, self.pointer_location);
                    }
                    crate::window::decorations::Hit::Resize(edge) => {
                        self.start_interaction(
                            id,
                            Some(edge),
                            InteractionSource::Compositor { button },
                            self.pointer_location,
                        );
                    }
                    crate::window::decorations::Hit::TitleBar => {
                        self.title_bar_press(id, time, previous_title_click);
                    }
                }
                self.update_pointer_cursor();
                true
            }
            Some(SurfaceTarget::Surface {
                window: Some(id), ..
            }) => {
                self.focus(id);
                false
            }
            Some(SurfaceTarget::Surface { window: None, .. }) | None => false,
        }
    }

    fn start_modifier_interaction(&mut self, button: u32) -> bool {
        if !matches!(button, 0x110 | 0x111)
            || !self
                .seat
                .get_keyboard()
                .is_some_and(|keyboard| keyboard.modifier_state().logo)
        {
            return false;
        }
        let id = match self.pointer_target() {
            Some(
                SurfaceTarget::Decoration(id, _)
                | SurfaceTarget::Surface {
                    window: Some(id), ..
                },
            ) => id,
            Some(SurfaceTarget::Surface { window: None, .. }) | None => return false,
        };
        let Some(window) = self.policy.window(id) else {
            return false;
        };
        let geometry = self
            .animations
            .rect(id, window.geometry(), std::time::Instant::now())
            .rounded_rect()
            .unwrap_or(window.geometry());
        // A tile resizes from wherever it is grabbed, at the edges it shares with other tiles.
        let edge = (button == 0x111).then(|| {
            self.policy
                .divider_edge(id)
                .unwrap_or_else(|| resize_corner(geometry, self.pointer_location))
        });
        self.focus(id);
        self.start_interaction(
            id,
            edge,
            InteractionSource::Compositor { button },
            self.pointer_location,
        );
        self.update_pointer_cursor();
        true
    }

    fn title_bar_press(&mut self, id: WindowId, time: u32, previous: Option<TitleBarClick>) {
        if self.interaction.is_none()
            && previous.is_some_and(|click| {
                click.id == id
                    && click.is_near(self.pointer_location)
                    && time.wrapping_sub(click.time) <= DOUBLE_CLICK_INTERVAL_MS
            })
        {
            self.apply_action(Action::Maximize, Some(id));
            return;
        }
        self.start_interaction(
            id,
            None,
            InteractionSource::Compositor { button: 0x110 },
            self.pointer_location,
        );
        self.title_bar_click = Some(TitleBarClick {
            id,
            position: self.pointer_location,
            time,
        });
    }

    fn snap_at_pointer(&mut self, id: WindowId) {
        self.snap_at_position(id, self.pointer_location);
    }

    pub(crate) fn snap_at_position(&mut self, id: WindowId, position: Point<f64, Logical>) {
        if let Some((action, _)) = self.tiling_zone_at(position) {
            self.apply_action(action, Some(id));
        }
    }

    fn tiling_zone(&self) -> Option<(Action, Rect)> {
        self.tiling_zone_at(self.pointer_location)
    }

    fn tiling_zone_at(&self, position: Point<f64, Logical>) -> Option<(Action, Rect)> {
        let (output, area) = self.output_at(position)?;
        let action = tiling_action(area, position)?;
        let target = match action {
            Action::Snap(snap) => self.policy.tile_geometry(output, snap)?,
            Action::Maximize => self.policy.work_area(output)?,
            _ => unreachable!("tiling actions only snap or maximize"),
        };
        Some((action, target))
    }

    pub(crate) fn sync_tiling_preview(&mut self, now: std::time::Instant) {
        let Some(interaction) = &self.interaction else {
            self.animations.tiling_preview = None;
            return;
        };
        let Some(window) = self.policy.window(interaction.id).filter(|window| {
            interaction.edge.is_none()
                && interaction.moved
                && window.placement() == interaction.placement
                && self.policy.is_visible(window.id())
        }) else {
            self.animations.tiling_preview = None;
            return;
        };
        let (output, zone) = if let Some(drag) = interaction.tile_drag(self.pointer_location) {
            self.tile_drop(&drag)
                .map_or((window.output(), None), |drop| {
                    (drop.output, Some(drop.geometry))
                })
        } else {
            (window.output(), self.tiling_zone().map(|(_, rect)| rect))
        };
        let visual = self.animations.rect(window.id(), window.geometry(), now);
        if let Some(preview) = &mut self.animations.tiling_preview {
            preview.retarget(output, visual, zone, now);
        } else if let Some(zone) = zone {
            self.animations.tiling_preview = Some(crate::animation::TilingPreview::new(
                window.id(),
                output,
                visual,
                zone,
                now,
                self.config
                    .as_ref()
                    .map(|config| config.active().animations.clone())
                    .unwrap_or_default(),
            ));
        }
    }
    pub(crate) fn start_client_interaction(
        &mut self,
        surface: &WlSurface,
        serial: Serial,
        edge: Option<ResizeEdge>,
    ) {
        if self.start_touch_client_interaction(surface, serial, edge)
            || self.start_stylus_client_interaction(surface, serial, edge)
        {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(grab) = pointer.grab_start_data() else {
            return;
        };
        let Some((mut focused, _)) = grab.focus else {
            return;
        };
        while let Some(parent) = smithay::wayland::compositor::get_parent(&focused) {
            focused = parent;
        }
        if !pointer.has_grab(serial)
            || grab.button != 0x110
            || !self.authorized_serial(serial, surface)
            || focused != *surface
        {
            return;
        }
        let Some(id) = self.window_id(surface) else {
            return;
        };
        self.start_interaction(id, edge, InteractionSource::Client, grab.location);
    }

    /// Starts a compositor move or resize of `id` that the primary button holds, at the
    /// current pointer location. Returns whether it started.
    pub(crate) fn start_pointer_interaction(
        &mut self,
        id: WindowId,
        edge: Option<ResizeEdge>,
    ) -> bool {
        self.focus(id);
        self.start_interaction(
            id,
            edge,
            InteractionSource::Compositor { button: 0x110 },
            self.pointer_location,
        );
        self.update_pointer_cursor();
        self.interaction
            .as_ref()
            .is_some_and(|interaction| interaction.id == id)
    }

    fn start_interaction(
        &mut self,
        id: WindowId,
        edge: Option<ResizeEdge>,
        source: InteractionSource,
        pointer: Point<f64, Logical>,
    ) {
        let Some(window) = self.policy.window(id) else {
            return;
        };
        let placement = window.placement();
        if self.is_locked()
            || self.is_window_operation_active()
            || placement == floaters_core::Placement::Fullscreen
        {
            return;
        }
        let Some(edge) = self.interaction_edge(id, edge) else {
            return;
        };
        let geometry = self.grabbed_geometry(window, edge, pointer);
        self.interaction = Some(Interaction {
            id,
            geometry,
            pointer,
            placement,
            edge,
            source,
            moved: false,
        });
        self.install_interaction_grab(source.button(), pointer);
        self.set_resizing(id, edge.is_some());
        self.motion(self.pointer_location, self.clock.now().as_millis());
    }

    /// The geometry a move or resize of `window` grabbed at `pointer` starts from. A move takes the
    /// window from where an animation shows it, but only a tiled or maximized one takes the size
    /// shown too: a floating window keeps its own, with the grabbed point under the pointer.
    pub(crate) fn grabbed_geometry(
        &self,
        window: &floaters_core::Window,
        edge: Option<ResizeEdge>,
        pointer: Point<f64, Logical>,
    ) -> Rect {
        let settled = window.geometry();
        if edge.is_some() {
            return settled;
        }
        let shown = self
            .animations
            .rect(window.id(), settled, std::time::Instant::now())
            .rounded_rect()
            .unwrap_or(settled);
        let resized = (shown.width(), shown.height()) != (settled.width(), settled.height());
        if resized && window.placement() == Placement::Floating {
            restored_drag_geometry(shown, settled, pointer).unwrap_or(settled)
        } else {
            shown
        }
    }

    /// The edge an interaction started with `edge` resizes, where `Some(None)` is a move. `None`
    /// means the window can't be resized there.
    #[expect(
        clippy::option_option,
        reason = "the inner option is the move or resize of an interaction"
    )]
    pub(crate) fn interaction_edge(
        &self,
        id: WindowId,
        edge: Option<ResizeEdge>,
    ) -> Option<Option<ResizeEdge>> {
        match edge {
            Some(edge) => self.policy.resizable_edge(id, edge).map(Some),
            None => Some(None),
        }
    }

    /// Windows whose geometry follows the pointer: the dragged one, or every tile beside the
    /// divider being moved.
    pub(crate) fn interactive_windows(&self) -> Vec<WindowId> {
        let Some(id) = self
            .interaction
            .as_ref()
            .map(|interaction| interaction.id)
            .or_else(|| self.touch.resized_tile())
        else {
            return Vec::new();
        };
        let resizing = self
            .interaction
            .as_ref()
            .is_none_or(|interaction| interaction.edge.is_some());
        let tiles = if resizing {
            self.policy.tile_group(id)
        } else {
            Vec::new()
        };
        if tiles.is_empty() { vec![id] } else { tiles }
    }

    /// Tells `id` that an interactive resize starts, along with the tiles that resize with it, or
    /// tells every window that it ended.
    pub(crate) fn set_resizing(&self, id: WindowId, resizing: bool) {
        if !resizing {
            for id in self.windows.keys() {
                self.send_resizing(*id, false);
            }
            return;
        }
        self.send_resizing(id, true);
        for tile in self.policy.tile_group(id) {
            self.send_resizing(tile, true);
        }
    }

    fn send_resizing(&self, id: WindowId, resizing: bool) {
        if let Some(window) = self.windows.get(&id)
            && let crate::window::WindowSurface::Wayland(surface) = &window.surface
        {
            surface.with_pending_state(|pending| {
                if resizing {
                    pending.states.set(xdg_toplevel::State::Resizing);
                } else {
                    pending.states.unset(xdg_toplevel::State::Resizing);
                }
            });
            surface.send_pending_configure();
        }
    }

    fn update_interaction(&mut self) {
        let Some(interaction) = &mut self.interaction else {
            return;
        };
        let id = interaction.id;
        let delta = self.pointer_location - interaction.pointer;
        interaction.moved |= delta.x.hypot(delta.y) >= RESTORE_DRAG_THRESHOLD;
        let Some(dx) = rounded_i32(delta.x) else {
            return;
        };
        let Some(dy) = rounded_i32(delta.y) else {
            return;
        };
        if let Some(edge) = interaction.edge
            && matches!(interaction.placement, Placement::Snapped(_))
        {
            if let Some(rect) = interaction_geometry(interaction.geometry, dx, dy, Some(edge)) {
                self.resize_tile(id, rect, edge);
            }
            return;
        }
        if let Some(drag) = interaction.tile_drag(self.pointer_location) {
            self.drag_tile(&drag);
            return;
        }
        let mut restored = false;
        if interaction.placement != Placement::Floating {
            if delta.x.hypot(delta.y) < RESTORE_DRAG_THRESHOLD {
                return;
            }
            if let Err(error) = self.policy.restore(id) {
                tracing::debug!(?error, "restore dragged window");
                return;
            }
            let window = self.policy.window(id).expect("restored window exists");
            let Some(geometry) = restored_drag_geometry(
                interaction.geometry,
                window.geometry(),
                interaction.pointer,
            ) else {
                return;
            };
            interaction.geometry = geometry;
            interaction.placement = Placement::Floating;
            restored = true;
        }
        let edge = interaction.edge;
        let Some(rect) = interaction_geometry(interaction.geometry, dx, dy, edge) else {
            return;
        };
        let Some((old_output, old_geometry)) = self
            .policy
            .window(id)
            .map(|window| (window.output(), window.geometry()))
        else {
            return;
        };
        let result = if let Some(edge) = edge {
            if !restored && rect == old_geometry {
                return;
            }
            self.policy.resize(id, rect, edge)
        } else {
            let Some((output, _)) = self.output_at(self.pointer_location) else {
                return;
            };
            if !restored && output == old_output && rect == old_geometry {
                self.sync_tiling_preview_and_timer(std::time::Instant::now());
                return;
            }
            self.policy.move_resize(id, output, rect)
        };
        match result {
            Ok(()) => self.configure_interaction_with(
                id,
                old_output,
                (!restored && edge.is_none()).then_some(old_geometry),
            ),
            Err(error) => {
                tracing::debug!(?error, "interactive geometry rejected");
                self.cancel_pointer_input();
            }
        }
    }
}

fn resize_corner(rect: Rect, pointer: Point<f64, Logical>) -> ResizeEdge {
    let left = pointer.x < f64::from(rect.x()) + f64::from(rect.width()) / 2.0;
    let top = pointer.y < f64::from(rect.y()) + f64::from(rect.height()) / 2.0;
    match (left, top) {
        (true, true) => ResizeEdge::TopLeft,
        (false, true) => ResizeEdge::TopRight,
        (true, false) => ResizeEdge::BottomLeft,
        (false, false) => ResizeEdge::BottomRight,
    }
}

fn tiling_action(area: Rect, pointer: Point<f64, Logical>) -> Option<Action> {
    let x = pointer.x - f64::from(area.x());
    let y = pointer.y - f64::from(area.y());
    let right = x >= f64::from(area.width()) - 12.0;
    let left = x < 12.0;
    let top = y < 12.0;
    let bottom = y >= f64::from(area.height()) - 12.0;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(Action::Snap(Snap::TopLeft)),
        (_, true, true, _) => Some(Action::Snap(Snap::TopRight)),
        (true, _, _, true) => Some(Action::Snap(Snap::BottomLeft)),
        (_, true, _, true) => Some(Action::Snap(Snap::BottomRight)),
        // A portrait area's halves are its top and bottom, so either side edge picks the
        // pointer's half.
        (true, _, _, _) | (_, true, _, _) if area.height() > area.width() => {
            Some(Action::Snap(if y < f64::from(area.height()) / 2.0 {
                Snap::Left
            } else {
                Snap::Right
            }))
        }
        (true, _, _, _) => Some(Action::Snap(Snap::Left)),
        (_, true, _, _) => Some(Action::Snap(Snap::Right)),
        (_, _, true, _) => Some(Action::Maximize),
        _ => None,
    }
}

/// The popup surface of `window` under `position` and its global origin.
fn window_popup_at(
    managed: &crate::state::ManagedWindow,
    window: &floaters_core::Window,
    position: Point<f64, Logical>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let origin = window_geometry_origin(managed, window.geometry(), window.placement());
    PopupManager::popups_for_surface(managed.surface.wl_surface()).find_map(|(popup, offset)| {
        under_from_surface_tree(
            popup.wl_surface(),
            position,
            origin + offset - popup.geometry().loc,
            WindowSurfaceType::ALL,
        )
        .map(|(surface, location)| (surface, location.to_f64()))
    })
}

/// Whether `name` is one of the virtual devices `OpenTabletDriver` creates: the artist-mode
/// `OpenTabletDriver Virtual Artist Tablet` and the absolute-mode `OpenTabletDriver Virtual
/// Tablet`.
fn is_open_tablet_driver(name: &str) -> bool {
    name.starts_with("OpenTabletDriver Virtual ")
}

/// The smallest rectangle containing every area, or `None` when there are none.
fn layout_bounds(areas: impl IntoIterator<Item = Rect>) -> Option<Rect> {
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

#[expect(
    clippy::cast_possible_truncation,
    reason = "rounded finite value is checked against the i32 range"
)]
pub(crate) fn rounded_i32(value: f64) -> Option<i32> {
    let rounded = value.round();
    if rounded.is_finite() && rounded >= f64::from(i32::MIN) && rounded <= f64::from(i32::MAX) {
        Some(rounded as i32)
    } else {
        None
    }
}

fn distance(point: Point<f64, Logical>, area: Rect) -> f64 {
    let x = point.x.clamp(
        f64::from(area.x()),
        f64::from(area.x()) + f64::from(area.width()) - 1.0,
    );
    let y = point.y.clamp(
        f64::from(area.y()),
        f64::from(area.y()) + f64::from(area.height()) - 1.0,
    );
    (point.x - x).hypot(point.y - y)
}

pub(crate) fn interaction_geometry(
    rect: Rect,
    dx: i32,
    dy: i32,
    edge: Option<ResizeEdge>,
) -> Option<Rect> {
    let Some(edge) = edge else {
        return Rect::new(
            rect.x().checked_add(dx)?,
            rect.y().checked_add(dy)?,
            rect.width(),
            rect.height(),
        )
        .ok();
    };
    let mut left = i64::from(rect.x());
    let mut top = i64::from(rect.y());
    let mut right = left + i64::from(rect.width());
    let mut bottom = top + i64::from(rect.height());
    if matches!(
        edge,
        ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft
    ) {
        left = (left + i64::from(dx)).min(right - 1);
    }
    if matches!(
        edge,
        ResizeEdge::Right | ResizeEdge::TopRight | ResizeEdge::BottomRight
    ) {
        right = (right + i64::from(dx)).max(left + 1);
    }
    if matches!(
        edge,
        ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight
    ) {
        top = (top + i64::from(dy)).min(bottom - 1);
    }
    if matches!(
        edge,
        ResizeEdge::Bottom | ResizeEdge::BottomLeft | ResizeEdge::BottomRight
    ) {
        bottom = (bottom + i64::from(dy)).max(top + 1);
    }
    Rect::new(
        i32::try_from(left).ok()?,
        i32::try_from(top).ok()?,
        u32::try_from(right - left).ok()?,
        u32::try_from(bottom - top).ok()?,
    )
    .ok()
}

pub(crate) fn restored_drag_geometry(
    geometry: Rect,
    restored: Rect,
    pointer: Point<f64, Logical>,
) -> Option<Rect> {
    let anchor =
        ((pointer.x - f64::from(geometry.x())) / f64::from(geometry.width())).clamp(0.0, 1.0);
    let offset_y =
        (pointer.y - f64::from(geometry.y())).clamp(0.0, f64::from(restored.height() - 1));
    Rect::new(
        rounded_i32(pointer.x - anchor * f64::from(restored.width()))?,
        rounded_i32(pointer.y - offset_y)?,
        restored.width(),
        restored.height(),
    )
    .ok()
}

impl State {
    pub(crate) fn x11_interaction(
        &mut self,
        window: &smithay::xwayland::X11Surface,
        button: u32,
        edge: Option<floaters_core::ResizeEdge>,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(grab) = pointer.grab_start_data() else {
            return;
        };
        let Some(surface) = window.wl_surface() else {
            return;
        };
        // Chromium leaves the request's button unspecified; the active grab still identifies the initiating press.
        if !matches!(button, 0 | 1)
            || grab.button != 0x110
            || grab
                .focus
                .as_ref()
                .is_none_or(|(focus, _)| focus != &surface)
        {
            return;
        }
        let Some(id) = self.x11_id(window) else {
            return;
        };
        self.start_interaction(id, edge, InteractionSource::Client, grab.location);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

    #[test]
    fn a_pointer_button_cancels_a_super_tap_and_consumed_releases_stop_here() -> anyhow::Result<()>
    {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        state.super_tap = Some(smithay::backend::input::Keycode::new(133));
        state.button(0x110, ButtonState::Pressed, 0);
        assert_eq!(state.super_tap, None);
        state.consumed_buttons.insert(0x110);
        state.button(0x110, ButtonState::Released, 1);
        assert!(state.consumed_buttons.is_empty());
        Ok(())
    }

    #[test]
    fn tablets_span_the_bounding_box_of_every_output() {
        let left = Rect::new(0, 0, 2560, 1440).unwrap();
        let right = Rect::new(2560, 0, 1920, 1080).unwrap();
        assert_eq!(
            layout_bounds([left, right]),
            Some(Rect::new(0, 0, 4480, 1440).unwrap())
        );
        let above = Rect::new(-200, -1080, 1920, 1080).unwrap();
        assert_eq!(
            layout_bounds([left, above]),
            Some(Rect::new(-200, -1080, 2760, 2520).unwrap())
        );
        assert_eq!(layout_bounds([left]), Some(left));
        assert_eq!(layout_bounds([]), None);
    }

    #[test]
    fn open_tablet_driver_devices_are_recognised_by_name() {
        assert!(is_open_tablet_driver(
            "OpenTabletDriver Virtual Artist Tablet"
        ));
        assert!(is_open_tablet_driver("OpenTabletDriver Virtual Tablet"));
        assert!(!is_open_tablet_driver("Wacom Intuos S Pen"));
    }

    #[test]
    fn tiling_activation_uses_output_edges_with_priority_for_corners() {
        let area = Rect::new(-1280, -100, 1280, 800).unwrap();
        for (point, expected) in [
            ((-1279.0, 200.0), Some(Action::Snap(Snap::Left))),
            ((-1.0, 200.0), Some(Action::Snap(Snap::Right))),
            ((-1279.0, -99.0), Some(Action::Snap(Snap::TopLeft))),
            ((-1.0, -99.0), Some(Action::Snap(Snap::TopRight))),
            ((-1279.0, 699.0), Some(Action::Snap(Snap::BottomLeft))),
            ((-1.0, 699.0), Some(Action::Snap(Snap::BottomRight))),
            ((-640.0, -99.0), Some(Action::Maximize)),
            ((-640.0, 699.0), None),
            ((-1268.0, -88.0), None),
            ((-13.0, 200.0), None),
        ] {
            assert_eq!(tiling_action(area, point.into()), expected, "{point:?}");
        }
    }

    #[test]
    fn portrait_side_edges_snap_to_the_pointer_half() {
        let area = Rect::new(1920, 0, 1080, 1872).unwrap();
        for (point, expected) in [
            ((1921.0, 400.0), Some(Action::Snap(Snap::Left))),
            ((2999.0, 935.0), Some(Action::Snap(Snap::Left))),
            ((1921.0, 936.0), Some(Action::Snap(Snap::Right))),
            ((2999.0, 1500.0), Some(Action::Snap(Snap::Right))),
            ((1921.0, 1.0), Some(Action::Snap(Snap::TopLeft))),
            ((2999.0, 1871.0), Some(Action::Snap(Snap::BottomRight))),
            ((2400.0, 1.0), Some(Action::Maximize)),
        ] {
            assert_eq!(tiling_action(area, point.into()), expected, "{point:?}");
        }
    }

    #[test]
    fn tiling_preview_clears_on_release_cancellation_and_placement_changes() -> anyhow::Result<()> {
        use floaters_core::{OutputId, WorkspaceId};

        for interruption in ["release", "cancel", "minimize", "maximize"] {
            let event_loop = EventLoop::<State>::try_new()?;
            let display = Display::<State>::new()?;
            let mut state = State::new(display.handle(), "test", event_loop.handle())?;
            let area = Rect::new(0, 0, 1280, 800)?;
            let geometry = Rect::new(-200, 300, 440, 260)?;
            let output = OutputId(1);
            state.policy.add_output(output, area)?;
            let id = state
                .policy
                .create_window(output, WorkspaceId(0), geometry)?;
            state.interaction = Some(Interaction {
                id,
                geometry,
                pointer: (2.0, 320.0).into(),
                placement: Placement::Floating,
                edge: None,
                source: InteractionSource::Compositor { button: 0x110 },
                moved: true,
            });
            state.animations.tiling_preview = Some(crate::animation::TilingPreview::new(
                id,
                output,
                geometry.into(),
                Snap::Left.geometry(area),
                std::time::Instant::now(),
                crate::config::schema::Animations::default(),
            ));
            match interruption {
                "release" => state.button(0x110, ButtonState::Released, 1),
                "cancel" => state.cancel_pointer_input(),
                "minimize" => state.apply_action(Action::Minimize, Some(id)),
                "maximize" => state.apply_action(Action::Maximize, Some(id)),
                _ => unreachable!("test interruptions"),
            }
            assert!(state.animations.tiling_preview.is_none(), "{interruption}");
            assert!(state.interaction.is_none(), "{interruption}");
        }
        Ok(())
    }

    #[test]
    fn ctrl_alt_function_keys_resolve_through_the_active_xkb_keymap() -> anyhow::Result<()> {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let keyboard = state.seat.get_keyboard().expect("test keyboard");
        for code in [29u32, 56] {
            state.keyboard_input((code + 8).into(), KeyState::Pressed, 0);
        }
        for (code, vt) in (59u32..=68).chain([87, 88]).zip(1u8..=12) {
            let action = keyboard.input(
                &mut state,
                (code + 8).into(),
                KeyState::Pressed,
                SERIAL_COUNTER.next_serial(),
                0,
                |_, modifiers, key| {
                    FilterResult::Intercept(crate::input::actions::shortcut(
                        modifiers,
                        key.modified_sym().raw(),
                    ))
                },
            );
            assert_eq!(action, Some(Some(Action::SwitchVt(vt))));
            state.keyboard_input((code + 8).into(), KeyState::Released, 0);
        }
        Ok(())
    }

    #[test]
    fn caps_lock_turns_on_and_off_on_press() -> anyhow::Result<()> {
        const CAPS: u32 = 58 + 8;
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let keyboard = state.seat.get_keyboard().expect("test keyboard");
        let caps = || {
            let on = keyboard.modifier_state().caps_lock;
            assert_eq!(keyboard.led_state().caps, Some(on), "the LED follows");
            on
        };
        for _ in 0..2 {
            state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
            assert!(caps(), "on when pressed");
            state.keyboard_input(CAPS.into(), KeyState::Released, 0);
            assert!(caps(), "still on when released");
            state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
            assert!(!caps(), "off when pressed again");
            // Typing before the key comes back up is lowercase.
            state.keyboard_input((30u32 + 8).into(), KeyState::Pressed, 0);
            assert!(!caps());
            state.keyboard_input((30u32 + 8).into(), KeyState::Released, 0);
            state.keyboard_input(CAPS.into(), KeyState::Released, 0);
            assert!(!caps(), "still off when released");
            assert!(keyboard.pressed_keys().is_empty());
        }

        // Losing input while the key is down must not swallow a later release.
        state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
        state.keyboard_input(CAPS.into(), KeyState::Released, 0);
        state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
        state.release_keyboard_input();
        state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
        state.keyboard_input(CAPS.into(), KeyState::Released, 0);
        assert!(caps() && keyboard.pressed_keys().is_empty());
        Ok(())
    }

    #[test]
    fn session_pause_clears_held_keys_and_nested_mode_forwards_vt_shortcuts() -> anyhow::Result<()>
    {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let keyboard = state.seat.get_keyboard().expect("test keyboard");
        for code in [29u32, 56, 62] {
            state.keyboard_input((code + 8).into(), KeyState::Pressed, 0);
        }
        assert!(
            state.shortcut_keys.is_empty(),
            "nested Ctrl+Alt+F4 must be forwarded"
        );
        assert_eq!(keyboard.pressed_keys().len(), 3);
        assert!(keyboard.modifier_state().ctrl && keyboard.modifier_state().alt);
        assert!(state.running);
        state.shortcut_keys.insert((62u32 + 8).into());
        state.release_keyboard_input();
        assert!(keyboard.pressed_keys().is_empty());
        assert!(!keyboard.modifier_state().ctrl && !keyboard.modifier_state().alt);
        assert!(state.shortcut_keys.is_empty());
        assert!(state.running);
        state.keyboard_input((30u32 + 8).into(), KeyState::Pressed, 0);
        assert_eq!(keyboard.pressed_keys().len(), 1);
        assert!(
            state.shortcut_keys.is_empty(),
            "ordinary typing must resume"
        );
        Ok(())
    }

    #[test]
    fn restoring_a_drag_preserves_the_horizontal_anchor_and_title_offset() {
        let maximized = Rect::new(100, 200, 1200, 800).unwrap();
        let floating = Rect::new(300, 400, 600, 300).unwrap();
        assert_eq!(
            restored_drag_geometry(maximized, floating, (1000.0, 224.0).into()),
            Some(Rect::new(550, 200, 600, 300).unwrap())
        );
        let snapped = Rect::new(-1200, -800, 600, 800).unwrap();
        assert_eq!(
            restored_drag_geometry(snapped, floating, (-1050.0, -780.0).into()),
            Some(Rect::new(-1200, -800, 600, 300).unwrap())
        );
    }

    #[test]
    fn resize_keeps_opposite_edges_and_stops_at_one_pixel() {
        let rect = Rect::new(10, 20, 100, 80).unwrap();
        assert_eq!(
            interaction_geometry(rect, 30, 40, Some(ResizeEdge::TopLeft)),
            Some(Rect::new(40, 60, 70, 40).unwrap())
        );
        assert_eq!(
            interaction_geometry(rect, 500, 500, Some(ResizeEdge::TopLeft)),
            Some(Rect::new(109, 99, 1, 1).unwrap())
        );
        assert_eq!(
            interaction_geometry(rect, -500, -500, Some(ResizeEdge::BottomRight)),
            Some(Rect::new(10, 20, 1, 1).unwrap())
        );
    }
    #[test]
    fn input_numbers_must_be_finite_and_fit_signed_coordinates() {
        assert_eq!(rounded_i32(1.6), Some(2));
        assert_eq!(rounded_i32(f64::from(i32::MIN)), Some(i32::MIN));
        assert_eq!(rounded_i32(f64::from(i32::MAX)), Some(i32::MAX));
        for value in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::from(i32::MAX) + 1.0,
        ] {
            assert_eq!(rounded_i32(value), None);
        }
    }
    #[test]
    fn output_distance_selects_nearest_monitor_across_gaps() {
        let left = Rect::new(-100, 0, 100, 100).unwrap();
        let right = Rect::new(100, 0, 100, 100).unwrap();
        let point = (80.0, 50.0).into();
        assert!(distance(point, right) < distance(point, left));
        assert_eq!(distance((-50.0, 50.0).into(), left), 0.0);
    }
    #[test]
    fn overflowing_move_is_rejected() {
        assert!(
            interaction_geometry(Rect::new(i32::MAX - 1, 0, 1, 1).unwrap(), 10, 0, None).is_none()
        );
    }
}
