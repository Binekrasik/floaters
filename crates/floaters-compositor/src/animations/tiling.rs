//! A single drag preview morphs between window and zone bounds on the event-loop thread.
use super::{Transition, TransitionKind, VisualRect};
use crate::scene::SceneElement;
use floaters_core::{OutputId, Rect, WindowId};
use smithay::{
    backend::renderer::{
        element::{Id, Kind, solid::SolidColorRenderElement},
        utils::CommitCounter,
    },
    utils::Rectangle,
};
use std::time::Instant;

pub(crate) struct TilingPreview {
    pub(crate) id: WindowId,
    output: OutputId,
    zone: Option<Rect>,
    motion: Transition,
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

    pub(crate) fn elements(
        &self,
        output: OutputId,
        origin: (i32, i32),
        now: Instant,
    ) -> Vec<SceneElement> {
        if self.output != output {
            return Vec::new();
        }
        self.rectangles(origin, now)
            .map_or_else(Vec::new, |rectangles| {
                self.element_ids
                    .iter()
                    .zip(rectangles)
                    .enumerate()
                    .map(|(index, (id, rect))| {
                        let color = if index == 4 {
                            [0.09, 0.18, 0.25, 0.25]
                        } else {
                            [0.30, 0.56, 0.78, 0.85]
                        };
                        SolidColorRenderElement::new(
                            id.clone(),
                            rect,
                            CommitCounter::default(),
                            color,
                            Kind::Unspecified,
                        )
                        .into()
                    })
                    .collect()
            })
    }

    fn rectangles(
        &self,
        origin: (i32, i32),
        now: Instant,
    ) -> Option<[Rectangle<i32, smithay::utils::Physical>; 5]> {
        let rect = self.motion.sample(now).rounded_rect()?;
        let x = rect.x().checked_sub(origin.0)?;
        let y = rect.y().checked_sub(origin.1)?;
        let w = i32::try_from(rect.width()).ok()?;
        let h = i32::try_from(rect.height()).ok()?;
        let border = 2.min(w).min(h);
        let right = x.checked_add(w - border)?;
        let bottom = y.checked_add(h - border)?;
        Some([
            Rectangle::new((x, y).into(), (w, border).into()),
            Rectangle::new((x, bottom).into(), (w, border).into()),
            Rectangle::new((x, y).into(), (border, h).into()),
            Rectangle::new((right, y).into(), (border, h).into()),
            Rectangle::new((x, y).into(), (w, h).into()),
        ])
    }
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
    fn preview_uses_output_local_bounds_and_is_absent_on_other_outputs() {
        let now = Instant::now();
        let preview = preview(now);
        let rectangles = preview.rectangles((-1280, 100), now + DURATION).unwrap();
        assert_eq!(
            rectangles[4],
            Rectangle::new((1280, -100).into(), (640, 756).into())
        );
        assert_eq!(preview.elements(OutputId(1), (0, 0), now).len(), 5);
        assert!(preview.elements(OutputId(2), (0, 0), now).is_empty());
    }
}
