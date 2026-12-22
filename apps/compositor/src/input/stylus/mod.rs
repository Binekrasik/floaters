//! Artist-mode stylus (`zwp_tablet_manager_v2`) dispatch and the compressing dot cursor.
//!
//! Surfaces whose client handles tablet input receive the stylus through the tablet protocol.
//! Everywhere else (the shell, server-side decorations, the desktop and clients without
//! tablet support) the stylus drives the pointer: the tip presses the primary button and
//! the barrel buttons press the secondary and middle buttons.
//!
//! On the tablet route, a client sets the tool's cursor with `zwp_tablet_tool_v2.set_cursor`:
//! a surface replaces the dot and a null surface hides it. On the pointer route the dot stands
//! in for the pointer's cursor, and hides while the client beneath hides that cursor.
//!
//! With `stylus.acceleration.enabled`, slow pen motion moves the cursor less than the pen, as
//! [`acceleration`] describes, on both routes.
mod acceleration;

use crate::{input::SurfaceTarget, scene::SceneElement, state::State};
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
    input::pointer::CursorImageStatus,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{
        Buffer, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Scale, Serial, Transform,
    },
    wayland::tablet_manager::{
        TabletDescriptor, TabletHandle, TabletSeatHandler, TabletSeatTrait, TabletToolHandle,
    },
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
/// Primary pointer button, which the stylus tip presses on surfaces without tablet support.
const BTN_LEFT: u32 = 0x110;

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

    fn queue_on(self, tool: &TabletToolHandle) {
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
    /// Where the stylus acts: the pen's position, or with acceleration, where its scaled
    /// motion has carried the cursor since the stylus came into proximity.
    position: Point<f64, Logical>,
    accelerator: acceleration::Accelerator,
    tip_down: bool,
    pressure: f64,
    /// Stylus buttons held, as evdev codes.
    buttons: BTreeSet<u32>,
    /// The tablet-aware surface that the tip or a button holds.
    grab: Option<WlSurface>,
    focused: Option<WlSurface>,
    /// The cursor the client set for the tool; cleared whenever the tool enters a surface, as
    /// the cursor is undefined until the client sets it again.
    tool_cursor: Option<ToolCursor>,
    /// The `zwp_tablet_tool_v2.down` serial of the current contact on `grab`.
    down_serial: Option<Serial>,
    /// Pointer buttons the stylus holds on surfaces without tablet support.
    pointer_buttons: BTreeSet<u32>,
    compression: f32,
    last_step_time: Instant,
}

/// A tool cursor a client set with `zwp_tablet_tool_v2.set_cursor`.
struct ToolCursor {
    /// The tablet-focused surface the client set it on, which it applies to.
    focus: WlSurface,
    /// The cursor surface, or `None` to hide the cursor.
    image: Option<WlSurface>,
}

/// What the stylus cursor shows.
enum StylusImage<'a> {
    Dot,
    /// A cursor surface the client under the tool set.
    Surface(&'a WlSurface),
}

/// Where the stylus sends its events.
enum StylusRoute {
    /// A surface whose client handles tablet input.
    Tablet((WlSurface, Point<f64, Logical>)),
    /// The pointer, for everything else.
    Pointer,
}

/// The pointer button a stylus button presses on surfaces without tablet support.
fn pointer_button(stylus_button: u32) -> Option<u32> {
    match stylus_button {
        // BTN_STYLUS and BTN_STYLUS2 act as the secondary and middle buttons.
        0x14b => Some(0x111),
        0x14c => Some(0x112),
        0x110..=0x117 => Some(stylus_button),
        _ => None,
    }
}

impl ActiveStylus {
    fn new(
        tablet: TabletDescriptor,
        tool: TabletToolDescriptor,
        position: Point<f64, Logical>,
        time: u32,
        now: Instant,
    ) -> Self {
        Self {
            tablet,
            tool,
            position,
            accelerator: acceleration::Accelerator::new(position, time),
            tip_down: false,
            pressure: 0.0,
            buttons: BTreeSet::new(),
            grab: None,
            focused: None,
            tool_cursor: None,
            down_serial: None,
            pointer_buttons: BTreeSet::new(),
            compression: 0.0,
            last_step_time: now,
        }
    }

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
    /// The curve that slows the cursor while the pen moves slowly (`stylus.acceleration`).
    pub(crate) acceleration: crate::config::schema::StylusAcceleration,
    /// Whether the stylus moved the pointer last, which hides the pointer's cursor until the
    /// mouse moves so the stylus dot stays the only cursor.
    pub(crate) drives_pointer: bool,
    /// Where the mouse left the pointer before the stylus took it over; mouse input puts the
    /// pointer back there, so the mouse and the stylus each keep their own position.
    pub(crate) mouse_position: Option<Point<f64, Logical>>,
    /// Whether the pointer's cursor, as the stylus found it, is hidden by the client beneath.
    pointer_cursor_hidden: bool,
    /// Bounds of the stylus cursor as last damaged, so a change that skips damage is still
    /// repainted by the next one.
    damaged_bounds: Option<Rectangle<i32, Logical>>,
    id: Id,
    commit: CommitCounter,
    last_rendered_step: Option<usize>,
    textures: [Option<TextureBuffer<VulkanTexture>>; COMPRESSION_STEPS],
}

impl Default for StylusState {
    fn default() -> Self {
        Self {
            active: None,
            acceleration: crate::config::schema::StylusAcceleration::default(),
            drives_pointer: false,
            mouse_position: None,
            pointer_cursor_hidden: false,
            damaged_bounds: None,
            id: Id::new(),
            commit: CommitCounter::default(),
            last_rendered_step: None,
            textures: std::array::from_fn(|_| None),
        }
    }
}

impl StylusState {
    /// Whether the stylus last moved the pointer but has left the tablet, so no cursor shows.
    pub(crate) fn is_away(&self) -> bool {
        self.drives_pointer && self.active.is_none()
    }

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

    /// The stylus in proximity and what its cursor shows, unless the client the stylus reaches
    /// hides its cursor.
    fn shown(&self) -> Option<(&ActiveStylus, StylusImage<'_>)> {
        let active = self.active.as_ref()?;
        if let Some(focused) = &active.focused {
            return match &active.tool_cursor {
                Some(cursor) if cursor.focus == *focused => cursor
                    .image
                    .as_ref()
                    .map(|surface| (active, StylusImage::Surface(surface))),
                _ => Some((active, StylusImage::Dot)),
            };
        }
        (!(self.drives_pointer && self.pointer_cursor_hidden)).then_some((active, StylusImage::Dot))
    }

    /// The client's cursor surface the stylus shows, with its top-left corner in global
    /// logical coordinates.
    pub(crate) fn cursor_surface(&self) -> Option<(WlSurface, Point<i32, Logical>)> {
        let (active, StylusImage::Surface(surface)) = self.shown()? else {
            return None;
        };
        let position = active.position.to_i32_round::<i32>();
        let hotspot = crate::cursor::hotspot(surface);
        Some((
            surface.clone(),
            (
                position.x.checked_sub(hotspot.x)?,
                position.y.checked_sub(hotspot.y)?,
            )
                .into(),
        ))
    }

    /// Logical bounds of the stylus cursor when shown.
    pub(crate) fn bounds(&self) -> Option<Rectangle<i32, Logical>> {
        let (active, image) = self.shown()?;
        let pos = active.position.to_i32_round::<i32>();
        if let StylusImage::Surface(surface) = image {
            return crate::cursor::surface_cursor_bounds(surface, pos);
        }
        Some(Rectangle::new(
            (
                pos.x.checked_sub(DOT_SIZE / 2)?,
                pos.y.checked_sub(DOT_SIZE / 2)?,
            )
                .into(),
            (DOT_SIZE, DOT_SIZE).into(),
        ))
    }

    /// Builds the stylus dot cursor element for an output at `origin`, if the dot is shown.
    pub(crate) fn element(
        &mut self,
        renderer: &mut VulkanRenderer,
        origin: (i32, i32),
        now: Instant,
    ) -> Result<Option<SceneElement>, Error> {
        if !matches!(self.shown(), Some((_, StylusImage::Dot))) {
            return Ok(None);
        }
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
        time: u32,
    ) -> (TabletHandle, TabletToolHandle) {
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
            self.stylus.active = Some(ActiveStylus::new(
                tablet,
                tool,
                position,
                time,
                Instant::now(),
            ));
        }
        (tablet_handle, tool_handle)
    }

    /// Moves the stylus pen to `pen` at event time `time` and returns where the stylus acts:
    /// the pen itself, or with acceleration, the cursor moved by the pen's scaled motion and
    /// kept on an output.
    fn move_stylus_pen(&mut self, pen: Point<f64, Logical>, time: u32) -> Point<f64, Logical> {
        let curve = self.stylus.acceleration;
        // The output under the pen, or with the pen on its right or bottom edge, where a
        // driver that clips to the output puts it, the output that edge belongs to.
        let areas: Vec<_> = self
            .output_areas()
            .into_iter()
            .map(|(_, area)| area)
            .collect();
        let output = areas
            .iter()
            .find(|area| area.contains(pen.x, pen.y))
            .or_else(|| {
                areas.iter().find(|area| {
                    area.contains(pen.x - 0.5, pen.y)
                        || area.contains(pen.x, pen.y - 0.5)
                        || area.contains(pen.x - 0.5, pen.y - 0.5)
                })
            })
            .copied();
        let Some(active) = &mut self.stylus.active else {
            return pen;
        };
        let cursor = active
            .accelerator
            .advance(active.position, pen, time, &curve, output);
        self.clamp_pointer_position(cursor).unwrap_or(pen)
    }

    fn update_stylus_position(&mut self, position: Point<f64, Logical>, axes: StylusAxes) {
        if let Some(active) = &mut self.stylus.active {
            active.position = position;
            if let Some(pressure) = axes.pressure
                && pressure.is_finite()
            {
                active.pressure = pressure.clamp(0.0, 1.0);
            }
        }
    }

    /// Where stylus events at `position` go: a held tablet surface keeps them, held pointer
    /// buttons keep them on the pointer, and otherwise the surface beneath decides.
    fn stylus_route(&self, tool: &TabletToolHandle, position: Point<f64, Logical>) -> StylusRoute {
        if let Some(active) = &self.stylus.active {
            if let Some(grab) = &active.grab {
                return self
                    .surface_origin_for(grab)
                    .map_or(StylusRoute::Pointer, |origin| {
                        StylusRoute::Tablet((grab.clone(), origin))
                    });
            }
            if !active.pointer_buttons.is_empty() {
                return StylusRoute::Pointer;
            }
        }
        if self.is_window_operation_active() {
            return StylusRoute::Pointer;
        }
        match self.target_at(position) {
            Some(SurfaceTarget::Surface { focus, .. }) if tool.has_instance_for(&focus.0) => {
                StylusRoute::Tablet(focus)
            }
            Some(SurfaceTarget::Surface { .. } | SurfaceTarget::Decoration(..)) | None => {
                StylusRoute::Pointer
            }
        }
    }

    /// Sends a hovering or dragging stylus at `position` along its route.
    fn stylus_hover(
        &mut self,
        tablet_handle: &TabletHandle,
        tool_handle: &TabletToolHandle,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
    ) {
        match self.stylus_route(tool_handle, position) {
            StylusRoute::Tablet(focus) => {
                let entering = self
                    .stylus
                    .active
                    .as_ref()
                    .is_none_or(|active| active.focused.as_ref() != Some(&focus.0));
                if let Some(active) = &mut self.stylus.active {
                    active.focused = Some(focus.0.clone());
                    if entering {
                        active.tool_cursor = None;
                    }
                }
                let serial = SERIAL_COUNTER.next_serial();
                self.record_input_serial(serial, Some(focus.0.clone()));
                // Entering a surface sends proximity_in, which does not carry axes.
                if !entering {
                    axes.queue_on(tool_handle);
                }
                tool_handle.motion(position, Some(focus.clone()), tablet_handle, serial, time);
                if entering && axes.any_present() {
                    axes.queue_on(tool_handle);
                    tool_handle.motion(
                        position,
                        Some(focus),
                        tablet_handle,
                        SERIAL_COUNTER.next_serial(),
                        time,
                    );
                }
            }
            StylusRoute::Pointer => {
                self.leave_stylus_tablet_focus(tablet_handle, tool_handle, position, time);
                self.stylus_pointer_motion(position, time);
            }
        }
    }

    fn leave_stylus_tablet_focus(
        &mut self,
        tablet_handle: &TabletHandle,
        tool_handle: &TabletToolHandle,
        position: Point<f64, Logical>,
        time: u32,
    ) {
        if let Some(active) = &mut self.stylus.active
            && active.focused.take().is_some()
        {
            tool_handle.motion(
                position,
                None,
                tablet_handle,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
    }

    /// Whether the mouse or another input holds a button or drags a window, so the stylus
    /// leaves the shared pointer alone.
    fn mouse_holds_pointer(&self) -> bool {
        self.stylus
            .active
            .as_ref()
            .is_none_or(|active| active.pointer_buttons.is_empty())
            && (!self.pointer_buttons.is_empty() || self.is_window_operation_active())
    }

    /// Moves the pointer coordinates to `position` for a stylus-owned drag without entering
    /// whichever surface lies beneath before the compositor grab starts.
    fn position_stylus_for_interaction(&mut self, position: Point<f64, Logical>) {
        let old_cursor =
            crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location);
        self.drive_pointer_with_stylus();
        self.pointer_location = position;
        self.request_cursor_update(old_cursor);
    }

    /// Ends any active tablet focus when a compositor drag takes over input.
    pub(crate) fn clear_stylus_tablet_focus(&mut self) {
        let old_bounds = self.stylus.bounds();
        let Some(active) = &mut self.stylus.active else {
            return;
        };
        if active.grab.is_none() && active.focused.is_none() {
            return;
        }
        let time = self.clock.now().as_millis();
        if let Some(tool_handle) = self.seat.tablet_seat().get_tool(&active.tool) {
            if active.tip_down && active.grab.is_some() {
                tool_handle.tip_up(time);
            }
            tool_handle.proximity_out(time);
        }
        active.grab = None;
        active.focused = None;
        active.down_serial = None;
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
    }

    /// Moves the pointer with the stylus and hides the pointer's cursor behind the stylus dot.
    fn stylus_pointer_motion(&mut self, position: Point<f64, Logical>, time: u32) {
        if self.mouse_holds_pointer() {
            return;
        }
        self.drive_pointer_with_stylus();
        self.motion(position, time);
    }

    /// Hands the pointer to the stylus, remembering where the mouse left it.
    fn drive_pointer_with_stylus(&mut self) {
        if !self.stylus.drives_pointer {
            self.stylus.mouse_position = Some(self.pointer_location);
            self.stylus.drives_pointer = true;
            self.update_cursor();
        }
    }

    /// Whether the stylus holds a pointer button, so mouse input must not move the pointer
    /// out from under it.
    pub(crate) fn stylus_holds_pointer(&self) -> bool {
        self.stylus
            .active
            .as_ref()
            .is_some_and(|active| !active.pointer_buttons.is_empty())
    }

    fn stylus_pointer_button(&mut self, button: u32, state: ButtonState, time: u32) {
        if state == ButtonState::Pressed && self.mouse_holds_pointer() {
            return;
        }
        let changed = self
            .stylus
            .active
            .as_mut()
            .is_some_and(|active| match state {
                ButtonState::Pressed => active.pointer_buttons.insert(button),
                ButtonState::Released => active.pointer_buttons.remove(&button),
            });
        if changed {
            self.button(button, state, time);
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
        if !in_proximity {
            self.end_stylus(time);
            return;
        }
        let Some(position) = self.clamp_pointer_position(position) else {
            return;
        };
        let old_bounds = self.stylus.bounds();
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position, time);
        // Entering proximity puts the cursor back under the pen.
        if let Some(active) = &mut self.stylus.active {
            active.accelerator = acceleration::Accelerator::new(position, time);
        }
        self.update_stylus_position(position, axes);
        self.stylus_hover(&tablet_handle, &tool_handle, position, axes, time);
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
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position, time);
        let position = self.move_stylus_pen(position, time);
        self.update_stylus_position(position, axes);
        self.stylus_hover(&tablet_handle, &tool_handle, position, axes, time);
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
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position, time);
        let position = self.move_stylus_pen(position, time);
        let now = Instant::now();
        self.update_stylus_position(position, axes);
        if !down
            && axes.pressure.is_none()
            && let Some(active) = &mut self.stylus.active
        {
            active.pressure = 0.0;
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
        tablet_handle: &TabletHandle,
        tool_handle: &TabletToolHandle,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
        now: Instant,
    ) {
        if let Some(active) = &mut self.stylus.active {
            active.tip_down = true;
            active.impulse_press(now);
        }
        let held = self
            .stylus
            .active
            .as_ref()
            .is_some_and(|active| active.grab.is_some() || !active.pointer_buttons.is_empty());
        if held {
            // A barrel button already holds a surface; the tip joins that contact.
            if matches!(
                self.stylus_route(tool_handle, position),
                StylusRoute::Tablet(_)
            ) {
                self.send_stylus_tip_down(tablet_handle, tool_handle, position, axes, time);
            } else {
                self.stylus_pointer_motion(position, time);
                self.stylus_pointer_button(BTN_LEFT, ButtonState::Pressed, time);
            }
            return;
        }
        if self.is_window_operation_active() {
            return;
        }
        match self.coarse_target_at(position) {
            Some(SurfaceTarget::Decoration(id, crate::window::decorations::Hit::Resize(edge))) => {
                if self.mouse_holds_pointer() || self.dismiss_popups_outside_at(position) {
                    return;
                }
                self.leave_stylus_tablet_focus(tablet_handle, tool_handle, position, time);
                self.position_stylus_for_interaction(position);
                if self.start_pointer_interaction(id, Some(edge))
                    && let Some(active) = &mut self.stylus.active
                {
                    active.pointer_buttons.insert(BTN_LEFT);
                }
            }
            Some(SurfaceTarget::Surface {
                focus: (surface, _),
                window,
            }) if tool_handle.has_instance_for(&surface) => {
                if self.dismiss_popups_outside_at(position) {
                    return;
                }
                if let Some(id) = window {
                    self.focus(id);
                }
                if self.is_locked() {
                    self.lock_surface_pressed(&surface);
                }
                if let Some(active) = &mut self.stylus.active {
                    active.grab = Some(surface);
                }
                self.send_stylus_tip_down(tablet_handle, tool_handle, position, axes, time);
            }
            Some(SurfaceTarget::Surface { .. } | SurfaceTarget::Decoration(..)) | None => {
                self.leave_stylus_tablet_focus(tablet_handle, tool_handle, position, time);
                self.stylus_pointer_motion(position, time);
                self.stylus_pointer_button(BTN_LEFT, ButtonState::Pressed, time);
            }
        }
    }

    /// Sends `down` to the held tablet surface, after a motion that puts the tool over it.
    fn send_stylus_tip_down(
        &mut self,
        tablet_handle: &TabletHandle,
        tool_handle: &TabletToolHandle,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
    ) {
        self.stylus_hover(tablet_handle, tool_handle, position, axes, time);
        let Some(surface) = self
            .stylus
            .active
            .as_ref()
            .and_then(|active| active.focused.clone())
        else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.record_input_serial(serial, Some(surface));
        tool_handle.tip_down(serial, time);
        if let Some(active) = &mut self.stylus.active {
            active.down_serial = Some(serial);
        }
    }

    fn stylus_tip_up(
        &mut self,
        tablet_handle: &TabletHandle,
        tool_handle: &TabletToolHandle,
        position: Point<f64, Logical>,
        axes: StylusAxes,
        time: u32,
        now: Instant,
    ) {
        if self
            .stylus
            .active
            .as_ref()
            .is_some_and(|active| active.pointer_buttons.contains(&BTN_LEFT))
        {
            self.stylus_pointer_motion(position, time);
            self.stylus_pointer_button(BTN_LEFT, ButtonState::Released, time);
        } else {
            if let StylusRoute::Tablet(focus) = self.stylus_route(tool_handle, position)
                && axes.any_present()
            {
                axes.queue_on(tool_handle);
                tool_handle.motion(
                    position,
                    Some(focus),
                    tablet_handle,
                    SERIAL_COUNTER.next_serial(),
                    time,
                );
            }
            tool_handle.tip_up(time);
        }
        if let Some(active) = &mut self.stylus.active {
            active.tip_down = false;
            active.down_serial = None;
            active.last_step_time = now;
            if active.buttons.is_empty() {
                active.grab = None;
            }
        }
        self.stylus_hover(
            tablet_handle,
            tool_handle,
            position,
            StylusAxes::default(),
            time,
        );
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
        let (tablet_handle, tool_handle) = self.ensure_stylus_active(tablet, tool, position, time);
        let now = Instant::now();
        let changed = self
            .stylus
            .active
            .as_mut()
            .is_some_and(|active| match state {
                ButtonState::Pressed => active.buttons.insert(button),
                ButtonState::Released => active.buttons.remove(&button),
            });
        if !changed {
            return;
        }
        if let Some(active) = &mut self.stylus.active {
            if state == ButtonState::Pressed {
                active.impulse_press(now);
            } else {
                active.last_step_time = now;
            }
        }
        let on_pointer = match state {
            ButtonState::Pressed => {
                matches!(
                    self.stylus_route(&tool_handle, position),
                    StylusRoute::Pointer
                )
            }
            ButtonState::Released => self.stylus.active.as_ref().is_some_and(|active| {
                pointer_button(button).is_some_and(|code| active.pointer_buttons.contains(&code))
            }),
        };
        if on_pointer {
            if let Some(code) = pointer_button(button) {
                self.stylus_pointer_motion(position, time);
                self.stylus_pointer_button(code, state, time);
            }
        } else {
            if state == ButtonState::Pressed
                && let StylusRoute::Tablet((surface, _)) = self.stylus_route(&tool_handle, position)
                && let Some(active) = &mut self.stylus.active
                && active.grab.is_none()
            {
                active.grab = Some(surface);
            }
            self.stylus_hover(
                &tablet_handle,
                &tool_handle,
                position,
                StylusAxes::default(),
                time,
            );
            let serial = SERIAL_COUNTER.next_serial();
            let focused = self
                .stylus
                .active
                .as_ref()
                .and_then(|active| active.focused.clone());
            self.record_input_serial(serial, focused);
            tool_handle.button(button, state, serial, time);
        }
        if state == ButtonState::Released
            && let Some(active) = &mut self.stylus.active
            && !active.tip_down
            && active.buttons.is_empty()
        {
            active.grab = None;
            self.stylus_hover(
                &tablet_handle,
                &tool_handle,
                position,
                StylusAxes::default(),
                time,
            );
        }
        self.sync_stylus_cursor_timer();
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
    }

    /// Hands the stylus contact that pressed `surface` with `serial` over to a compositor move
    /// or resize, as a client asks for with `xdg_toplevel.move` or `resize` on a tip down.
    ///
    /// Returns whether `serial` belongs to the stylus, so the caller stops looking for another
    /// input that owns it.
    pub(crate) fn start_stylus_client_interaction(
        &mut self,
        surface: &WlSurface,
        serial: Serial,
        edge: Option<floaters_core::ResizeEdge>,
    ) -> bool {
        let Some((tool, position)) = self.stylus.active.as_ref().and_then(|active| {
            let grab = active.grab.as_ref()?;
            (active.down_serial == Some(serial)
                && crate::input::touch::root_surface(grab) == *surface)
                .then(|| (active.tool.clone(), active.position))
        }) else {
            return false;
        };
        if !self.authorized_serial(serial, surface) || self.mouse_holds_pointer() {
            return true;
        }
        let Some(id) = self.window_id(surface) else {
            return true;
        };
        let time = self.clock.now().as_millis();
        // The client sees its contact end; the pointer carries the drag from here.
        if let Some(tool_handle) = self.seat.tablet_seat().get_tool(&tool) {
            tool_handle.tip_up(time);
            tool_handle.proximity_out(time);
        }
        if let Some(active) = &mut self.stylus.active {
            active.grab = None;
            active.focused = None;
            active.down_serial = None;
        }
        self.position_stylus_for_interaction(position);
        if self.start_pointer_interaction(id, edge)
            && let Some(active) = &mut self.stylus.active
        {
            active.pointer_buttons.insert(BTN_LEFT);
        }
        true
    }

    /// Releases everything the stylus holds and removes its cursor, as when it leaves
    /// proximity.
    fn end_stylus(&mut self, time: u32) {
        let old_bounds = self.stylus.bounds();
        if let Some(active) = self.stylus.active.take() {
            // A contact that ends by leaving the tablet is not a click on an Alt+Tab card.
            if !active.pointer_buttons.is_empty() {
                self.cancel_switcher_press();
            }
            for button in active.pointer_buttons {
                self.button(button, ButtonState::Released, time);
            }
            if let Some(tool_handle) = self.seat.tablet_seat().get_tool(&active.tool) {
                if active.focused.is_some() {
                    for button in active.buttons {
                        tool_handle.button(
                            button,
                            ButtonState::Released,
                            SERIAL_COUNTER.next_serial(),
                            time,
                        );
                    }
                }
                if active.tip_down {
                    tool_handle.tip_up(time);
                }
                tool_handle.proximity_out(time);
            }
            self.switcher_motion();
        }
        self.request_stylus_damage(old_bounds, None);
    }

    pub(crate) fn cancel_stylus_input(&mut self) {
        let time = self.clock.now().as_millis();
        self.end_stylus(time);
    }

    /// Lets go of `surface`, which is going away: the stylus leaves it, and a tool cursor it
    /// shows goes back to the dot.
    pub(crate) fn cancel_surface_stylus(&mut self, surface: &WlSurface) {
        let old_bounds = self.stylus.bounds();
        let time = self.clock.now().as_millis();
        let Some(active) = &mut self.stylus.active else {
            return;
        };
        let mut changed = false;
        if active
            .tool_cursor
            .as_ref()
            .is_some_and(|cursor| cursor.image.as_ref() == Some(surface))
        {
            active.tool_cursor = None;
            changed = true;
        }
        if active.grab.as_ref() == Some(surface) || active.focused.as_ref() == Some(surface) {
            if let Some(tool_handle) = self.seat.tablet_seat().get_tool(&active.tool) {
                tool_handle.proximity_out(time);
            }
            active.grab = None;
            active.focused = None;
            active.down_serial = None;
            changed = true;
        }
        if changed {
            self.request_stylus_damage(old_bounds, self.stylus.bounds());
        }
    }

    /// Records whether the pointer's cursor without the stylus, as the client beneath or the
    /// compositor sets it, is hidden, which hides the dot while the stylus drives the pointer.
    pub(crate) fn set_stylus_pointer_cursor_hidden(&mut self, hidden: bool) {
        if self.stylus.pointer_cursor_hidden == hidden {
            return;
        }
        let old_bounds = self.stylus.bounds();
        self.stylus.pointer_cursor_hidden = hidden;
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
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

    /// Repaints the stylus cursor after a commit to `root`, if it is the tool cursor surface
    /// shown, and returns whether it is.
    pub(crate) fn stylus_cursor_committed(&mut self, root: &WlSurface) -> bool {
        if !self
            .stylus
            .cursor_surface()
            .is_some_and(|(surface, _)| surface == *root)
        {
            return false;
        }
        self.request_stylus_damage(None, self.stylus.bounds());
        true
    }

    /// Repaints the outputs that the stylus cursor leaves (`old`) or covers (`new`).
    fn request_stylus_damage(
        &mut self,
        old: Option<Rectangle<i32, Logical>>,
        new: Option<Rectangle<i32, Logical>>,
    ) {
        let damaged = std::mem::replace(&mut self.stylus.damaged_bounds, new);
        if old.is_none() && new.is_none() && damaged.is_none() {
            return;
        }
        let outputs = self
            .backend
            .iter_mut()
            .flat_map(|backend| {
                backend
                    .outputs
                    .iter_mut()
                    .map(|output| (output.mapping(), &mut output.schedule))
            })
            .chain(self.headless.iter_mut().flat_map(|headless| {
                headless
                    .outputs
                    .iter_mut()
                    .map(|output| (output.mapping(), &mut output.schedule))
            }));
        for (mapping, schedule) in outputs {
            // The desktop area, so rotated and overscanned outputs get the right one.
            let Some(area) = mapping.map(|mapping| mapping.logical()) else {
                continue;
            };
            if crate::cursor::affects(area, old, new) || crate::cursor::affects(area, damaged, new)
            {
                schedule.request_damage();
            }
        }
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
    }
}

impl TabletSeatHandler for State {
    fn tablet_tool_image(&mut self, tool: &TabletToolDescriptor, image: CursorImageStatus) {
        let old_bounds = self.stylus.bounds();
        let Some(active) = self
            .stylus
            .active
            .as_mut()
            .filter(|active| active.tool == *tool)
        else {
            return;
        };
        // Smithay only reports requests from the client the tool is over.
        active.tool_cursor = match image {
            CursorImageStatus::Surface(surface) => Some(Some(surface)),
            CursorImageStatus::Hidden => Some(None),
            // A named cursor is the compositor's own, which for the stylus is the dot.
            CursorImageStatus::Named(_) => None,
        }
        .and_then(|image| {
            active
                .focused
                .clone()
                .map(|focus| ToolCursor { focus, image })
        });
        self.request_stylus_damage(old_bounds, self.stylus.bounds());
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
    fn barrel_buttons_press_secondary_and_middle_pointer_buttons() {
        assert_eq!(pointer_button(0x14b), Some(0x111));
        assert_eq!(pointer_button(0x14c), Some(0x112));
        assert_eq!(pointer_button(0x110), Some(0x110));
        assert_eq!(pointer_button(0x149), None);
    }

    #[test]
    fn stylus_compression_responds_to_both_tip_landing_and_button_presses() {
        let now = Instant::now();
        let mut active = ActiveStylus::new(
            synthetic_tablet(),
            synthetic_tool(),
            (200.0, 150.0).into(),
            0,
            now,
        );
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
        stylus.active = Some(ActiveStylus::new(
            synthetic_tablet(),
            synthetic_tool(),
            (100.0, 100.0).into(),
            0,
            now,
        ));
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
