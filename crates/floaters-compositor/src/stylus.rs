//! Artist-mode stylus (`zwp_tablet_manager_v2`) dispatch and the compressing dot cursor.
use crate::{actions::Action, input::SurfaceTarget, protocol::State, scene::SceneElement};
use floaters_core::WindowId;
use floaters_vulkan::{Error, VulkanFrame, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::{ButtonState, TabletToolCapabilities, TabletToolDescriptor, TabletToolType},
        renderer::{
            element::{
                Element, Id, Kind, RenderElement, UnderlyingStorage,
                texture::{TextureBuffer, TextureRenderElement},
            },
            utils::CommitCounter,
        },
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Scale, Transform},
    wayland::tablet_manager::{TabletDescriptor, TabletSeatTrait},
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// Pixel size of the square stylus dot texture; its hotspot is at the exact center.
const DOT_SIZE: i32 = 24;
const DOT_HOTSPOT: f64 = 12.0;
/// Quantized compression steps cached as textures (`0` = hover, `8` = fully compressed).
const COMPRESSION_STEPS: usize = 9;
/// Animation cadence for smooth stylus dot compression and release.
const COMPRESSION_TICK: Duration = Duration::from_millis(8);
/// Compression duration on tip landing or stylus button press.
const PRESS_DURATION_SECS: f32 = 0.035;
/// Expansion duration on release back to hover.
const RELEASE_DURATION_SECS: f32 = 0.045;

/// Optional artist-mode axes carried by a stylus proximity, motion, or tip event.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StylusAxes {
    pub(crate) pressure: Option<f64>,
    pub(crate) distance: Option<f64>,
    pub(crate) tilt: Option<(f64, f64)>,
    pub(crate) rotation: Option<f64>,
    pub(crate) slider: Option<f64>,
    pub(crate) wheel: Option<(f64, i32)>,
}

impl StylusAxes {
    pub(crate) fn any_present(self) -> bool {
        self.pressure.is_some()
            || self.distance.is_some()
            || self.tilt.is_some()
            || self.rotation.is_some()
            || self.slider.is_some()
            || self.wheel.is_some()
    }

    fn queue_on(self, tool: &smithay::wayland::tablet_manager::TabletToolHandle) {
        if let Some(pressure) = self.pressure
            && pressure.is_finite()
        {
            tool.pressure(pressure.clamp(0.0, 1.0));
        }
        if let Some(distance) = self.distance
            && distance.is_finite()
        {
            tool.distance(distance.clamp(0.0, 1.0));
        }
        if let Some((x, y)) = self.tilt
            && x.is_finite()
            && y.is_finite()
        {
            tool.tilt((x.clamp(-90.0, 90.0), y.clamp(-90.0, 90.0)));
        }
        if let Some(rotation) = self.rotation
            && rotation.is_finite()
        {
            tool.rotation(rotation);
        }
        if let Some(slider) = self.slider
            && slider.is_finite()
        {
            tool.slider_position(slider.clamp(-1.0, 1.0));
        }
        if let Some((degrees, clicks)) = self.wheel
            && degrees.is_finite()
        {
            tool.wheel(degrees, clicks);
        }
    }
}

/// Stylus dot cursor render element with a persistent identity and compression commit counter.
#[derive(Debug)]
pub(crate) struct StylusCursorElement {
    id: Id,
    commit: CommitCounter,
    texture: TextureRenderElement<VulkanTexture>,
}

impl Element for StylusCursorElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.commit
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.texture.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.texture.geometry(scale)
    }
    fn kind(&self) -> Kind {
        // Rendered on the composited layer so the mouse cursor keeps the hardware cursor plane
        // when both mouse and stylus are used at the same time.
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for StylusCursorElement {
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

struct ActiveStylus {
    tablet: TabletDescriptor,
    tool: TabletToolDescriptor,
    position: Point<f64, Logical>,
    tip_down: bool,
    pressure: f64,
    buttons: BTreeSet<u32>,
    grab: Option<WlSurface>,
    focused: Option<WlSurface>,
    decoration_grab: Option<(WindowId, Action)>,
    compression: f32,
    last_step_time: Instant,
}

impl ActiveStylus {
    fn target_compression(&self) -> f32 {
        if self.tip_down {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "clamped normalized pressure fits f32 cleanly"
            )]
            let pressure = self.pressure.clamp(0.0, 1.0) as f32;
            0.78 + 0.22 * pressure
        } else if !self.buttons.is_empty() {
            0.80
        } else {
            0.0
        }
    }

    fn advance(&mut self, now: Instant) -> bool {
        let target = self.target_compression();
        let diff = target - self.compression;
        if diff.abs() <= 0.005 {
            self.compression = target;
            self.last_step_time = now;
            return false;
        }
        let dt = now
            .saturating_duration_since(self.last_step_time)
            .as_secs_f32();
        self.last_step_time = now;
        let duration = if diff > 0.0 {
            PRESS_DURATION_SECS
        } else {
            RELEASE_DURATION_SECS
        };
        let step = (dt / duration).clamp(0.0, 1.0);
        if diff.abs() <= step {
            self.compression = target;
            false
        } else {
            self.compression += diff.signum() * step;
            true
        }
    }

    fn impulse_press(&mut self, now: Instant) {
        let target = self.target_compression();
        // Immediate tactile response on the press frame itself before easing completes.
        self.compression = self.compression.max(target * 0.65);
        self.last_step_time = now;
    }
}

/// Stylus proximity, tool grab, and cached compressing dot cursor textures.
pub(crate) struct StylusState {
    active: Option<ActiveStylus>,
    id: Id,
    commit: CommitCounter,
    last_rendered_step: Option<usize>,
    textures: [Option<TextureBuffer<VulkanTexture>>; COMPRESSION_STEPS],
}

impl Default for StylusState {
    fn default() -> Self {
        Self {
            active: None,
            id: Id::new(),
            commit: CommitCounter::default(),
            last_rendered_step: None,
            textures: std::array::from_fn(|_| None),
        }
    }
}

impl StylusState {
    pub(crate) fn is_animating(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| (active.target_compression() - active.compression).abs() > 0.005)
    }

    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        self.active
            .as_mut()
            .is_some_and(|active| active.advance(now))
    }

    /// Logical bounds of the stylus dot cursor when in proximity.
    pub(crate) fn bounds(&self) -> Option<Rectangle<i32, Logical>> {
        let pos = self.active.as_ref()?.position.to_i32_round::<i32>();
        Some(Rectangle::new(
            (
                pos.x.checked_sub(DOT_SIZE / 2)?,
                pos.y.checked_sub(DOT_SIZE / 2)?,
            )
                .into(),
            (DOT_SIZE, DOT_SIZE).into(),
        ))
    }

    /// Builds the stylus dot cursor element for an output at `origin`, if in proximity.
    pub(crate) fn element(
        &mut self,
        renderer: &mut VulkanRenderer,
        origin: (i32, i32),
        now: Instant,
    ) -> Result<Option<SceneElement>, Error> {
        let Some(active) = &mut self.active else {
            return Ok(None);
        };
        let _ = active.advance(now);
        let step = compression_step(active.compression);
        let position = active.position;
        if self.last_rendered_step != Some(step) {
            self.commit.increment();
            self.last_rendered_step = Some(step);
        }
        if self.textures[step].is_none() {
            let pixels = stylus_dot_pixels(step);
            self.textures[step] = Some(TextureBuffer::from_memory(
                renderer,
                &pixels,
                Fourcc::Argb8888,
                (DOT_SIZE, DOT_SIZE),
                false,
                1,
                Transform::Normal,
                None,
            )?);
        }
        let texture = self.textures[step]
            .as_ref()
            .expect("stylus dot texture initialized");
        let location = (
            position.x - f64::from(origin.0) - DOT_HOTSPOT,
            position.y - f64::from(origin.1) - DOT_HOTSPOT,
        );
        Ok(Some(
            StylusCursorElement {
                id: self.id.clone(),
                commit: self.commit,
                texture: TextureRenderElement::from_texture_buffer(
                    location,
                    texture,
                    None,
                    None,
                    None,
                    Kind::Unspecified,
                ),
            }
            .into(),
        ))
    }
}

fn compression_step(compression: f32) -> usize {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "compression is clamped to 0..=1 and scaled by COMPRESSION_STEPS - 1"
    )]
    let step = (compression.clamp(0.0, 1.0) * 8.0).round() as usize;
    step.min(COMPRESSION_STEPS - 1)
}

/// High-contrast antialiased dot cursor in premultiplied ARGB8888 for compression `step`.
///
/// Step 0 is the full hover dot (outer radius 5.6 px, core 3.9 px); step 8 is compressed
/// (outer radius 3.9 px, core 2.6 px).
fn stylus_dot_pixels(step: usize) -> Vec<u8> {
    let size = usize::try_from(DOT_SIZE).expect("positive dot size");
    let mut pixels = vec![0u8; size * size * 4];
    #[expect(clippy::cast_precision_loss, reason = "step is in 0..=8")]
    let t = (step.min(COMPRESSION_STEPS - 1) as f32) / 8.0;
    let outer_radius = 5.6 - 1.7 * t;
    let inner_radius = 3.9 - 1.3 * t;
    let center = 12.0_f32;
    for y in 0..size {
        for x in 0..size {
            #[expect(
                clippy::cast_precision_loss,
                reason = "pixel coordinates are at most 24"
            )]
            let dx = x as f32 + 0.5 - center;
            #[expect(
                clippy::cast_precision_loss,
                reason = "pixel coordinates are at most 24"
            )]
            let dy = y as f32 + 0.5 - center;
            let dist = dx.hypot(dy);
            let outer_cov = (outer_radius + 0.5 - dist).clamp(0.0, 1.0);
            if outer_cov <= 0.0 {
                continue;
            }
            let inner_cov = (inner_radius + 0.5 - dist).clamp(0.0, 1.0);
            // Blend luminous core over a crisp dark outer ring for contrast on any canvas.
            let ring_alpha = 0.88_f32;
            let core_alpha = 0.96_f32;
            let alpha = outer_cov * (ring_alpha + (core_alpha - ring_alpha) * inner_cov);
            let r = 14.0 + (246.0 - 14.0) * inner_cov;
            let g = 18.0 + (249.0 - 18.0) * inner_cov;
            let b = 26.0 + (255.0 - 26.0) * inner_cov;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "normalized channel values fit in u8"
            )]
            let a_u8 = (alpha * 255.0).round() as u8;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "premultiplied channel fits in u8"
            )]
            let r_u8 = (r * alpha).round() as u8;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "premultiplied channel fits in u8"
            )]
            let g_u8 = (g * alpha).round() as u8;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "premultiplied channel fits in u8"
            )]
            let b_u8 = (b * alpha).round() as u8;
            let word = (u32::from(a_u8) << 24)
                | (u32::from(r_u8) << 16)
                | (u32::from(g_u8) << 8)
                | u32::from(b_u8);
            let offset = (y * size + x) * 4;
            pixels[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
        }
    }
    pixels
}

/// Synthetic tablet descriptor used by nested `--test-input` stylus events.
pub(crate) fn synthetic_tablet() -> TabletDescriptor {
    TabletDescriptor {
        name: "Floaters Virtual Stylus".into(),
        usb_id: None,
        syspath: None,
    }
}

/// Synthetic artist-mode pen descriptor used by nested `--test-input` stylus events.
pub(crate) fn synthetic_tool() -> TabletToolDescriptor {
    TabletToolDescriptor {
        tool_type: TabletToolType::Pen,
        hardware_serial: 1,
        hardware_id_wacom: 0,
        capabilities: TabletToolCapabilities::PRESSURE
            | TabletToolCapabilities::TILT
            | TabletToolCapabilities::DISTANCE,
    }
}

impl State {
    pub(crate) fn register_tablet(&self, descriptor: &TabletDescriptor) {
        self.seat
            .tablet_seat()
            .add_tablet::<Self>(&self.display, descriptor);
    }

    pub(crate) fn remove_tablet(&mut self, descriptor: &TabletDescriptor) {
        if self
            .stylus
            .active
            .as_ref()
            .is_some_and(|active| &active.tablet == descriptor)
        {
            self.cancel_stylus_input();
        }
        self.seat.tablet_seat().remove_tablet(descriptor);
    }

    fn ensure_stylus_active(
        &mut self,
        tablet: TabletDescriptor,
        tool: TabletToolDescriptor,
        position: Point<f64, Logical>,
    ) -> (
        smithay::wayland::tablet_manager::TabletHandle,
        smithay::wayland::tablet_manager::TabletToolHandle,
    ) {
        let tablet_seat = self.seat.tablet_seat();
        let display = self.display.clone();
        let tablet_handle = tablet_seat.add_tablet::<Self>(&display, &tablet);
        let tool_handle = tablet_seat.add_tool::<Self>(self, &display, &tool);
        let replacing = self
            .stylus
            .active
            .as_ref()
            .is_some_and(|active| active.tool != tool || active.tablet != tablet);
        if replacing {
            self.cancel_stylus_input();
        }
        if self.stylus.active.is_none() {
            self.stylus.active = Some(ActiveStylus {
                tablet,
                tool,
                position,
                tip_down: false,
                pressure: 0.0,
                buttons: BTreeSet::new(),
                grab: None,
                focused: None,
                decoration_grab: None,
                compression: 0.0,
                last_step_time: Instant::now(),
            });
        }
        (tablet_handle, tool_handle)
    }

    fn stylus_focus_for(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if let Some(grab) = self
            .stylus
            .active
            .as_ref()
            .and_then(|active| active.grab.as_ref())
        {
            return self
                .surface_origin_for(grab)
                .map(|origin| (grab.clone(), origin));
        }
        match self.target_at(position) {
            Some(SurfaceTarget::Surface { focus, .. }) => Some(focus),
            Some(SurfaceTarget::Decoration(..)) | None => None,
        }
    }

    pub(crate) fn stylus_proximity(
        &mut self,
        tablet: TabletDescriptor,
        tool: TabletToolDescriptor,
        position: Point<f64, Logical>,
        in_proximity: bool,
        axes: StylusAxes,
        time: u32,
    ) {
        let old_bounds = self.stylus.bounds();
        if !in_proximity {
            if let Some(active) = self.stylus.active.take()
                && let Some(tool_handle) = self.seat.tablet_seat().get_tool(&active.tool)
            {
                for button in active.buttons {
                    tool_handle.button(
                        button,
                        ButtonState::Released,
                        SERIAL_COUNTER.next_serial(),
                        time,
                    );
                }
                if active.tip_down {
                    tool_handle.tip_up(time);
                }
                tool_handle.proximity_out(time);
            }
            self.request_stylus_damage(old_bounds, None);
            return;
        }
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position);
        if let Some(active) = &mut self.stylus.active {
            active.position = position;
            if let Some(pressure) = axes.pressure
                && pressure.is_finite()
            {
                active.pressure = pressure.clamp(0.0, 1.0);
            }
        }
        let focus = self.stylus_focus_for(position);
        let serial = SERIAL_COUNTER.next_serial();
        if let Some((ref surface, _)) = focus {
            self.record_input_serial(serial, Some(surface.clone()));
        }
        if let Some(active) = &mut self.stylus.active {
            active.focused = focus.as_ref().map(|(surface, _)| surface.clone());
        }
        tool_handle.motion(position, focus.clone(), &tablet_handle, serial, time);
        if axes.any_present() && focus.is_some() {
            axes.queue_on(&tool_handle);
            tool_handle.motion(
                position,
                focus,
                &tablet_handle,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
    }

    pub(crate) fn stylus_motion(
        &mut self,
        tablet: TabletDescriptor,
        tool: TabletToolDescriptor,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
    ) {
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        let old_bounds = self.stylus.bounds();
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position);
        if let Some(active) = &mut self.stylus.active {
            active.position = position;
            if let Some(pressure) = axes.pressure
                && pressure.is_finite()
            {
                active.pressure = pressure.clamp(0.0, 1.0);
            }
        }
        let focus = self.stylus_focus_for(position);
        if let Some(active) = &mut self.stylus.active {
            active.focused = focus.as_ref().map(|(surface, _)| surface.clone());
        }
        axes.queue_on(&tool_handle);
        tool_handle.motion(
            position,
            focus,
            &tablet_handle,
            SERIAL_COUNTER.next_serial(),
            time,
        );
        self.sync_stylus_cursor_timer();
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
    }

    pub(crate) fn stylus_tip(
        &mut self,
        tablet: TabletDescriptor,
        tool: TabletToolDescriptor,
        position: Point<f64, Logical>,
        down: bool,
        axes: StylusAxes,
        time: u32,
    ) {
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        let old_bounds = self.stylus.bounds();
        self.super_tap = None;
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position);
        let now = Instant::now();
        if let Some(active) = &mut self.stylus.active {
            active.position = position;
            if let Some(pressure) = axes.pressure
                && pressure.is_finite()
            {
                active.pressure = pressure.clamp(0.0, 1.0);
            } else if !down {
                active.pressure = 0.0;
            }
        }
        if down {
            self.stylus_tip_down(&tablet_handle, &tool_handle, position, axes, time, now);
        } else {
            self.stylus_tip_up(&tablet_handle, &tool_handle, position, axes, time, now);
        }
        self.sync_stylus_cursor_timer();
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
    }

    fn stylus_tip_down(
        &mut self,
        tablet_handle: &smithay::wayland::tablet_manager::TabletHandle,
        tool_handle: &smithay::wayland::tablet_manager::TabletToolHandle,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
        now: Instant,
    ) {
        if self.recovery_prompt.is_none()
            && !self.switcher.is_open()
            && !self.dismiss_popups_outside_at(position)
        {
            match self.target_at(position) {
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
                    if let Some(active) = &mut self.stylus.active {
                        active.grab = Some(surface.clone());
                        active.focused = Some(surface.clone());
                    }
                    let motion_serial = SERIAL_COUNTER.next_serial();
                    self.record_input_serial(motion_serial, Some(surface.clone()));
                    tool_handle.motion(
                        position,
                        Some((surface.clone(), origin)),
                        tablet_handle,
                        motion_serial,
                        time,
                    );
                    let down_serial = SERIAL_COUNTER.next_serial();
                    self.record_input_serial(down_serial, Some(surface.clone()));
                    tool_handle.tip_down(down_serial, time);
                    if axes.any_present() {
                        axes.queue_on(tool_handle);
                        tool_handle.motion(
                            position,
                            Some((surface, origin)),
                            tablet_handle,
                            SERIAL_COUNTER.next_serial(),
                            time,
                        );
                    }
                }
                Some(SurfaceTarget::Decoration(id, hit)) => {
                    self.focus(id);
                    if let crate::decorations::Hit::Caption(action) = hit
                        && let Some(active) = &mut self.stylus.active
                    {
                        active.decoration_grab = Some((id, action));
                    }
                }
                None => {}
            }
        }
        if let Some(active) = &mut self.stylus.active {
            active.tip_down = true;
            active.impulse_press(now);
        }
    }

    fn stylus_tip_up(
        &mut self,
        tablet_handle: &smithay::wayland::tablet_manager::TabletHandle,
        tool_handle: &smithay::wayland::tablet_manager::TabletToolHandle,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
        now: Instant,
    ) {
        let focus = self.stylus_focus_for(position);
        if axes.any_present() && focus.is_some() {
            axes.queue_on(tool_handle);
            tool_handle.motion(
                position,
                focus,
                tablet_handle,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
        tool_handle.tip_up(time);
        let caption = self
            .stylus
            .active
            .as_mut()
            .and_then(|active| active.decoration_grab.take());
        if let Some((id, action)) = caption
            && matches!(
                self.target_at(position),
                Some(SurfaceTarget::Decoration(target, crate::decorations::Hit::Caption(hit)))
                if target == id && hit == action
            )
        {
            self.apply_action(action, Some(id));
        }
        let release_grab = if let Some(active) = &mut self.stylus.active {
            active.tip_down = false;
            active.last_step_time = now;
            if active.buttons.is_empty() {
                active.grab = None;
                true
            } else {
                false
            }
        } else {
            false
        };
        if release_grab {
            let hover = self.stylus_focus_for(position);
            if let Some(active) = &mut self.stylus.active {
                active.focused = hover.as_ref().map(|(surface, _)| surface.clone());
            }
            tool_handle.motion(
                position,
                hover,
                tablet_handle,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
    }

    pub(crate) fn stylus_button(
        &mut self,
        tablet: TabletDescriptor,
        tool: TabletToolDescriptor,
        button: u32,
        state: ButtonState,
        time: u32,
    ) {
        self.super_tap = None;
        let old_bounds = self.stylus.bounds();
        let position = self
            .stylus
            .active
            .as_ref()
            .map_or(self.pointer_location, |active| active.position);
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position);
        let now = Instant::now();
        let changed = if let Some(active) = &mut self.stylus.active {
            match state {
                ButtonState::Pressed => active.buttons.insert(button),
                ButtonState::Released => active.buttons.remove(&button),
            }
        } else {
            false
        };
        if !changed {
            return;
        }
        if state == ButtonState::Pressed {
            if self
                .stylus
                .active
                .as_ref()
                .is_some_and(|active| active.grab.is_none())
                && let Some(SurfaceTarget::Surface {
                    focus: (surface, origin),
                    window,
                }) = self.target_at(position)
            {
                if let Some(id) = window {
                    self.focus(id);
                }
                let origin = self.surface_origin_for(&surface).unwrap_or(origin);
                if let Some(active) = &mut self.stylus.active {
                    active.grab = Some(surface.clone());
                    active.focused = Some(surface.clone());
                }
                tool_handle.motion(
                    position,
                    Some((surface, origin)),
                    &tablet_handle,
                    SERIAL_COUNTER.next_serial(),
                    time,
                );
            }
            if let Some(active) = &mut self.stylus.active {
                active.impulse_press(now);
            }
        } else if let Some(active) = &mut self.stylus.active {
            active.last_step_time = now;
        }
        let serial = SERIAL_COUNTER.next_serial();
        let focused = self
            .stylus
            .active
            .as_ref()
            .and_then(|active| active.focused.clone());
        self.record_input_serial(serial, focused);
        tool_handle.button(button, state, serial, time);
        if state == ButtonState::Released
            && self
                .stylus
                .active
                .as_ref()
                .is_some_and(|active| !active.tip_down && active.buttons.is_empty())
        {
            if let Some(active) = &mut self.stylus.active {
                active.grab = None;
            }
            let hover = self.stylus_focus_for(position);
            if let Some(active) = &mut self.stylus.active {
                active.focused = hover.as_ref().map(|(surface, _)| surface.clone());
            }
            tool_handle.motion(
                position,
                hover,
                &tablet_handle,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
        self.sync_stylus_cursor_timer();
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
    }

    pub(crate) fn cancel_stylus_input(&mut self) {
        let old_bounds = self.stylus.bounds();
        let time = self.clock.now().as_millis();
        if let Some(active) = self.stylus.active.take()
            && let Some(tool_handle) = self.seat.tablet_seat().get_tool(&active.tool)
        {
            for button in active.buttons {
                tool_handle.button(
                    button,
                    ButtonState::Released,
                    SERIAL_COUNTER.next_serial(),
                    time,
                );
            }
            if active.tip_down {
                tool_handle.tip_up(time);
            }
            tool_handle.proximity_out(time);
        }
        self.request_stylus_damage(old_bounds, None);
    }

    pub(crate) fn cancel_surface_stylus(&mut self, surface: &WlSurface) {
        let affected = self.stylus.active.as_ref().is_some_and(|active| {
            active.grab.as_ref() == Some(surface) || active.focused.as_ref() == Some(surface)
        });
        if !affected {
            return;
        }
        let time = self.clock.now().as_millis();
        if let Some(active) = &mut self.stylus.active {
            if let Some(tool_handle) = self.seat.tablet_seat().get_tool(&active.tool) {
                tool_handle.proximity_out(time);
            }
            active.grab = None;
            active.focused = None;
        }
    }

    fn sync_stylus_cursor_timer(&mut self) {
        if self.stylus_cursor_timer.is_some() || !self.stylus.is_animating() {
            return;
        }
        match self
            .handle
            .insert_source(Timer::from_duration(COMPRESSION_TICK), |_, (), state| {
                let animating = state.stylus.tick(Instant::now());
                let bounds = state.stylus.bounds();
                state.request_stylus_damage(bounds, bounds);
                if animating {
                    TimeoutAction::ToDuration(COMPRESSION_TICK)
                } else {
                    state.stylus_cursor_timer = None;
                    TimeoutAction::Drop
                }
            }) {
            Ok(token) => self.stylus_cursor_timer = Some(token),
            Err(error) => tracing::warn!(error = ?error.error, "register stylus cursor timer"),
        }
    }

    fn request_stylus_damage(
        &mut self,
        old: Option<Rectangle<i32, Logical>>,
        new: Option<Rectangle<i32, Logical>>,
    ) {
        if old.is_none() && new.is_none() {
            return;
        }
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                let Some(mode) = output.output.current_mode() else {
                    continue;
                };
                let area = Rectangle::new(output.origin.into(), mode.size.to_logical(1));
                if crate::cursor::affects(area, old, new) {
                    output.schedule.request_damage();
                }
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opaque_pixel_count(step: usize) -> usize {
        stylus_dot_pixels(step)
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| (u32::from_ne_bytes(**pixel) >> 24) > 32)
            .count()
    }

    #[test]
    fn stylus_dot_compresses_monotonically_from_hover_to_press() {
        let hover = opaque_pixel_count(0);
        let mid = opaque_pixel_count(4);
        let compressed = opaque_pixel_count(8);
        assert!(
            hover > mid && mid > compressed,
            "{hover} > {mid} > {compressed}"
        );
        assert!(compressed >= 30, "compressed dot remains clearly visible");
    }

    #[test]
    fn stylus_compression_responds_to_both_tip_landing_and_button_presses() {
        let now = Instant::now();
        let mut active = ActiveStylus {
            tablet: synthetic_tablet(),
            tool: synthetic_tool(),
            position: (200.0, 150.0).into(),
            tip_down: false,
            pressure: 0.0,
            buttons: BTreeSet::new(),
            grab: None,
            focused: None,
            decoration_grab: None,
            compression: 0.0,
            last_step_time: now,
        };
        assert_eq!(active.target_compression(), 0.0);

        // Tip landing compresses immediately and reaches target within PRESS_DURATION_SECS.
        active.tip_down = true;
        active.pressure = 0.5;
        active.impulse_press(now);
        assert!(active.compression > 0.5);
        assert!(!active.advance(now + Duration::from_millis(50)));
        assert!((active.compression - active.target_compression()).abs() < 0.01);

        // Releasing tip returns to uncompressed hover.
        active.tip_down = false;
        active.pressure = 0.0;
        assert!(!active.advance(now + Duration::from_millis(120)));
        assert_eq!(active.compression, 0.0);

        // Barrel button press while hovering also compresses the dot.
        active.buttons.insert(0x14b);
        active.impulse_press(now + Duration::from_millis(130));
        assert!(active.compression > 0.5);
        assert!(!active.advance(now + Duration::from_millis(180)));
        assert!(active.compression >= 0.79);
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;

    #[test]
    #[ignore = "requires a Vulkan device with exportable synchronization"]
    fn stylus_cursor_keeps_identity_and_bumps_commit_when_compressing() -> Result<(), Error> {
        let mut renderer = VulkanRenderer::new_offscreen()?;
        let mut stylus = StylusState::default();
        let now = Instant::now();
        assert!(stylus.element(&mut renderer, (0, 0), now)?.is_none());
        stylus.active = Some(ActiveStylus {
            tablet: synthetic_tablet(),
            tool: synthetic_tool(),
            position: (100.0, 100.0).into(),
            tip_down: false,
            pressure: 0.0,
            buttons: BTreeSet::new(),
            grab: None,
            focused: None,
            decoration_grab: None,
            compression: 0.0,
            last_step_time: now,
        });
        let hover = stylus
            .element(&mut renderer, (0, 0), now)?
            .expect("hover stylus dot");
        if let Some(active) = &mut stylus.active {
            active.tip_down = true;
            active.pressure = 0.8;
            active.impulse_press(now);
        }
        let pressed = stylus
            .element(&mut renderer, (0, 0), now + Duration::from_millis(40))?
            .expect("pressed stylus dot");
        assert_eq!(hover.id(), pressed.id());
        assert_ne!(hover.current_commit(), pressed.current_commit());
        Ok(())
    }
}
