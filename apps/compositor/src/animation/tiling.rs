//! A single drag preview morphs between window and zone bounds on the event-loop thread.
//!
//! The preview is a sharp translucent gray rectangle with a soft 1 px outline, drawn as
//! five non-overlapping solid rectangles over a rectangular backdrop blur.
use super::transition::{Transition, TransitionKind, VisualRect};
use crate::{
    outputs::layout::ScenePlacement,
    scene::{
        SceneElement,
        blur::{BackdropKey, Backdrops},
        scaled::in_pixels,
    },
};
use floaters_core::{OutputId, Rect, WindowId};
use floaters_vulkan::BlurSettings;
use smithay::{
    backend::renderer::{
        element::{Id, Kind, solid::SolidColorRenderElement},
        utils::CommitCounter,
    },
    utils::{Physical, Rectangle},
};
use std::time::Instant;

/// Premultiplied 1 px outline: 43% gray at 42% opacity, soft enough to blend with the dark tint.
const OUTLINE: [f32; 4] = [0.18, 0.18, 0.18, 0.42];
/// A neutral dark gray tint that stays legible over both dark and bright content.
const TINT: f32 = 0.36;
/// Tint opacity over a blurred backdrop, which already hides background detail.
const BLURRED_TINT_ALPHA: f32 = 0.22;
/// Tint opacity without blur, high enough to separate the zone from busy content.
const PLAIN_TINT_ALPHA: f32 = 0.32;

pub(crate) struct TilingPreview {
    pub(crate) id: WindowId,
    output: OutputId,
    zone: Option<Rect>,
    motion: Transition,
    /// Outline top, bottom, left, right; then the interior fill.
    element_ids: [Id; 5],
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

    /// Elements from front to back: outline, interior fill, then the backdrop blur from
    /// `backdrops` when `blur` is set. A preview without room for the outline draws only a
    /// solid tint.
    pub(crate) fn elements(
        &self,
        output: OutputId,
        placement: ScenePlacement,
        now: Instant,
        blur: Option<BlurSettings>,
        backdrops: &mut Backdrops,
    ) -> Vec<SceneElement> {
        if self.output != output {
            return Vec::new();
        }
        let Some(bounds) = self.bounds(placement.origin, now) else {
            return Vec::new();
        };
        let bounds = placement.rect(bounds);
        let tint = tint(blur.is_some());
        let mut elements: Vec<SceneElement> = Vec::with_capacity(6);
        if let Some(rectangles) = frame_rects(bounds, placement.line(1.0)) {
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
                    .element_in_pixels(BackdropKey::TilingPreview, bounds, 0.0, settings, 1.0)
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
}

/// The sharp rectangle's outline, `line` pixels wide, and interior in
/// `TilingPreview::element_ids` order, or `None` when `bounds` is too small to hold a border on
/// both sides plus a non-empty interior.
fn frame_rects(
    bounds: Rectangle<i32, Physical>,
    line: i32,
) -> Option<[Rectangle<i32, Physical>; 5]> {
    let (x, y, w, h) = (bounds.loc.x, bounds.loc.y, bounds.size.w, bounds.size.h);
    let (inner_w, inner_h) = (w - 2 * line, h - 2 * line);
    if inner_w < 1 || inner_h < 1 {
        return None;
    }
    let rect = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
    Some([
        rect(x, y, w, line),
        rect(x, y + h - line, w, line),
        rect(x, y + line, line, inner_h),
        rect(x + w - line, y + line, line, inner_h),
        rect(x + line, y + line, inner_w, inner_h),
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

/// A `color` fill of `rect` in physical pixels.
fn solid(id: &Id, rect: Rectangle<i32, Physical>, color: [f32; 4]) -> SceneElement {
    let fill = SolidColorRenderElement::new(
        id.clone(),
        rect,
        CommitCounter::default(),
        color,
        Kind::Unspecified,
    );
    in_pixels(fill.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::Animations;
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
    fn frame_rects_tile_the_sharp_bounds_without_overlap() {
        let bounds = Rectangle::new((5, 7).into(), (40, 30).into());
        let rectangles = frame_rects(bounds, 1).unwrap();
        let mut covered = vec![0u8; 40 * 30];
        for rect in &rectangles {
            assert!(rect.size.w > 0 && rect.size.h > 0);
            for y in rect.loc.y..rect.loc.y + rect.size.h {
                for x in rect.loc.x..rect.loc.x + rect.size.w {
                    covered[usize::try_from((y - 7) * 40 + x - 5).unwrap()] += 1;
                }
            }
        }
        assert!(covered.iter().all(|count| *count == 1));
        assert!(frame_rects(Rectangle::new((0, 0).into(), (2, 30).into()), 1).is_none());
        assert!(frame_rects(Rectangle::new((0, 0).into(), (30, 2).into()), 1).is_none());
    }

    #[test]
    fn preview_colors_are_premultiplied_dark_gray_with_soft_outline() {
        for color in [tint(true), tint(false), OUTLINE] {
            assert!(color[3] > 0.0 && color[3] <= 1.0);
            assert!(color[0] <= color[3] && color[1] <= color[3] && color[2] <= color[3]);
        }
        const {
            assert!(TINT < 0.5, "tint should read as gray rather than white");
            assert!(OUTLINE[3] < 0.5, "outline should stay soft");
        }
    }
}
