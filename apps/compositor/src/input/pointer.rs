//! Pointer motion, buttons and the cursor they show.
use super::{
    interaction::{InteractionSource, RESTORE_DRAG_THRESHOLD},
    targets::{PointerHit, SurfaceTarget, caption_hover_from},
};
use crate::{
    input::actions::Action,
    state::{DndCursor, State},
};
use floaters_core::WindowId;
use smithay::{
    backend::input::ButtonState,
    input::pointer::{ButtonEvent, CursorIcon, MotionEvent, PointerHandle, RelativeMotionEvent},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
};

const DOUBLE_CLICK_INTERVAL_MS: u32 = 400;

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

/// The compositor's own pointer image for what is under the pointer, `None` where the client
/// chooses.
#[derive(Clone, Copy, Debug)]
pub(super) struct TargetCursor(Option<CursorIcon>);

impl TargetCursor {
    fn over(target: Option<&SurfaceTarget>) -> Self {
        Self(match target {
            Some(SurfaceTarget::Decoration(_, hit)) => Some(hit.cursor()),
            Some(SurfaceTarget::Surface { .. }) => None,
            None => Some(CursorIcon::Default),
        })
    }
}

/// Where a pointer event moves the pointer.
#[derive(Clone, Copy)]
enum Movement<'a> {
    To(Point<f64, Logical>),
    By(&'a RelativeMotionEvent),
}

impl State {
    pub(crate) fn update_pointer_cursor(&mut self) {
        self.update_pointer_cursor_with(PointerHit::Unknown);
    }

    /// Ends pointer interactions whose window is gone, and shows the image that fits what is
    /// under the pointer. During an input batch the image waits for the batch's end.
    fn update_pointer_cursor_with(&mut self, hit: PointerHit<'_>) {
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
        // An item being dragged leaves its window behind, so that one may go out of sight.
        let ends_grab = hidden_grab && !self.is_dragging_item();
        if invalid_interaction || ends_grab || hidden_caption {
            self.cancel_pointer_input();
        }
        if self
            .title_bar_click
            .as_ref()
            .is_some_and(|click| !self.policy.is_visible(click.id))
        {
            self.title_bar_click = None;
        }
        let target = match hit {
            PointerHit::Unknown => None,
            PointerHit::Known(target) => Some(TargetCursor::over(target)),
        };
        if let Some(batch) = &mut self.input_batch {
            batch.cursor_changed(target);
        } else {
            self.show_pointer_cursor(target);
        }
    }

    /// Shows the pointer image for `target`, or for whatever is under the pointer when `None`.
    pub(super) fn show_pointer_cursor(&mut self, target: Option<TargetCursor>) {
        self.cursor_override = self.compositor_cursor(target);
        self.update_cursor();
    }

    /// Aims the resting pointer, or the item it drags, at the scene about to be drawn, and
    /// returns the caption button under it.
    ///
    /// A window that opens, closes or moves changes the surface under the pointer without any
    /// motion event. Clients hear of it only when the surface changes.
    pub(crate) fn refresh_hover(&mut self) -> Option<(WindowId, Action)> {
        let target = self.pointer_target();
        if self.pointer_constraint.is_some() {
            self.sync_pointer_constraint_with(PointerHit::Known(target.as_ref()));
        }
        let under = match &target {
            Some(SurfaceTarget::Surface { focus, .. }) => Some(&focus.0),
            Some(SurfaceTarget::Decoration(..)) | None => None,
        };
        let stale = if self.is_dragging_item() {
            self.drag_target.as_ref() != under
        } else {
            self.pointer_follows_scene()
                && self
                    .seat
                    .get_pointer()
                    .is_some_and(|pointer| pointer.current_focus().as_ref() != under)
        };
        if stale {
            self.motion(self.pointer_location, self.clock.now().as_millis());
        }
        caption_hover_from(target.as_ref())
    }

    /// Whether scene changes may move pointer focus. A grab, constraint or drag holds on to its
    /// target, and a stylus out of range or an unfocused nested window has no pointer to aim.
    fn pointer_follows_scene(&self) -> bool {
        self.pointer_constraint.is_none()
            && !self.is_window_operation_active()
            && !self.secure.is_moving()
            && !self.stylus.is_away()
            && !self
                .seat
                .get_pointer()
                .is_some_and(|pointer| pointer.is_grabbed())
            && self
                .nested
                .as_ref()
                .is_none_or(|nested| nested.window.has_focus())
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

    /// Whether the pointer holds an item of a client's drag-and-drop.
    pub(crate) fn is_dragging_item(&self) -> bool {
        self.dnd_cursor != DndCursor::Inactive
            && self
                .seat
                .get_pointer()
                .is_some_and(|pointer| pointer.is_grabbed())
    }

    /// Takes the pointer from the clients for an overlay that has just opened over them. An item
    /// being dragged stays on the cursor, so it can be dropped once the overlay is gone.
    pub(crate) fn give_pointer_to_overlay(&mut self) {
        if !self.is_dragging_item() {
            self.cancel_pointer_input();
            return;
        }
        if let Some(mut grab) = self.popup_grab.take() {
            grab.ungrab(smithay::desktop::PopupUngrabStrategy::All);
        }
        self.motion(self.pointer_location, self.clock.now().as_millis());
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
        if self.secure.is_moving() || self.overview.is_carrying() || self.drags_overview() {
            return Some(CursorIcon::Grabbing);
        }
        self.interaction.as_ref().map(|interaction| {
            interaction.edge.map_or(
                CursorIcon::Grabbing,
                crate::window::decorations::resize_cursor,
            )
        })
    }

    fn compositor_cursor(&self, target: Option<TargetCursor>) -> Option<CursorIcon> {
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
        let TargetCursor(icon) =
            target.unwrap_or_else(|| TargetCursor::over(self.pointer_target().as_ref()));
        icon
    }

    /// Moves the pointer to `position` and tells the client under it.
    pub(crate) fn motion(&mut self, position: Point<f64, Logical>, time: u32) {
        self.move_pointer(Movement::To(position), time);
    }

    /// Moves the pointer by the motion of a relative device. The client gets the relative
    /// motion, also where a constraint holds the pointer, and then the pointer's new position.
    /// The corners of a screen hold the pointer back from the next one.
    pub(crate) fn device_motion(&mut self, event: &RelativeMotionEvent, time: u32) {
        self.move_pointer(Movement::By(event), time);
    }

    /// The place on a screen that `movement` towards `position` gets to.
    fn reachable_position(
        &self,
        movement: &Movement<'_>,
        position: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        self.clamp_pointer_position(match movement {
            Movement::To(_) => position,
            Movement::By(_) => self.stop_at_corners(position),
        })
    }

    fn move_pointer(&mut self, movement: Movement<'_>, time: u32) {
        let (Movement::To(finite) | Movement::By(&RelativeMotionEvent { delta: finite, .. })) =
            movement;
        if !finite.x.is_finite() || !finite.y.is_finite() {
            return;
        }
        // Releasing a constraint can move the pointer, so where a motion leads is known after.
        self.verify_pointer_constraint();
        let (position, relative) = match movement {
            Movement::To(position) => (position, None),
            Movement::By(event) => (
                self.pointer_location + event.delta,
                Some(event).filter(|event| {
                    event.delta_unaccel.x.is_finite()
                        && event.delta_unaccel.y.is_finite()
                        && !self.is_window_operation_active()
                }),
            ),
        };
        let Some(position) = self.constrained_pointer_position(position) else {
            if let Some(pointer) = self.seat.get_pointer() {
                if let Some(event) = relative {
                    pointer.relative_motion(self, self.constraint_focus(), event);
                }
                pointer.frame(self);
            }
            return;
        };
        let Some(position) = self.reachable_position(&movement, position) else {
            if let Some(event) = relative
                && let Some(pointer) = self.seat.get_pointer()
            {
                pointer.relative_motion(self, self.pointer_motion_focus(), event);
            }
            return;
        };
        let old_cursor = if self
            .input_batch
            .as_ref()
            .is_some_and(super::batch::InputBatch::has_moved_pointer)
        {
            None
        } else {
            crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location)
        };
        self.pointer_location = position;
        self.switcher_motion();
        self.overview_motion();
        self.screenshot_motion();
        self.dialog_motion();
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
            if self.dnd_cursor != DndCursor::Inactive {
                self.drag_target = focus.as_ref().map(|(surface, _)| surface.clone());
            }
            // The surface the pointer comes from gets the relative motion, which goes ahead of
            // the position it leads to. The focus passed along only aims a grab that ends.
            if let Some(event) = relative {
                pointer.relative_motion(self, focus.clone(), event);
            }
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
            self.sync_pointer_constraint_with(PointerHit::Known(target.as_ref()));
        }
        self.update_pointer_cursor_with(PointerHit::Known(target.as_ref()));
        if let Some(batch) = &mut self.input_batch {
            batch.pointer_moved_from(old_cursor);
        } else {
            self.request_cursor_update(old_cursor);
        }
        self.highlight_caption(target.as_ref());
    }

    /// Redraws when the pointer went onto or off a caption button.
    fn highlight_caption(&mut self, target: Option<&SurfaceTarget>) {
        let hovered = caption_hover_from(target);
        if std::mem::replace(&mut self.last_caption_hover, hovered) != hovered {
            self.request_redraw();
        }
    }

    /// Sends relative motion alone, for a device whose position arrives separately.
    pub(crate) fn relative_motion(&mut self, event: &RelativeMotionEvent) {
        if !event.delta.x.is_finite()
            || !event.delta.y.is_finite()
            || !event.delta_unaccel.x.is_finite()
            || !event.delta_unaccel.y.is_finite()
            || self.is_window_operation_active()
        {
            return;
        }
        self.verify_pointer_constraint();
        if let Some(pointer) = self.seat.get_pointer() {
            let focus = self
                .constraint_focus()
                .or_else(|| self.pointer_motion_focus());
            pointer.relative_motion(self, focus, event);
        }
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
        // Letting go of an item ends its drag, whatever covers the desktop.
        let lets_go = state == ButtonState::Released
            && self.pointer_buttons.contains(&button)
            && self.is_dragging_item();
        if !lets_go
            && (self.screenshot_button(button, state)
                || self.switcher_button(button, state)
                || self.overview_button(button, state))
        {
            return;
        }
        if self.dialog_button(button, state) {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let dropping = self.dnd_cursor != DndCursor::Inactive;
        let mut target = self.pointer_target();
        if !self.is_window_operation_active() {
            let constrained = self.pointer_constraint.is_some();
            self.sync_pointer_constraint_with(PointerHit::Known(target.as_ref()));
            let changed = self.pointer_constraint.is_some() != constrained;
            if changed || !self.client_knows_pointer(&pointer, target.as_ref()) {
                self.motion(self.pointer_location, time);
                target = self.pointer_target();
            } else {
                self.highlight_caption(target.as_ref());
            }
        }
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
            if self.window_button_press(button, time, previous_title_click, target.as_ref()) {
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
        // A drop gives the pointer back to the surface under it.
        self.update_pointer_cursor_with(if dropping {
            PointerHit::Unknown
        } else {
            PointerHit::Known(target.as_ref())
        });
    }

    /// Whether the last pointer events sent already say that the pointer is at its position on
    /// `target`. A window can move or appear under a resting pointer, and grabs that end hand
    /// focus to what the last motion found, so those need a motion before a button.
    fn client_knows_pointer(
        &self,
        pointer: &PointerHandle<Self>,
        target: Option<&SurfaceTarget>,
    ) -> bool {
        let under = match target {
            Some(SurfaceTarget::Surface { focus, .. }) => Some(focus),
            Some(SurfaceTarget::Decoration(..)) | None => None,
        };
        self.popup_grab.is_none()
            && self.dnd_cursor == DndCursor::Inactive
            && pointer.current_location() == self.pointer_location
            && pointer.current_focus_and_origin().as_ref() == under
    }

    fn window_button_press(
        &mut self,
        button: u32,
        time: u32,
        previous_title_click: Option<TitleBarClick>,
        target: Option<&SurfaceTarget>,
    ) -> bool {
        if self.start_modifier_interaction(button, target) {
            return true;
        }
        match target {
            Some(&SurfaceTarget::Decoration(id, hit)) => {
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
            Some(&SurfaceTarget::Surface {
                window: Some(id), ..
            }) => {
                self.focus(id);
                false
            }
            Some(SurfaceTarget::Surface { window: None, .. }) | None => false,
        }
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
}
