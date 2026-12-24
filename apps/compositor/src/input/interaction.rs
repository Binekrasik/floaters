//! Interactive moves, resizes and tiling drags.
use super::{
    geometry::{interaction_geometry, restored_drag_geometry, rounded_i32},
    targets::SurfaceTarget,
};
use crate::{input::actions::Action, state::State, window::tiling::TileDrag};
use floaters_core::{Placement, Rect, ResizeEdge, Snap, WindowId};
use smithay::{
    backend::input::ButtonState,
    input::pointer::{
        AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
        GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
        GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData,
        MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
};

pub(super) const RESTORE_DRAG_THRESHOLD: f64 = 8.0;

pub(crate) struct Interaction {
    pub(crate) id: WindowId,
    pub(super) geometry: Rect,
    pub(super) pointer: Point<f64, Logical>,
    pub(super) placement: Placement,
    pub(super) edge: Option<ResizeEdge>,
    pub(super) source: InteractionSource,
    pub(super) moved: bool,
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
    pub(super) fn tile_drag(&self, position: Point<f64, Logical>) -> Option<TileDrag> {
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
pub(super) enum InteractionSource {
    Client,
    Compositor { button: u32 },
}

impl InteractionSource {
    pub(super) fn button(self) -> u32 {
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

impl State {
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

    /// Starts the move or resize that Super with `button` asks for on `target`, which is under
    /// the pointer.
    pub(super) fn start_modifier_interaction(
        &mut self,
        button: u32,
        target: Option<&SurfaceTarget>,
    ) -> bool {
        if !matches!(button, 0x110 | 0x111)
            || !self
                .seat
                .get_keyboard()
                .is_some_and(|keyboard| keyboard.modifier_state().logo)
        {
            return false;
        }
        let id = match target {
            Some(
                &SurfaceTarget::Decoration(id, _)
                | &SurfaceTarget::Surface {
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

    pub(super) fn snap_at_pointer(&mut self, id: WindowId) {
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

    pub(super) fn start_interaction(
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

    pub(super) fn update_interaction(&mut self) {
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

pub(super) fn tiling_action(area: Rect, pointer: Point<f64, Logical>) -> Option<Action> {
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
