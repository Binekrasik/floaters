//! Multi-touch dispatch and independent slot grabs.
use crate::{
    actions::Action,
    input::{SurfaceTarget, interaction_geometry, restored_drag_geometry, rounded_i32},
    protocol::State,
    tiling::TileDrag,
};
use floaters_core::{Placement, Rect, WindowId};
use smithay::{
    backend::input::TouchSlot,
    input::touch::{DownEvent, MotionEvent, UpEvent},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
};
use std::{collections::HashMap, time::Instant};

/// Maximum simultaneous touch slots tracked to bound memory and client state.
const MAX_TOUCH_SLOTS: usize = 32;
/// Minimum drag distance before a touch drag restores a maximized window or moves a tile.
const TOUCH_RESTORE_THRESHOLD: f64 = 8.0;

#[derive(Clone)]
enum TouchSlotTarget {
    Surface {
        surface: WlSurface,
        window: Option<WindowId>,
        /// The `wl_touch.down` serial, which a client passes to start a move or resize.
        serial: Serial,
    },
    Caption {
        id: WindowId,
        action: Action,
    },
    Drag {
        id: WindowId,
        geometry: Rect,
        start: Point<f64, Logical>,
        placement: Placement,
        edge: Option<floaters_core::ResizeEdge>,
        moved: bool,
    },
    /// The finger moves the secure prompt.
    Prompt,
    /// The finger went down while the Alt+Tab switcher was open.
    Switcher,
    Consumed,
    None,
}

struct ActiveTouch {
    position: Point<f64, Logical>,
    target: TouchSlotTarget,
}

/// Multi-touch slot tracking, owned by the event-loop thread.
#[derive(Default)]
pub(crate) struct TouchState {
    slots: HashMap<TouchSlot, ActiveTouch>,
}

impl TouchState {
    /// Whether any finger is currently dragging or resizing a window.
    pub(crate) fn is_dragging(&self) -> bool {
        self.slots
            .values()
            .any(|active| matches!(active.target, TouchSlotTarget::Drag { .. }))
    }

    /// Whether any finger is currently resizing `id`.
    pub(crate) fn is_resizing(&self, id: WindowId) -> bool {
        self.slots.values().any(|active| {
            matches!(
                active.target,
                TouchSlotTarget::Drag {
                    id: drag_id,
                    edge: Some(_),
                    ..
                } if drag_id == id
            )
        })
    }

    /// The tile a finger is resizing, if any.
    pub(crate) fn resized_tile(&self) -> Option<WindowId> {
        self.slots.values().find_map(|active| match active.target {
            TouchSlotTarget::Drag {
                id,
                placement: Placement::Snapped(_),
                edge: Some(_),
                ..
            } => Some(id),
            _ => None,
        })
    }

    /// Position of a finger currently move-dragging `id`, if any.
    pub(crate) fn move_position(&self, id: WindowId) -> Option<Point<f64, Logical>> {
        self.slots.values().find_map(|active| {
            matches!(
                active.target,
                TouchSlotTarget::Drag {
                    id: drag_id,
                    edge: None,
                    ..
                } if drag_id == id
            )
            .then_some(active.position)
        })
    }

    /// Re-anchors any active move drag on `id` after the client changes its floating size.
    pub(crate) fn update_move_geometry(&mut self, id: WindowId, applied: Rect) {
        for active in self.slots.values_mut() {
            if let TouchSlotTarget::Drag {
                id: drag_id,
                geometry,
                start,
                edge: None,
                ..
            } = &mut active.target
                && *drag_id == id
            {
                *geometry = applied;
                *start = active.position;
            }
        }
    }
}

impl State {
    pub(crate) fn touch_down(&mut self, slot: TouchSlot, position: Point<f64, Logical>, time: u32) {
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        if self.touch.slots.len() >= MAX_TOUCH_SLOTS && !self.touch.slots.contains_key(&slot) {
            return;
        }
        self.super_tap = None;
        // Nothing covers the lock surfaces of a locked session.
        let locked = self.is_locked();
        let covered = !locked
            && (self.recovery_prompt.is_some()
                || self.screenshot.is_some()
                || self.confirm.is_some()
                || self.is_window_operation_active());
        if !locked && !covered && self.switcher.is_open() {
            self.touch.slots.insert(
                slot,
                ActiveTouch {
                    position,
                    target: TouchSlotTarget::Switcher,
                },
            );
            self.switcher_touch_down(slot, position);
            return;
        }
        if covered {
            self.touch.slots.insert(
                slot,
                ActiveTouch {
                    position,
                    target: TouchSlotTarget::Consumed,
                },
            );
            return;
        }
        if self.dismiss_popups_outside_at(position) {
            self.touch.slots.insert(
                slot,
                ActiveTouch {
                    position,
                    target: TouchSlotTarget::Consumed,
                },
            );
            return;
        }
        let target = match self.coarse_target_at(position) {
            Some(SurfaceTarget::Surface {
                focus: (surface, mut origin),
                window,
            }) => {
                if let Some(id) = window {
                    self.focus(id);
                    if let Some(updated) = self.surface_origin_for(&surface) {
                        origin = updated;
                    }
                }
                self.lock_surface_pressed(&surface);
                let serial = SERIAL_COUNTER.next_serial();
                self.record_input_serial(serial, Some(surface.clone()));
                if let Some(touch) = self.seat.get_touch() {
                    touch.down(
                        self,
                        Some((surface.clone(), origin)),
                        &DownEvent {
                            slot,
                            location: position,
                            serial,
                            time,
                        },
                    );
                }
                TouchSlotTarget::Surface {
                    surface,
                    window,
                    serial,
                }
            }
            Some(SurfaceTarget::Decoration(id, hit)) => {
                self.focus(id);
                self.start_touch_decoration(id, hit, position)
            }
            None => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.down(
                        self,
                        None,
                        &DownEvent {
                            slot,
                            location: position,
                            serial: SERIAL_COUNTER.next_serial(),
                            time,
                        },
                    );
                }
                TouchSlotTarget::None
            }
        };
        self.touch
            .slots
            .insert(slot, ActiveTouch { position, target });
    }

    pub(crate) fn touch_motion(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Logical>,
        time: u32,
    ) {
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        if !self.touch.slots.contains_key(&slot) {
            return;
        }
        if let Some(active) = self.touch.slots.get_mut(&slot) {
            active.position = position;
        }
        let target = self
            .touch
            .slots
            .get(&slot)
            .map(|active| active.target.clone());
        match target {
            Some(TouchSlotTarget::Surface { .. }) => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.motion(
                        self,
                        None,
                        &MotionEvent {
                            slot,
                            location: position,
                            time,
                        },
                    );
                }
            }
            Some(TouchSlotTarget::Drag { .. }) => {
                self.update_touch_drag(slot, position);
            }
            Some(TouchSlotTarget::Prompt) => self.update_prompt_touch_move(slot, position),
            Some(TouchSlotTarget::Switcher) => self.switcher_touch_motion(slot, position),
            Some(
                TouchSlotTarget::Caption { .. } | TouchSlotTarget::Consumed | TouchSlotTarget::None,
            )
            | None => {}
        }
    }

    pub(crate) fn touch_up(&mut self, slot: TouchSlot, time: u32) {
        let Some(active) = self.touch.slots.remove(&slot) else {
            return;
        };
        match active.target {
            TouchSlotTarget::Surface { .. } | TouchSlotTarget::None => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.up(
                        self,
                        &UpEvent {
                            slot,
                            serial: SERIAL_COUNTER.next_serial(),
                            time,
                        },
                    );
                }
            }
            TouchSlotTarget::Caption { id, action } => {
                if matches!(
                    self.target_at(active.position),
                    Some(SurfaceTarget::Decoration(target, crate::decorations::Hit::Caption(hit)))
                    if target == id && hit == action
                ) {
                    self.apply_action(action, Some(id));
                }
            }
            TouchSlotTarget::Drag {
                id,
                geometry,
                start,
                placement,
                edge,
                moved,
            } => {
                self.set_resizing(id, false);
                if matches!(placement, Placement::Snapped(_)) {
                    if self.animations.is_dragged(id) {
                        self.release_tile(&TileDrag {
                            id,
                            grabbed: geometry,
                            start,
                            position: active.position,
                        });
                    }
                } else if edge.is_none() && moved {
                    self.snap_at_position(id, active.position);
                }
                self.sync_animations();
                self.request_redraw();
                if !self.is_window_operation_active() {
                    self.release_x11_pointer_grab(true);
                    self.motion(self.pointer_location, time);
                }
            }
            TouchSlotTarget::Prompt => self.end_prompt_touch_move(Some(slot), time),
            TouchSlotTarget::Switcher => self.switcher_touch_up(slot),
            TouchSlotTarget::Consumed => {}
        }
    }

    pub(crate) fn touch_frame(&mut self) {
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
    }

    pub(crate) fn touch_cancel(&mut self) {
        let held_switcher = self
            .touch
            .slots
            .values()
            .any(|active| matches!(active.target, TouchSlotTarget::Switcher));
        let drag_ids: Vec<WindowId> = self
            .touch
            .slots
            .values()
            .filter_map(|active| match active.target {
                TouchSlotTarget::Drag { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        self.touch.slots.clear();
        if held_switcher {
            self.cancel_switcher_press();
        }
        for id in drag_ids {
            self.set_resizing(id, false);
            self.return_tile(id);
        }
        self.end_prompt_touch_move(None, self.clock.now().as_millis());
        if !self.is_window_operation_active() {
            self.release_x11_pointer_grab(false);
        }
        if let Some(touch) = self.seat.get_touch() {
            touch.cancel(self);
        }
    }

    pub(crate) fn cancel_surface_touch(&mut self, surface: &WlSurface) {
        let affected = self.touch.slots.values().any(|active| {
            matches!(&active.target, TouchSlotTarget::Surface { surface: target, .. } if target == surface)
        });
        if affected {
            self.touch_cancel();
        }
    }

    pub(crate) fn cancel_window_touch(&mut self, id: WindowId) {
        let affected = self.touch.slots.values().any(|active| match active.target {
            TouchSlotTarget::Surface { window, .. } => window == Some(id),
            TouchSlotTarget::Caption { id: target, .. }
            | TouchSlotTarget::Drag { id: target, .. } => target == id,
            TouchSlotTarget::Prompt
            | TouchSlotTarget::Switcher
            | TouchSlotTarget::Consumed
            | TouchSlotTarget::None => false,
        });
        if affected {
            self.touch_cancel();
        }
    }

    /// Turns the touch point that pressed `surface` with `serial` into a compositor move or
    /// resize, as a client asks for with `xdg_toplevel.move` or `resize` on a touch down.
    ///
    /// Returns whether `serial` belongs to a touch point, so the caller stops looking for
    /// another input that owns it.
    pub(crate) fn start_touch_client_interaction(
        &mut self,
        surface: &WlSurface,
        serial: Serial,
        edge: Option<floaters_core::ResizeEdge>,
    ) -> bool {
        let Some((slot, position)) = self.touch.slots.iter().find_map(|(slot, active)| {
            matches!(
                &active.target,
                TouchSlotTarget::Surface { surface: pressed, serial: down, .. }
                    if *down == serial && root_surface(pressed) == *surface
            )
            .then_some((*slot, active.position))
        }) else {
            return false;
        };
        if !self.authorized_serial(serial, surface) {
            return true;
        }
        let Some(id) = self.window_id(surface) else {
            return true;
        };
        let target = self.begin_touch_drag(id, edge, position);
        if matches!(target, TouchSlotTarget::Consumed) {
            return true;
        }
        // The compositor owns the touch point from here, so the client sees it lift.
        self.lift_client_touch(slot);
        if let Some(active) = self.touch.slots.get_mut(&slot) {
            active.target = target;
        }
        self.lift_client_touches();
        self.clear_pointer_focus_if_ungrabbed();
        self.clear_stylus_tablet_focus();
        true
    }

    /// Takes the finger that pressed the secure prompt `surface` with `serial` away from the
    /// prompter, so the compositor moves the prompt with it. Returns its slot and position, or
    /// `None` when no finger still down on `surface` pressed with `serial`.
    pub(crate) fn claim_prompt_touch(
        &mut self,
        surface: &WlSurface,
        serial: Serial,
    ) -> Option<(TouchSlot, Point<f64, Logical>)> {
        let (slot, position) = self.touch.slots.iter().find_map(|(slot, active)| {
            matches!(
                &active.target,
                TouchSlotTarget::Surface { surface: pressed, serial: down, .. }
                    if *down == serial && root_surface(pressed) == *surface
            )
            .then_some((*slot, active.position))
        })?;
        self.lift_client_touch(slot);
        if let Some(active) = self.touch.slots.get_mut(&slot) {
            active.target = TouchSlotTarget::Prompt;
        }
        self.lift_client_touches();
        self.clear_pointer_focus_if_ungrabbed();
        self.clear_stylus_tablet_focus();
        Some((slot, position))
    }

    /// Lifts every touch point still owned by a client surface, as when a compositor drag
    /// takes over input, so clients receive no touch motion while a window or prompt moves.
    pub(crate) fn lift_client_touches(&mut self) {
        let slots: Vec<TouchSlot> = self
            .touch
            .slots
            .iter()
            .filter_map(|(slot, active)| {
                matches!(active.target, TouchSlotTarget::Surface { .. }).then_some(*slot)
            })
            .collect();
        for slot in slots {
            self.lift_client_touch(slot);
            if let Some(active) = self.touch.slots.get_mut(&slot) {
                active.target = TouchSlotTarget::Consumed;
            }
        }
    }

    /// Sends the client holding the finger on `slot` an `up`, as the compositor takes it over.
    fn lift_client_touch(&mut self, slot: TouchSlot) {
        if let Some(touch) = self.seat.get_touch() {
            touch.up(
                self,
                &UpEvent {
                    slot,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: self.clock.now().as_millis(),
                },
            );
            touch.frame(self);
        }
    }

    fn start_touch_decoration(
        &mut self,
        id: WindowId,
        hit: crate::decorations::Hit,
        position: Point<f64, Logical>,
    ) -> TouchSlotTarget {
        match hit {
            crate::decorations::Hit::Caption(action) => TouchSlotTarget::Caption { id, action },
            crate::decorations::Hit::Resize(edge) => {
                let target = self.begin_touch_drag(id, Some(edge), position);
                if matches!(target, TouchSlotTarget::Drag { .. }) {
                    self.lift_client_touches();
                    self.clear_pointer_focus_if_ungrabbed();
                    self.clear_stylus_tablet_focus();
                }
                target
            }
            crate::decorations::Hit::TitleBar => {
                let target = self.begin_touch_drag(id, None, position);
                if matches!(target, TouchSlotTarget::Drag { .. }) {
                    self.lift_client_touches();
                    self.clear_pointer_focus_if_ungrabbed();
                    self.clear_stylus_tablet_focus();
                }
                target
            }
        }
    }

    fn begin_touch_drag(
        &mut self,
        id: WindowId,
        edge: Option<floaters_core::ResizeEdge>,
        position: Point<f64, Logical>,
    ) -> TouchSlotTarget {
        let Some(window) = self.policy.window(id) else {
            return TouchSlotTarget::Consumed;
        };
        let placement = window.placement();
        if self.is_locked()
            || self.is_window_operation_active()
            || placement == Placement::Fullscreen
        {
            return TouchSlotTarget::Consumed;
        }
        let Some(edge) = self.interaction_edge(id, edge) else {
            return TouchSlotTarget::Consumed;
        };
        let geometry = if edge.is_some() && placement != Placement::Floating {
            window.geometry()
        } else {
            self.animations
                .rect(id, window.geometry(), Instant::now())
                .rounded_rect()
                .unwrap_or(window.geometry())
        };
        self.set_resizing(id, edge.is_some());
        TouchSlotTarget::Drag {
            id,
            geometry,
            start: position,
            placement,
            edge,
            moved: false,
        }
    }

    fn update_touch_drag(&mut self, slot: TouchSlot, position: Point<f64, Logical>) {
        let Some(active) = self.touch.slots.get_mut(&slot) else {
            return;
        };
        let TouchSlotTarget::Drag {
            id,
            geometry,
            start,
            placement,
            edge,
            moved,
        } = &mut active.target
        else {
            return;
        };
        let id = *id;
        let edge = *edge;
        let delta = position - *start;
        *moved |= delta.x.hypot(delta.y) >= TOUCH_RESTORE_THRESHOLD;
        let (Some(dx), Some(dy)) = (rounded_i32(delta.x), rounded_i32(delta.y)) else {
            return;
        };
        if matches!(placement, Placement::Snapped(_)) {
            let grabbed = *geometry;
            if let Some(edge) = edge {
                if let Some(rect) = interaction_geometry(grabbed, dx, dy, Some(edge)) {
                    self.resize_tile(id, rect, edge);
                }
            } else if *moved {
                let start = *start;
                self.drag_tile(&TileDrag {
                    id,
                    grabbed,
                    start,
                    position,
                });
            }
            return;
        }
        if *placement != Placement::Floating {
            if delta.x.hypot(delta.y) < TOUCH_RESTORE_THRESHOLD {
                return;
            }
            let current_geometry = *geometry;
            let start_point = *start;
            if self.policy.restore(id).is_err() {
                return;
            }
            let Some(restored) = self.policy.window(id).map(floaters_core::Window::geometry) else {
                return;
            };
            let Some(next) = restored_drag_geometry(current_geometry, restored, start_point) else {
                return;
            };
            if let Some(active) = self.touch.slots.get_mut(&slot)
                && let TouchSlotTarget::Drag {
                    geometry,
                    placement,
                    ..
                } = &mut active.target
            {
                *geometry = next;
                *placement = Placement::Floating;
            }
        }
        let Some(base_geometry) =
            self.touch
                .slots
                .get(&slot)
                .and_then(|active| match active.target {
                    TouchSlotTarget::Drag { geometry, .. } => Some(geometry),
                    _ => None,
                })
        else {
            return;
        };
        let Some(rect) = interaction_geometry(base_geometry, dx, dy, edge) else {
            return;
        };
        let Some(old_output) = self.policy.window(id).map(floaters_core::Window::output) else {
            return;
        };
        let result = if let Some(edge) = edge {
            self.policy.resize(id, rect, edge)
        } else {
            let Some(output) = self
                .output_areas()
                .into_iter()
                .find(|(_, area)| area.contains(position.x, position.y))
                .map(|(output, _)| output)
            else {
                return;
            };
            self.policy.move_resize(id, output, rect)
        };
        if result.is_ok() {
            self.configure_interaction(id, old_output);
        }
    }
}

pub(crate) fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
        root = parent;
    }
    root
}
