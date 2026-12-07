//! Multi-touch dispatch, independent slot grabs, and background-blurred fading touch trails.
use crate::{
    actions::Action,
    input::{SurfaceTarget, interaction_geometry, restored_drag_geometry, rounded_i32},
    protocol::State,
    scene::{
        SceneElement,
        blur::{BackdropKey, Backdrops},
    },
};
use floaters_core::{Placement, Rect, WindowId};
use floaters_vulkan::{BlurSettings, Error, VulkanFrame, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::TouchSlot,
        renderer::{
            element::{
                Element, Id, Kind, RenderElement, UnderlyingStorage,
                texture::{TextureBuffer, TextureRenderElement},
            },
            utils::CommitCounter,
        },
    },
    input::touch::{DownEvent, MotionEvent, UpEvent},
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Scale, Transform},
};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

/// Maximum simultaneous touch slots tracked to bound memory and client state.
const MAX_TOUCH_SLOTS: usize = 32;
/// Maximum fading trail stamps across all active touch points, staying well under `MAX_SCOPED_BACKDROPS`.
const MAX_TRAIL_POINTS: usize = 24;
/// Distance a touch point must move before spawning its trail, keeping stationary taps clean.
const TRAIL_MOVE_THRESHOLD: f64 = 2.0;
/// Spacing between consecutive trail stamps along a moving touch path, in logical pixels.
const TRAIL_STAMP_SPACING: f64 = 6.0;
/// Lifetime of each fading touch trail stamp.
const TRAIL_LIFETIME: Duration = Duration::from_millis(160);
/// Animation cadence while fading touch trails remain visible.
const TRAIL_TICK: Duration = Duration::from_millis(8);
/// Cached circular disc texture diameters, in physical pixels (2 px steps for a smooth taper).
const TRAIL_DIAMETERS: [i32; 7] = [8, 10, 12, 14, 16, 18, 20];
/// Minimum drag distance before a maximized or snapped window restores during a touch drag.
const TOUCH_RESTORE_THRESHOLD: f64 = 8.0;

#[derive(Clone)]
enum TouchSlotTarget {
    Surface {
        surface: WlSurface,
        window: Option<WindowId>,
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
    Consumed,
    None,
}

struct ActiveTouch {
    position: Point<f64, Logical>,
    down_position: Point<f64, Logical>,
    last_trail: Point<f64, Logical>,
    moved: bool,
    target: TouchSlotTarget,
}

struct TrailPoint {
    id: u64,
    disc_id: Id,
    position: Point<f64, Logical>,
    created: Instant,
}

/// One circular translucent touch-trail disc with its own stable element identity.
#[derive(Debug)]
pub(crate) struct TrailDiscElement {
    id: Id,
    texture: TextureRenderElement<VulkanTexture>,
}

impl Element for TrailDiscElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.texture.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.texture.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.texture.geometry(scale)
    }
    fn alpha(&self) -> f32 {
        self.texture.alpha()
    }
    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for TrailDiscElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        <TextureRenderElement<VulkanTexture> as RenderElement<VulkanRenderer>>::draw(
            &self.texture,
            frame,
            src,
            dst,
            damage,
            opaque,
        )
    }
    fn underlying_storage(&self, _: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Multi-touch tracking and background-blurred fading trails, owned by the event-loop thread.
pub(crate) struct TouchState {
    slots: HashMap<TouchSlot, ActiveTouch>,
    trails: VecDeque<TrailPoint>,
    next_trail_id: u64,
    disc_textures: [Option<TextureBuffer<VulkanTexture>>; TRAIL_DIAMETERS.len()],
}

impl Default for TouchState {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            trails: VecDeque::with_capacity(MAX_TRAIL_POINTS),
            next_trail_id: 1,
            disc_textures: std::array::from_fn(|_| None),
        }
    }
}

impl TouchState {
    pub(crate) fn has_trails(&self) -> bool {
        !self.trails.is_empty()
    }

    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        self.trails
            .retain(|point| now.saturating_duration_since(point.created) < TRAIL_LIFETIME);
        !self.trails.is_empty()
    }

    fn push_trail_stamp(&mut self, position: Point<f64, Logical>, now: Instant) {
        if self.trails.len() >= MAX_TRAIL_POINTS {
            self.trails.pop_front();
        }
        let id = self.next_trail_id;
        self.next_trail_id = self.next_trail_id.wrapping_add(1).max(1);
        self.trails.push_back(TrailPoint {
            id,
            disc_id: Id::new(),
            position,
            created: now,
        });
    }

    fn record_motion(
        &mut self,
        slot: TouchSlot,
        position: Point<f64, Logical>,
        now: Instant,
    ) -> bool {
        let Some(active) = self.slots.get_mut(&slot) else {
            return false;
        };
        active.position = position;
        if !active.moved {
            let delta = position - active.down_position;
            if delta.x.hypot(delta.y) < TRAIL_MOVE_THRESHOLD {
                return false;
            }
            active.moved = true;
            let origin = active.down_position;
            active.last_trail = origin;
        }
        let from = active.last_trail;
        let delta = position - from;
        let distance = delta.x.hypot(delta.y);
        if distance < TRAIL_STAMP_SPACING {
            return false;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "step count is clamped to a small positive integer"
        )]
        let steps = ((distance / TRAIL_STAMP_SPACING).floor() as usize).clamp(1, 6);
        let mut points = Vec::with_capacity(steps);
        for step in 1..=steps {
            #[expect(clippy::cast_precision_loss, reason = "steps is at most 6")]
            let t = step as f64 / steps as f64;
            points.push(Point::from((from.x + delta.x * t, from.y + delta.y * t)));
        }
        active.last_trail = position;
        for point in points {
            self.push_trail_stamp(point, now);
        }
        true
    }

    /// Front-to-back elements for all live fading touch trails on `output_bounds` at `origin`.
    ///
    /// Drawn on the top-most layer behind the cursor: subtle translucent discs sit in front of
    /// circular backdrop blurs so each blur reads only the desktop beneath the trail.
    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        origin: (i32, i32),
        output_bounds: Option<Rectangle<i32, Physical>>,
        allow_blur: bool,
        backdrops: &mut Backdrops,
        now: Instant,
    ) -> Vec<SceneElement> {
        self.tick(now);
        if self.trails.is_empty() {
            return Vec::new();
        }
        let blur_base = trail_blur_settings();
        let mut tints = Vec::with_capacity(self.trails.len());
        let mut blurs = Vec::with_capacity(self.trails.len());
        for index in (0..self.trails.len()).rev() {
            let point = &self.trails[index];
            let age = now.saturating_duration_since(point.created);
            if age >= TRAIL_LIFETIME {
                continue;
            }
            let progress = (age.as_secs_f32() / TRAIL_LIFETIME.as_secs_f32()).clamp(0.0, 1.0);
            let strength = (1.0 - progress).powf(1.6);
            if strength <= 0.03 {
                continue;
            }
            let size_slot = trail_size_index(strength);
            let diameter = TRAIL_DIAMETERS[size_slot];
            let half = f64::from(diameter) * 0.5;
            let Some(local_x) = rounded_i32(point.position.x - f64::from(origin.0) - half) else {
                continue;
            };
            let Some(local_y) = rounded_i32(point.position.y - f64::from(origin.1) - half) else {
                continue;
            };
            let region = Rectangle::new((local_x, local_y).into(), (diameter, diameter).into());
            if output_bounds.is_some_and(|bounds| !bounds.overlaps(region)) {
                continue;
            }
            let disc_id = point.disc_id.clone();
            let trail_id = point.id;
            if let Ok(texture) = self.disc_texture(renderer, size_slot) {
                tints.push(
                    TrailDiscElement {
                        id: disc_id,
                        texture: TextureRenderElement::from_texture_buffer(
                            (f64::from(local_x), f64::from(local_y)),
                            texture,
                            Some(strength * 0.24),
                            None,
                            None,
                            Kind::Unspecified,
                        ),
                    }
                    .into(),
                );
            }
            if allow_blur && strength > 0.06 {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "trail diameters are at most 24 px"
                )]
                let radius = diameter as f32 * 0.5;
                if let Some(backdrop) = backdrops.element(
                    BackdropKey::TouchTrail(trail_id),
                    region,
                    radius,
                    blur_base.at_strength(strength),
                ) {
                    blurs.push(backdrop.into());
                }
            }
        }
        tints.extend(blurs);
        tints
    }

    fn disc_texture(
        &mut self,
        renderer: &mut VulkanRenderer,
        slot: usize,
    ) -> Result<&TextureBuffer<VulkanTexture>, Error> {
        if self.disc_textures[slot].is_none() {
            let diameter = TRAIL_DIAMETERS[slot];
            let pixels = trail_disc_pixels(diameter);
            self.disc_textures[slot] = Some(TextureBuffer::from_memory(
                renderer,
                &pixels,
                Fourcc::Argb8888,
                (diameter, diameter),
                false,
                1,
                Transform::Normal,
                None,
            )?);
        }
        Ok(self.disc_textures[slot]
            .as_ref()
            .expect("trail disc texture initialized"))
    }
}

fn trail_blur_settings() -> BlurSettings {
    BlurSettings::new(4.5, 1, 1.04, 1.01, [0.02, 0.024, 0.032])
        .expect("static touch trail blur settings are valid")
}

fn trail_size_index(strength: f32) -> usize {
    [0.14, 0.28, 0.42, 0.56, 0.72, 0.86]
        .into_iter()
        .filter(|threshold| strength >= *threshold)
        .count()
}

/// Soft frosted circular disc in premultiplied ARGB8888 for the touch trail tint.
fn trail_disc_pixels(diameter: i32) -> Vec<u8> {
    let size = usize::try_from(diameter).expect("positive trail diameter");
    let mut pixels = vec![0u8; size * size * 4];
    #[expect(
        clippy::cast_precision_loss,
        reason = "trail diameters are at most 24 px"
    )]
    let radius = diameter as f32 * 0.5;
    for y in 0..size {
        for x in 0..size {
            #[expect(
                clippy::cast_precision_loss,
                reason = "pixel coordinates are at most 24"
            )]
            let dx = x as f32 + 0.5 - radius;
            #[expect(
                clippy::cast_precision_loss,
                reason = "pixel coordinates are at most 24"
            )]
            let dy = y as f32 + 0.5 - radius;
            let dist = dx.hypot(dy);
            let edge = (radius - dist).clamp(0.0, 1.0);
            if edge <= 0.0 {
                continue;
            }
            let normalized = (dist / radius).clamp(0.0, 1.0);
            // Soft luminous center with a slight frosted rim highlight.
            let body = (1.0 - normalized * normalized) * 0.72 + 0.28;
            let rim = (1.0 - ((normalized - 0.82).abs() / 0.18).clamp(0.0, 1.0)) * 0.35;
            let alpha = (edge * (body + rim)).clamp(0.0, 1.0);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "normalized channel values in 0..=1 scale into u8"
            )]
            let a = (alpha * 255.0).round() as u8;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "premultiplied channel fits in u8"
            )]
            let r = (alpha * 238.0).round() as u8;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "premultiplied channel fits in u8"
            )]
            let g = (alpha * 244.0).round() as u8;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "premultiplied channel fits in u8"
            )]
            let b = (alpha * 255.0).round() as u8;
            let word =
                (u32::from(a) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
            let offset = (y * size + x) * 4;
            pixels[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
        }
    }
    pixels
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
        if self.recovery_prompt.is_some() || self.switcher.is_open() {
            self.touch.slots.insert(
                slot,
                ActiveTouch {
                    position,
                    down_position: position,
                    last_trail: position,
                    moved: false,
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
                    down_position: position,
                    last_trail: position,
                    moved: false,
                    target: TouchSlotTarget::Consumed,
                },
            );
            return;
        }
        let target = match self.target_at(position) {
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
                TouchSlotTarget::Surface { surface, window }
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
        self.touch.slots.insert(
            slot,
            ActiveTouch {
                position,
                down_position: position,
                last_trail: position,
                moved: false,
                target,
            },
        );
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
        let now = Instant::now();
        if self.touch.record_motion(slot, position, now) {
            self.sync_touch_trail_timer();
            self.request_redraw();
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
                id, edge, moved, ..
            } => {
                self.set_resizing(id, false);
                if edge.is_none() && moved {
                    self.snap_at_position(id, active.position);
                }
                self.sync_animations();
                self.request_redraw();
            }
            TouchSlotTarget::Consumed => {}
        }
    }

    pub(crate) fn touch_frame(&mut self) {
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
    }

    pub(crate) fn touch_cancel(&mut self) {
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
        for id in drag_ids {
            self.set_resizing(id, false);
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
            TouchSlotTarget::Consumed | TouchSlotTarget::None => false,
        });
        if affected {
            self.touch_cancel();
        }
    }

    pub(crate) fn sync_touch_trail_timer(&mut self) {
        if self.touch_trail_timer.is_some() || !self.touch.has_trails() {
            return;
        }
        match self
            .handle
            .insert_source(Timer::from_duration(TRAIL_TICK), |_, (), state| {
                let active = state.touch.tick(Instant::now());
                state.request_redraw();
                if active {
                    TimeoutAction::ToDuration(TRAIL_TICK)
                } else {
                    state.touch_trail_timer = None;
                    TimeoutAction::Drop
                }
            }) {
            Ok(token) => self.touch_trail_timer = Some(token),
            Err(error) => tracing::warn!(error = ?error.error, "register touch trail timer"),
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
                self.begin_touch_drag(id, Some(edge), position)
            }
            crate::decorations::Hit::TitleBar => self.begin_touch_drag(id, None, position),
        }
    }

    fn begin_touch_drag(
        &mut self,
        id: WindowId,
        edge: Option<floaters_core::ResizeEdge>,
        position: Point<f64, Logical>,
    ) -> TouchSlotTarget {
        let already_dragging = self.interaction.as_ref().is_some_and(|grab| grab.id == id)
            || self.touch.slots.values().any(|active| {
                matches!(active.target, TouchSlotTarget::Drag { id: other, .. } if other == id)
            });
        let Some(window) = self.policy.window(id) else {
            return TouchSlotTarget::Consumed;
        };
        let placement = window.placement();
        if already_dragging
            || placement == Placement::Fullscreen
            || (edge.is_some() && placement != Placement::Floating)
        {
            return TouchSlotTarget::Consumed;
        }
        let geometry = self
            .animations
            .rect(id, window.geometry(), Instant::now())
            .rounded_rect()
            .unwrap_or(window.geometry());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stationary_tap_spawns_no_trail_and_moving_touch_fades_within_lifetime() {
        let mut touch = TouchState::default();
        let slot = TouchSlot::from(Some(0));
        let start = Instant::now();
        touch.slots.insert(
            slot,
            ActiveTouch {
                position: (100.0, 100.0).into(),
                down_position: (100.0, 100.0).into(),
                last_trail: (100.0, 100.0).into(),
                moved: false,
                target: TouchSlotTarget::None,
            },
        );
        // Micro-jitter below movement threshold does not spawn a trail.
        assert!(!touch.record_motion(slot, (101.0, 100.5).into(), start));
        assert!(!touch.has_trails());

        // Moving across the screen spawns bounded trail stamps.
        assert!(touch.record_motion(slot, (150.0, 100.0).into(), start));
        assert!(touch.has_trails());
        assert!(touch.trails.len() <= MAX_TRAIL_POINTS);

        // Stamps survive mid-lifetime and expire once TRAIL_LIFETIME passes.
        assert!(touch.tick(start + Duration::from_millis(80)));
        assert!(!touch.tick(start + TRAIL_LIFETIME + Duration::from_millis(1)));
        assert!(!touch.has_trails());
    }

    #[test]
    fn multi_touch_trail_respects_global_backdrop_cap() {
        let mut touch = TouchState::default();
        let now = Instant::now();
        for finger in 0..8u32 {
            let slot = TouchSlot::from(Some(finger));
            let y = f64::from(finger) * 40.0;
            touch.slots.insert(
                slot,
                ActiveTouch {
                    position: (0.0, y).into(),
                    down_position: (0.0, y).into(),
                    last_trail: (0.0, y).into(),
                    moved: false,
                    target: TouchSlotTarget::None,
                },
            );
            for step in 1..=20 {
                let _ = touch.record_motion(slot, (f64::from(step) * 16.0, y).into(), now);
            }
        }
        assert_eq!(touch.trails.len(), MAX_TRAIL_POINTS);
    }

    #[test]
    fn trail_disc_pixels_are_centered_and_transparent_at_corners() {
        for diameter in TRAIL_DIAMETERS {
            let pixels = trail_disc_pixels(diameter);
            let size = usize::try_from(diameter).unwrap();
            assert_eq!(pixels.len(), size * size * 4);
            // Corner pixel (0, 0) lies outside the circle and stays transparent.
            let corner = u32::from_ne_bytes(pixels[0..4].try_into().unwrap());
            assert_eq!(corner >> 24, 0, "diameter {diameter}");
            // Center pixel has non-zero alpha.
            let mid = ((size / 2) * size + (size / 2)) * 4;
            let center = u32::from_ne_bytes(pixels[mid..mid + 4].try_into().unwrap());
            assert!(center >> 24 > 150, "diameter {diameter}");
        }
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;

    #[test]
    #[ignore = "requires a Vulkan device with exportable synchronization"]
    fn touch_trail_elements_pair_unique_disc_ids_with_scoped_backdrops() -> Result<(), Error> {
        let mut renderer = VulkanRenderer::new_offscreen()?;
        let mut touch = TouchState::default();
        let mut backdrops = Backdrops::default();
        let slot = TouchSlot::from(Some(0));
        let start = Instant::now();
        touch.slots.insert(
            slot,
            ActiveTouch {
                position: (40.0, 40.0).into(),
                down_position: (40.0, 40.0).into(),
                last_trail: (40.0, 40.0).into(),
                moved: false,
                target: TouchSlotTarget::None,
            },
        );
        assert!(touch.record_motion(slot, (120.0, 40.0).into(), start));
        let output = Some(Rectangle::from_size((256, 256).into()));
        let elements = touch.elements(
            &mut renderer,
            (0, 0),
            output,
            true,
            &mut backdrops,
            start + Duration::from_millis(16),
        );
        let disc_count = elements
            .iter()
            .filter(|element| matches!(element, SceneElement::TouchDisc(_)))
            .count();
        let blur_count = elements
            .iter()
            .filter(|element| matches!(element, SceneElement::Backdrop(_)))
            .count();
        assert!(disc_count >= 2 && disc_count == blur_count);
        let ids: std::collections::HashSet<_> = elements
            .iter()
            .filter(|element| matches!(element, SceneElement::TouchDisc(_)))
            .map(Element::id)
            .collect();
        assert_eq!(ids.len(), disc_count, "each trail stamp has its own Id");
        let finished = backdrops.finish(elements, crate::scene::blur::BackdropMode::Scoped, output);
        assert_eq!(finished.len(), disc_count + blur_count);
        Ok(())
    }
}
