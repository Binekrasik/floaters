//! A single drag preview morphs between window and zone bounds on the event-loop thread.
//!
//! The preview is a rounded translucent panel with a fine outline, drawn as a nine-slice
//! over a backdrop blur clipped to the same corners. Its corner radius matches the Alt+Tab
//! panel. Edges and the interior are solid rectangles, and each corner is a small cached
//! texture, so a resize every animation frame uploads nothing.
use super::{Transition, TransitionKind, VisualRect};
use crate::scene::{
    SceneElement,
    blur::{BackdropKey, Backdrops},
};
use floaters_core::{OutputId, Rect, WindowId};
use floaters_vulkan::{BlurSettings, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Id, Kind,
                solid::SolidColorRenderElement,
                texture::{TextureBuffer, TextureRenderElement},
            },
            utils::CommitCounter,
        },
    },
    utils::{Physical, Rectangle, Transform},
};
use std::{cell::RefCell, time::Instant};

/// Corner radius in physical pixels, equal to the Alt+Tab panel's.
const RADIUS: i32 = 10;
/// Premultiplied 1 px outline: 60% gray at 60% opacity reads on dark and bright content.
const OUTLINE: [f32; 4] = [0.36, 0.36, 0.36, 0.6];
/// A light frosted neutral that lifts dark content; blur and the outline carry bright content.
const TINT: f32 = 0.9;
/// Tint opacity over a blurred backdrop, which already hides background detail.
const BLURRED_TINT_ALPHA: f32 = 0.14;
/// Tint opacity without blur, high enough to separate the zone from busy content.
const PLAIN_TINT_ALPHA: f32 = 0.24;

pub(crate) struct TilingPreview {
    pub(crate) id: WindowId,
    output: OutputId,
    zone: Option<Rect>,
    motion: Transition,
    /// Outline top, bottom, left, right; then the interior's middle, top and bottom bands.
    element_ids: [Id; 7],
    /// Corner textures (top-left, top-right, bottom-left, bottom-right) and whether they
    /// carry the blurred tint, rebuilt when blur is toggled during the drag.
    corners: RefCell<Option<(bool, [TextureBuffer<VulkanTexture>; 4])>>,
}

impl TilingPreview {
    pub(crate) fn new(
        id: WindowId,
        output: OutputId,
        window: VisualRect,
        zone: Rect,
        now: Instant,
        settings: crate::config::schema::Animations,
    ) -> Self {
        Self {
            id,
            output,
            zone: Some(zone),
            motion: Transition {
                settings,
                from: VisualRect {
                    opacity: 1.0,
                    ..window
                },
                to: zone.into(),
                started: now,
                kind: TransitionKind::Placement,
            },
            element_ids: std::array::from_fn(|_| Id::new()),
            corners: RefCell::new(None),
        }
    }

    pub(crate) fn retarget(
        &mut self,
        output: OutputId,
        window: VisualRect,
        zone: Option<Rect>,
        now: Instant,
    ) {
        let target = zone.map_or(
            VisualRect {
                opacity: 1.0,
                ..window
            },
            VisualRect::from,
        );
        if self.zone != zone || self.output != output {
            self.motion = Transition {
                settings: self.motion.settings.clone(),
                from: self.motion.sample(now),
                to: target,
                started: now,
                kind: TransitionKind::Placement,
            };
        } else {
            // Follow the moving window during retraction without restarting the animation clock.
            self.motion.to = target;
        }
        self.zone = zone;
        self.output = output;
    }

    pub(crate) fn finished(&self, now: Instant) -> bool {
        self.motion.finished(now)
    }

    pub(crate) fn returning(&self) -> bool {
        self.zone.is_none()
    }

    /// Elements from front to back: corners, outline, interior, then the backdrop blur from
    /// `backdrops` when `blur` is set. A preview smaller than its two corners draws only a
    /// square tint.
    pub(crate) fn elements(
        &self,
        renderer: &mut VulkanRenderer,
        output: OutputId,
        origin: (i32, i32),
        now: Instant,
        blur: Option<BlurSettings>,
        backdrops: &mut Backdrops,
    ) -> Vec<SceneElement> {
        if self.output != output {
            return Vec::new();
        }
        let Some(bounds) = self.bounds(origin, now) else {
            return Vec::new();
        };
        let tint = tint(blur.is_some());
        let mut elements: Vec<SceneElement> = Vec::with_capacity(12);
        let rounded = nine_slice(bounds).and_then(|rectangles| {
            Some((rectangles, self.corner_textures(renderer, blur.is_some())?))
        });
        let radius = if rounded.is_some() { RADIUS } else { 0 };
        if let Some((rectangles, corners)) = rounded {
            let (x, y) = (bounds.loc.x, bounds.loc.y);
            let far_x = x + bounds.size.w - RADIUS;
            let far_y = y + bounds.size.h - RADIUS;
            for (texture, location) in
                corners
                    .iter()
                    .zip([(x, y), (far_x, y), (x, far_y), (far_x, far_y)])
            {
                elements.push(
                    TextureRenderElement::from_texture_buffer(
                        (f64::from(location.0), f64::from(location.1)),
                        texture,
                        None,
                        None,
                        None,
                        Kind::Unspecified,
                    )
                    .into(),
                );
            }
            for (index, (id, rect)) in self.element_ids.iter().zip(rectangles).enumerate() {
                let color = if index < 4 { OUTLINE } else { tint };
                elements.push(solid(id, rect, color));
            }
        } else {
            elements.push(solid(&self.element_ids[4], bounds, tint));
        }
        if let Some(settings) = blur {
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        bounds,
                        radius_f32(radius),
                        settings,
                    )
                    .map(SceneElement::from),
            );
        }
        elements
    }

    /// The current bounds relative to the output `origin`.
    fn bounds(&self, origin: (i32, i32), now: Instant) -> Option<Rectangle<i32, Physical>> {
        let rect = self.motion.sample(now).rounded_rect()?;
        let x = rect.x().checked_sub(origin.0)?;
        let y = rect.y().checked_sub(origin.1)?;
        let w = i32::try_from(rect.width()).ok()?;
        let h = i32::try_from(rect.height()).ok()?;
        Some(Rectangle::new((x, y).into(), (w, h).into()))
    }

    /// Uploads the corner textures on first use in a drag and after blur is toggled.
    fn corner_textures(
        &self,
        renderer: &mut VulkanRenderer,
        blurred: bool,
    ) -> Option<[TextureBuffer<VulkanTexture>; 4]> {
        let mut cache = self.corners.borrow_mut();
        if let Some((cached, textures)) = cache.as_ref()
            && *cached == blurred
        {
            return Some(textures.clone());
        }
        let pixels = corner_pixels(tint(blurred));
        let side = usize::try_from(RADIUS).expect("positive radius");
        let mut textures = Vec::with_capacity(4);
        for (column, row) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let quadrant: Vec<u8> = (0..side)
                .flat_map(|y| {
                    let start = ((row * side + y) * 2 * side + column * side) * 4;
                    pixels[start..start + side * 4].iter().copied()
                })
                .collect();
            match TextureBuffer::from_memory(
                renderer,
                &quadrant,
                Fourcc::Argb8888,
                (RADIUS, RADIUS),
                false,
                1,
                Transform::Normal,
                None,
            ) {
                Ok(texture) => textures.push(texture),
                Err(error) => {
                    tracing::warn!(?error, "upload tiling preview corner");
                    return None;
                }
            }
        }
        let textures: [_; 4] = textures.try_into().ok()?;
        *cache = Some((blurred, textures.clone()));
        Some(textures)
    }
}

/// The nine-slice's solid rectangles in `TilingPreview::element_ids` order, or `None` when
/// `bounds` cannot hold two corners on either axis.
fn nine_slice(bounds: Rectangle<i32, Physical>) -> Option<[Rectangle<i32, Physical>; 7]> {
    let (x, y, w, h) = (bounds.loc.x, bounds.loc.y, bounds.size.w, bounds.size.h);
    if w < 2 * RADIUS || h < 2 * RADIUS {
        return None;
    }
    let rect = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
    let span_w = w - 2 * RADIUS;
    let span_h = h - 2 * RADIUS;
    Some([
        rect(x + RADIUS, y, span_w, 1),
        rect(x + RADIUS, y + h - 1, span_w, 1),
        rect(x, y + RADIUS, 1, span_h),
        rect(x + w - 1, y + RADIUS, 1, span_h),
        rect(x + 1, y + RADIUS, w - 2, span_h),
        rect(x + RADIUS, y + 1, span_w, RADIUS - 1),
        rect(x + RADIUS, y + h - RADIUS, span_w, RADIUS - 1),
    ])
}

fn tint(blurred: bool) -> [f32; 4] {
    let alpha = if blurred {
        BLURRED_TINT_ALPHA
    } else {
        PLAIN_TINT_ALPHA
    };
    [TINT * alpha, TINT * alpha, TINT * alpha, alpha]
}

fn solid(id: &Id, rect: Rectangle<i32, Physical>, color: [f32; 4]) -> SceneElement {
    SolidColorRenderElement::new(
        id.clone(),
        rect,
        CommitCounter::default(),
        color,
        Kind::Unspecified,
    )
    .into()
}

fn radius_f32(radius: i32) -> f32 {
    f32::from(i16::try_from(radius).expect("small corner radius"))
}

/// Premultiplied BGRA pixels of a `2 * RADIUS` square holding a disc: a 1 px [`OUTLINE`]
/// ring around `tint`. Its quadrants are the four corners. Each pixel averages 4x4 samples.
fn corner_pixels(tint: [f32; 4]) -> Vec<u8> {
    const SAMPLES: u8 = 4;
    let side = 2 * RADIUS;
    let outer = radius_f32(RADIUS);
    let inner = outer - 1.0;
    let mut pixels = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let (mut ring, mut fill) = (0.0, 0.0);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let offset = |pixel: i32, sample: u8| {
                        radius_f32(pixel) + (f32::from(sample) + 0.5) / f32::from(SAMPLES) - outer
                    };
                    let distance = offset(x, sx).hypot(offset(y, sy));
                    if distance <= inner {
                        fill += 1.0;
                    } else if distance <= outer {
                        ring += 1.0;
                    }
                }
            }
            let total = f32::from(SAMPLES * SAMPLES);
            let (ring, fill) = (ring / total, fill / total);
            let color: [f32; 4] = std::array::from_fn(|i| OUTLINE[i] * ring + tint[i] * fill);
            for channel in [color[2], color[1], color[0], color[3]] {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "premultiplied channels are clamped to 0..=1"
                )]
                pixels.push((channel.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animations::Animations;
    use floaters_core::{WindowManager, WorkspaceId};
    use std::time::Duration;

    const DURATION: Duration = Duration::from_millis(200);

    fn preview(now: Instant) -> TilingPreview {
        let mut policy = WindowManager::new(1);
        let output = OutputId(1);
        let area = Rect::new(0, 0, 1280, 756).unwrap();
        policy.add_output(output, area).unwrap();
        let window = Rect::new(-200, 300, 440, 260).unwrap();
        let id = policy
            .create_window(output, WorkspaceId(0), window)
            .unwrap();
        TilingPreview::new(
            id,
            output,
            window.into(),
            floaters_core::Snap::Left.geometry(area),
            now,
            crate::config::schema::Animations::default(),
        )
    }

    #[test]
    fn activation_expands_from_window_to_zone_and_stops_ticking() {
        let now = Instant::now();
        let preview = preview(now);
        assert_eq!(preview.motion.sample(now), preview.motion.from);
        let middle = preview.motion.sample(now + DURATION / 4);
        assert!(middle.w > preview.motion.from.w && middle.w < preview.motion.to.w);
        assert!(middle.h > preview.motion.from.h && middle.h < preview.motion.to.h);
        assert_eq!(preview.motion.sample(now + DURATION), preview.motion.to);
        let mut animations = Animations {
            tiling_preview: Some(preview),
            ..Animations::default()
        };
        assert!(animations.tick(now));
        assert!(!animations.tick(now + DURATION));
        assert!(
            animations.tiling_preview.is_some(),
            "the settled zone remains visible"
        );
    }

    #[test]
    fn leaving_reverses_continuously_and_finishes_inside_the_moving_window() {
        let now = Instant::now();
        let mut preview = preview(now);
        let leave = now + DURATION / 4;
        let current = preview.motion.sample(leave);
        let window = Rect::new(120, 300, 440, 260).unwrap();
        preview.retarget(OutputId(1), window.into(), None, leave);
        assert_eq!(preview.motion.sample(leave), current);
        let moved = Rect::new(300, 320, 440, 260).unwrap();
        preview.retarget(OutputId(1), moved.into(), None, leave + DURATION / 2);
        assert_eq!(preview.motion.sample(leave + DURATION), moved.into());
        let mut animations = Animations {
            tiling_preview: Some(preview),
            ..Animations::default()
        };
        assert!(animations.tick(leave));
        assert!(!animations.tick(leave + DURATION));
        assert!(animations.tiling_preview.is_none());
    }

    #[test]
    fn reentering_and_switching_zones_preserve_the_current_shape() {
        let now = Instant::now();
        let mut preview = preview(now);
        let window = preview.motion.from;
        let zone = preview.zone;
        for (step, target) in [None, zone, Some(Rect::new(640, 0, 640, 756).unwrap())]
            .into_iter()
            .enumerate()
        {
            let time = now + DURATION / 4 * u32::try_from(step + 1).unwrap();
            let current = preview.motion.sample(time);
            preview.retarget(OutputId(1), window, target, time);
            assert_eq!(preview.motion.sample(time), current);
            assert_eq!(preview.motion.sample(time + DURATION), preview.motion.to);
        }
    }

    #[test]
    fn preview_uses_output_local_bounds() {
        let now = Instant::now();
        let preview = preview(now);
        let bounds = preview.bounds((-1280, 100), now + DURATION).unwrap();
        assert_eq!(
            bounds,
            Rectangle::new((1280, -100).into(), (640, 756).into())
        );
    }

    #[test]
    fn nine_slice_tiles_the_bounds_without_overlap() {
        let bounds = Rectangle::new((5, 7).into(), (40, 30).into());
        let rectangles = nine_slice(bounds).unwrap();
        let mut covered = vec![0u8; 40 * 30];
        let corners = [(5, 7), (35, 7), (5, 27), (35, 27)]
            .map(|(x, y)| Rectangle::new((x, y).into(), (RADIUS, RADIUS).into()));
        for rect in rectangles.iter().chain(&corners) {
            for y in rect.loc.y..rect.loc.y + rect.size.h {
                for x in rect.loc.x..rect.loc.x + rect.size.w {
                    covered[usize::try_from((y - 7) * 40 + x - 5).unwrap()] += 1;
                }
            }
        }
        assert!(covered.iter().all(|count| *count == 1));
        let small = Rectangle::new((0, 0).into(), (19, 300).into());
        assert!(nine_slice(small).is_none());
    }

    #[test]
    fn corners_are_an_antialiased_outline_around_the_tint() {
        let tint = tint(true);
        let pixels = corner_pixels(tint);
        let side = usize::try_from(2 * RADIUS).unwrap();
        let pixel = |x: usize, y: usize| &pixels[(y * side + x) * 4..(y * side + x) * 4 + 4];
        assert_eq!(pixel(0, 0), [0, 0, 0, 0], "outside the disc");
        let center = pixel(side / 2, side / 2);
        assert!((f32::from(center[3]) - tint[3] * 255.0).abs() <= 0.5);
        let edge = pixel(side / 2, 0);
        assert!((f32::from(edge[3]) - OUTLINE[3] * 255.0).abs() <= 0.5);
        assert!(
            pixels
                .chunks(4)
                .all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3])
        );
        assert!(
            pixels
                .chunks(4)
                .any(|p| ![0, center[3], edge[3]].contains(&p[3])),
            "the curve is antialiased"
        );
    }
}
