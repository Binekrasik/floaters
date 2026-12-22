//! The dot cursor, which shrinks while the pen is pressed.
use super::{ActiveStylus, StylusState};
use crate::{scene::SceneElement, state::State};
use floaters_vulkan::{Error, VulkanFrame, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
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
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
};
use std::time::{Duration, Instant};

/// Pixel size of the square stylus dot texture; its hotspot is at the exact center.
const DOT_SIZE: i32 = 24;
const DOT_HOTSPOT: f64 = 12.0;
/// Quantized compression steps cached as textures (`0` = hover, `8` = fully compressed).
pub(super) const COMPRESSION_STEPS: usize = 9;
/// Animation cadence for smooth stylus dot compression and release.
const COMPRESSION_TICK: Duration = Duration::from_millis(8);
/// Compression duration on tip landing or stylus button press.
const PRESS_DURATION_SECS: f32 = 0.035;
/// Expansion duration on release back to hover.
const RELEASE_DURATION_SECS: f32 = 0.045;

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

/// A tool cursor a client set with `zwp_tablet_tool_v2.set_cursor`.
pub(super) struct ToolCursor {
    /// The tablet-focused surface the client set it on, which it applies to.
    pub(super) focus: WlSurface,
    /// The cursor surface, or `None` to hide the cursor.
    pub(super) image: Option<WlSurface>,
}

/// What the stylus cursor shows.
enum StylusImage<'a> {
    Dot,
    /// A cursor surface the client under the tool set.
    Surface(&'a WlSurface),
}

impl ActiveStylus {
    pub(super) fn target_compression(&self) -> f32 {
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

    pub(super) fn advance(&mut self, now: Instant) -> bool {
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

    pub(super) fn impulse_press(&mut self, now: Instant) {
        let target = self.target_compression();
        // Immediate tactile response on the press frame itself before easing completes.
        self.compression = self.compression.max(target * 0.65);
        self.last_step_time = now;
    }
}

impl StylusState {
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
pub(super) fn stylus_dot_pixels(step: usize) -> Vec<u8> {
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

impl State {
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

    pub(super) fn sync_stylus_cursor_timer(&mut self) {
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
    pub(super) fn request_stylus_damage(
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
