//! Input dispatch and interactive geometry run on the protocol owner, without frame timers.
use crate::actions::Action;
use crate::{
    protocol::State,
    scene::{content_origin, content_scale, title_height},
};
use floaters_core::Snap;
use floaters_core::{Rect, ResizeEdge, WindowId};
use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputEvent, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
        },
        libinput::LibinputInputBackend,
    },
    desktop::{PopupManager, WindowSurfaceType, utils::under_from_surface_tree},
    input::{
        keyboard::FilterResult,
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
};

pub(crate) struct Interaction {
    id: WindowId,
    geometry: Rect,
    pointer: Point<f64, Logical>,
    edge: Option<ResizeEdge>,
    client: bool,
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
    pub(crate) fn process_input(&mut self, event: InputEvent<LibinputInputBackend>) {
        if !self.backend.as_ref().is_some_and(|backend| backend.active) && self.nested.is_none() {
            return;
        }
        match event {
            InputEvent::DeviceAdded { device } => self.configure_device(device),
            InputEvent::DeviceRemoved { device } => {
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
                let now = std::time::Duration::from_micros(self.clock.now().as_micros());
                self.pointer_sample = Some(std::time::Duration::from_micros(event.time()));
                self.latency.record(
                    crate::latency::Metric::InputDispatch,
                    now.saturating_sub(self.pointer_sample.expect("input timestamp set")),
                );
                let delta = event.delta();
                tracing::trace!(dx = delta.x, dy = delta.y, "native pointer motion");
                if let Some(pointer) = self.seat.get_pointer() {
                    let focus = self.pointer_focus();
                    pointer.relative_motion(
                        self,
                        focus,
                        &RelativeMotionEvent {
                            delta,
                            delta_unaccel: event.delta_unaccel(),
                            utime: event.time(),
                        },
                    );
                }
                self.motion(self.pointer_location + delta, event.time_msec());
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let now = std::time::Duration::from_micros(self.clock.now().as_micros());
                self.pointer_sample = Some(std::time::Duration::from_micros(event.time()));
                self.latency.record(
                    crate::latency::Metric::InputDispatch,
                    now.saturating_sub(self.pointer_sample.expect("input timestamp set")),
                );
                if let Some((_, area)) = self.output_areas().into_iter().next() {
                    self.motion(
                        (
                            f64::from(area.x())
                                + event.x_transformed(
                                    i32::try_from(area.width()).expect("validated width"),
                                ),
                            f64::from(area.y())
                                + event.y_transformed(
                                    i32::try_from(area.height()).expect("validated height"),
                                ),
                        )
                            .into(),
                        event.time_msec(),
                    );
                }
            }
            InputEvent::PointerButton { event } => {
                self.button(event.button_code(), event.state(), event.time_msec());
            }
            InputEvent::PointerAxis { event } => {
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
            _ => {}
        }
    }

    fn configure_device(&self, mut device: smithay::reexports::input::Device) {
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
        tracing::info!(
            device = device.name(),
            sysname = device.sysname(),
            pointer = device.has_capability(smithay::reexports::input::DeviceCapability::Pointer),
            keyboard = device.has_capability(smithay::reexports::input::DeviceCapability::Keyboard),
            acceleration = ?device.config_accel_profile(),
            speed = device.config_accel_speed(),
            "input device added"
        );
    }

    pub(crate) fn keyboard_input(
        &mut self,
        keycode: smithay::backend::input::Keycode,
        state: KeyState,
        time: u32,
    ) {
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
        let action = keyboard.input(self, keycode, state, serial, time, |_, modifiers, key| {
            if state == KeyState::Released {
                if suppressed {
                    FilterResult::Intercept(None)
                } else {
                    FilterResult::Forward
                }
            } else {
                crate::actions::shortcut(modifiers, key.modified_sym().raw())
                    .map_or(FilterResult::Forward, |action| {
                        FilterResult::Intercept(Some(action))
                    })
            }
        });
        if state == KeyState::Pressed
            && let Some(Some(action)) = action
        {
            self.shortcut_keys.insert(keycode);
            self.apply_action(action, None);
        }
        if !keyboard.modifier_state().alt {
            self.window_cycle.clear();
        }
    }
    fn pointer_focus(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        if let Some(focus) = self.layer_pointer_focus(true) {
            return Some(focus);
        }
        for popup in self
            .xwayland
            .popups
            .iter()
            .rev()
            .filter(|popup| popup.visible(&self.policy, &self.windows))
        {
            if let Some((surface, location)) = under_from_surface_tree(
                &popup.surface,
                self.pointer_location,
                popup.window.geometry().loc,
                WindowSurfaceType::ALL,
            ) {
                return Some((surface, location.to_f64()));
            }
        }
        for window in self
            .policy
            .windows()
            .rev()
            .filter(|window| self.policy.is_visible(window.id()))
        {
            let Some(managed) = self.windows.get(&window.id()) else {
                continue;
            };
            let origin = content_origin(managed, window.geometry(), window.placement());
            for (popup, offset) in PopupManager::popups_for_surface(managed.surface.wl_surface()) {
                if let Some((surface, location)) = under_from_surface_tree(
                    popup.wl_surface(),
                    self.pointer_location,
                    origin + offset - popup.geometry().loc,
                    WindowSurfaceType::ALL,
                ) {
                    return Some((surface, location.to_f64()));
                }
            }
            let (sx, sy) = content_scale(managed, window.geometry(), window.placement());
            let unscaled = origin.to_f64()
                + Point::from((
                    (self.pointer_location.x - f64::from(origin.x)) / sx,
                    (self.pointer_location.y - f64::from(origin.y)) / sy,
                ));
            if let Some((surface, location)) = under_from_surface_tree(
                managed.surface.wl_surface(),
                unscaled,
                origin,
                WindowSurfaceType::ALL,
            ) {
                return Some((
                    surface,
                    self.pointer_location - (unscaled - location.to_f64()),
                ));
            }
            if window
                .geometry()
                .contains(self.pointer_location.x, self.pointer_location.y)
            {
                return None;
            }
        }
        self.layer_pointer_focus(false)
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
        let areas = self.output_areas();
        let Some((_, area)) = areas
            .into_iter()
            .min_by(|(_, a), (_, b)| distance(position, *a).total_cmp(&distance(position, *b)))
        else {
            return;
        };
        let old_cursor =
            crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location);
        self.pointer_location = (
            position.x.clamp(
                f64::from(area.x()),
                f64::from(area.x()) + f64::from(area.width()) - 1.0,
            ),
            position.y.clamp(
                f64::from(area.y()),
                f64::from(area.y()) + f64::from(area.height()) - 1.0,
            ),
        )
            .into();
        self.update_interaction();
        if let Some(pointer) = self.seat.get_pointer() {
            let focus = match &self.interaction {
                // Client grabs need the current X11 origin to keep Xwayland's root pointer coordinates accurate.
                Some(interaction) if interaction.client => {
                    self.windows.get(&interaction.id).and_then(|managed| {
                        let crate::window::WindowSurface::X11 { surface, .. } = &managed.surface
                        else {
                            return None;
                        };
                        let window = self.policy.window(interaction.id)?;
                        Some((
                            surface.clone(),
                            content_origin(managed, window.geometry(), window.placement()).to_f64(),
                        ))
                    })
                }
                // Xwayland can route motion outside client content to windows beneath compositor decorations.
                Some(_) => None,
                None => self.pointer_focus(),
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
        self.request_cursor_update(old_cursor);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Press and release paths share the implicit-grab and decoration ownership decisions"
    )]
    pub(crate) fn button(&mut self, button: u32, state: ButtonState, time: u32) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let mut interaction_ended = false;
        if button == 0x110
            && state == ButtonState::Released
            && let Some((id, action)) = self.caption_grab.take()
        {
            if self.policy.window(id).is_some_and(|window| {
                crate::decorations::caption_action(
                    window.geometry(),
                    self.pointer_location.x,
                    self.pointer_location.y,
                ) == Some(action)
            }) {
                self.apply_action(action, Some(id));
            }
            return;
        }
        if button == 0x110
            && state == ButtonState::Released
            && let Some(interaction) = self.interaction.take()
        {
            self.set_resizing(interaction.id, false);
            if interaction.edge.is_none() {
                self.snap_at_pointer(interaction.id);
            }
            if !interaction.client {
                self.motion(self.pointer_location, time);
                return;
            }
            interaction_ended = true;
        }
        if state == ButtonState::Pressed && !pointer.is_grabbed() {
            self.dismiss_launcher_outside();
        }
        if state == ButtonState::Pressed
            && !pointer.is_grabbed()
            && self.layer_pointer_focus(true).is_none()
            && !self.xwayland.popups.iter().any(|popup| {
                popup.visible(&self.policy, &self.windows)
                    && popup
                        .window
                        .geometry()
                        .contains(self.pointer_location.to_i32_round())
            })
        {
            let id = self
                .policy
                .windows()
                .rev()
                .find(|window| {
                    self.policy.is_visible(window.id())
                        && window
                            .geometry()
                            .contains(self.pointer_location.x, self.pointer_location.y)
                })
                .map(floaters_core::Window::id);
            if let Some(id) = id {
                self.focus(id);
                if button == 0x110
                    && let Some(window) = self.policy.window(id)
                {
                    let geometry = window.geometry();
                    let placement = window.placement();
                    let title = self
                        .windows
                        .get(&id)
                        .map_or(0, |managed| title_height(&managed.surface, placement));
                    if title > 0 {
                        if let Some(action) = crate::decorations::caption_action(
                            geometry,
                            self.pointer_location.x,
                            self.pointer_location.y,
                        ) {
                            self.caption_grab = Some((id, action));
                            return;
                        }
                        let edge = if placement == floaters_core::Placement::Floating {
                            crate::decorations::border_edge(
                                geometry,
                                self.pointer_location.x,
                                self.pointer_location.y,
                            )
                        } else {
                            None
                        };
                        if edge.is_some()
                            || self.pointer_location.y < f64::from(geometry.y() + title)
                        {
                            self.start_interaction(id, edge, false, self.pointer_location);
                            return;
                        }
                    }
                }
            }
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
        if interaction_ended {
            self.motion(self.pointer_location, time);
        }
    }

    fn snap_at_pointer(&mut self, id: WindowId) {
        let Some((_, area)) = self
            .output_areas()
            .into_iter()
            .find(|(_, area)| area.contains(self.pointer_location.x, self.pointer_location.y))
        else {
            return;
        };
        let x = self.pointer_location.x - f64::from(area.x());
        let y = self.pointer_location.y - f64::from(area.y());
        let right = x >= f64::from(area.width()) - 12.0;
        let left = x < 12.0;
        let top = y < 12.0;
        let bottom = y >= f64::from(area.height()) - 12.0;
        let action = match (left, right, top, bottom) {
            (true, _, true, _) => Some(Action::Snap(Snap::TopLeft)),
            (_, true, true, _) => Some(Action::Snap(Snap::TopRight)),
            (true, _, _, true) => Some(Action::Snap(Snap::BottomLeft)),
            (_, true, _, true) => Some(Action::Snap(Snap::BottomRight)),
            (true, _, _, _) => Some(Action::Snap(Snap::Left)),
            (_, true, _, _) => Some(Action::Snap(Snap::Right)),
            (_, _, true, _) => Some(Action::Maximize),
            _ => None,
        };
        if let Some(action) = action {
            self.apply_action(action, Some(id));
        }
    }
    pub(crate) fn start_client_interaction(
        &mut self,
        surface: &WlSurface,
        serial: Serial,
        edge: Option<ResizeEdge>,
    ) {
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
        self.start_interaction(id, edge, true, grab.location);
    }

    fn start_interaction(
        &mut self,
        id: WindowId,
        edge: Option<ResizeEdge>,
        client: bool,
        pointer: Point<f64, Logical>,
    ) {
        let Some(window) = self.policy.window(id) else {
            return;
        };
        let placement = window.placement();
        if self.interaction.is_some()
            || placement == floaters_core::Placement::Fullscreen
            || (edge.is_some() && placement != floaters_core::Placement::Floating)
        {
            return;
        }
        if placement != floaters_core::Placement::Floating {
            let geometry = window.geometry();
            if let Err(error) = self.policy.restore(id) {
                tracing::debug!(?error, "restore dragged window");
                return;
            }
            let window = self.policy.window(id).expect("restored window exists");
            let Some(rect) = restored_drag_geometry(geometry, window.geometry(), pointer) else {
                return;
            };
            if let Err(error) = self.policy.move_resize(id, window.output(), rect) {
                tracing::debug!(?error, "restore under pointer");
                return;
            }
        }
        let geometry = self
            .policy
            .window(id)
            .expect("interaction window exists")
            .geometry();
        self.interaction = Some(Interaction {
            id,
            geometry,
            pointer,
            edge,
            client,
        });
        self.set_resizing(id, edge.is_some());
        self.motion(self.pointer_location, self.clock.now().as_millis());
    }

    fn set_resizing(&self, id: WindowId, resizing: bool) {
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
        let Some(interaction) = &self.interaction else {
            return;
        };
        let id = interaction.id;
        let Some(dx) = rounded_i32(self.pointer_location.x - interaction.pointer.x) else {
            return;
        };
        let Some(dy) = rounded_i32(self.pointer_location.y - interaction.pointer.y) else {
            return;
        };
        let Some(rect) = interaction_geometry(interaction.geometry, dx, dy, interaction.edge)
        else {
            return;
        };
        let Some(old_output) = self.policy.window(id).map(floaters_core::Window::output) else {
            return;
        };
        let result = if let Some(edge) = interaction.edge {
            self.policy.resize(id, rect, edge)
        } else {
            let Some(output) = self
                .output_areas()
                .into_iter()
                .find(|(_, area)| area.contains(self.pointer_location.x, self.pointer_location.y))
                .map(|(id, _)| id)
            else {
                return;
            };
            self.policy.move_resize(id, output, rect)
        };
        match result {
            Ok(()) => self.configure_interaction(id, old_output),
            Err(error) => {
                tracing::debug!(?error, "interactive geometry rejected");
                self.interaction = None;
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "rounded finite value is checked against the i32 range"
)]
fn rounded_i32(value: f64) -> Option<i32> {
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

fn interaction_geometry(rect: Rect, dx: i32, dy: i32, edge: Option<ResizeEdge>) -> Option<Rect> {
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

fn restored_drag_geometry(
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
        self.start_interaction(id, edge, true, grab.location);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
