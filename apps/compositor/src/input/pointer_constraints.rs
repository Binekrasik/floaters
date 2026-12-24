//! Seat constraints keep absolute motion inside the focused surface while preserving relative input.
//! Constraint state belongs to the event-loop thread; cursor hints apply only when a lock ends.
//!
//! An active constraint holds only while its surface is what the pointer is over. Finding that
//! out takes a hit test, which [`State::sync_pointer_constraint_with`] does after client
//! requests, window changes, scenes drawn and pointer motion. In between nothing can have
//! changed the answer, so an event that finds the constraint still verified skips the test.
//! Everything that redraws an output calls [`State::unverify_pointer_constraint`].
use super::targets::{PointerHit, SurfaceTarget};
use crate::state::State;
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    input::pointer::{MotionEvent, PointerHandle},
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER},
    wayland::{
        compositor::{self, RegionAttributes, SurfaceAttributes},
        pointer_constraints::{
            PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
        },
    },
};

pub(crate) struct ActiveConstraint {
    surface: WlSurface,
    origin: Point<f64, Logical>,
    cursor_hint: Option<Point<f64, Logical>>,
    /// The pointer position the constraint was last found to hold at, `None` once the scene
    /// changed.
    verified_at: Option<Point<f64, Logical>>,
    /// Room for a copy of the client's confinement region, reused between motions.
    region: RegionAttributes,
}

impl State {
    /// Makes the constraint match the scene: ends one that no longer holds, or starts the one
    /// the surface under the pointer asks for.
    pub(crate) fn sync_pointer_constraint(&mut self) {
        self.sync_pointer_constraint_with(PointerHit::Unknown);
    }

    /// Has the next pointer event check the constraint against the scene again.
    pub(crate) fn unverify_pointer_constraint(&mut self) {
        if let Some(active) = &mut self.pointer_constraint {
            active.verified_at = None;
        }
    }

    /// Ends the active constraint if it no longer holds.
    pub(super) fn verify_pointer_constraint(&mut self) {
        if self.pointer_constraint.is_some() && !self.constraint_verified() {
            self.sync_pointer_constraint();
        }
    }

    /// The constrained surface and its origin.
    pub(super) fn constraint_focus(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.pointer_constraint
            .as_ref()
            .map(|active| (active.surface.clone(), active.origin))
    }

    /// Whether the active constraint is known to hold without a hit test.
    fn constraint_verified(&self) -> bool {
        let (Some(active), Some(pointer)) = (&self.pointer_constraint, self.seat.get_pointer())
        else {
            return false;
        };
        active.verified_at == Some(self.pointer_location)
            && active.surface.is_alive()
            && !self.is_locked()
            && !self.secure.is_active()
            && self.recovery_prompt.is_none()
            && self.confirm.is_none()
            && self.screenshot.is_none()
            // Whatever is in motion can reach the pointer at any time.
            && self.animation_timer.is_none()
            && self.layer_transition_timer.is_none()
            && pointer.current_focus().as_ref() == Some(&active.surface)
            && self.constraint_allowed(&active.surface)
            && with_pointer_constraint(&active.surface, &pointer, |constraint| {
                constraint.is_some_and(|constraint| constraint.is_active())
            })
    }

    /// [`Self::sync_pointer_constraint`] with what the caller found under the pointer.
    pub(super) fn sync_pointer_constraint_with(&mut self, hit: PointerHit<'_>) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let focused = pointer.current_focus();
        if self.pointer_constraint.is_none()
            && focused.as_ref().is_none_or(|surface| {
                with_pointer_constraint(surface, &pointer, |constraint| constraint.is_none())
            })
        {
            return;
        }
        let focus = focused.and_then(|surface| {
            if !self.constraint_allowed(&surface) {
                return None;
            }
            let found;
            let target = match hit {
                PointerHit::Known(target) => target,
                PointerHit::Unknown => {
                    found = self.pointer_target();
                    found.as_ref()
                }
            };
            match target {
                Some(SurfaceTarget::Surface {
                    focus: (under, origin),
                    ..
                }) if *under == surface => Some((surface, *origin)),
                Some(SurfaceTarget::Surface { .. } | SurfaceTarget::Decoration(..)) | None => None,
            }
        });
        if let Some(active) = &self.pointer_constraint {
            let valid = focus.as_ref().is_some_and(|(surface, origin)| {
                surface == &active.surface
                    && with_pointer_constraint(surface, &pointer, |constraint| {
                        constraint.is_some_and(|constraint| {
                            constraint.is_active()
                                && constraint.region().is_none_or(|region| {
                                    region
                                        .contains((self.pointer_location - *origin).to_i32_floor())
                                })
                        })
                    })
            });
            if !valid {
                self.release_pointer_constraint();
            } else if let Some((_, origin)) = focus
                && let Some(active) = &mut self.pointer_constraint
            {
                active.origin = origin;
                active.verified_at = Some(self.pointer_location);
            }
            return;
        }
        let Some((surface, origin)) = focus else {
            return;
        };
        let eligible = with_pointer_constraint(&surface, &pointer, |constraint| {
            constraint.is_some_and(|constraint| {
                constraint.region().is_none_or(|region| {
                    region.contains((self.pointer_location - origin).to_i32_floor())
                })
            })
        });
        if !eligible || !self.grab_nested_pointer(true) {
            return;
        }
        let cursor_hint = with_pointer_constraint(&surface, &pointer, |constraint| {
            let constraint = constraint.expect("constraint checked on the owner thread");
            if !constraint.is_active() {
                constraint.activate();
            }
            match &*constraint {
                PointerConstraint::Locked(locked) => locked.cursor_position_hint(),
                PointerConstraint::Confined(_) => None,
            }
        });
        self.pointer_constraint = Some(ActiveConstraint {
            surface,
            origin,
            cursor_hint,
            verified_at: Some(self.pointer_location),
            region: RegionAttributes::default(),
        });
    }

    fn constraint_allowed(&self, surface: &WlSurface) -> bool {
        if self.is_window_operation_active()
            || self.switcher.is_open()
            || self.overview.is_open()
            || self.backend.as_ref().is_some_and(|backend| !backend.active)
            || self
                .nested
                .as_ref()
                .is_some_and(|nested| !nested.window.has_focus())
        {
            return false;
        }
        self.seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .is_some_and(|focus| root_surface(&WlSurface::from(focus)) == root_surface(surface))
    }

    pub(crate) fn release_pointer_constraint(&mut self) {
        let Some(active) = self.pointer_constraint.take() else {
            return;
        };
        self.grab_nested_pointer(false);
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if active.surface.is_alive() {
            with_pointer_constraint(&active.surface, &pointer, |constraint| {
                if let Some(constraint) = constraint
                    && constraint.is_active()
                {
                    constraint.deactivate();
                }
            });
        }
        let old = crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location);
        if let Some(hint) = active.cursor_hint
            && let Some(position) = self.clamp_pointer_position(active.origin + hint)
        {
            self.pointer_location = position;
        }
        let focus = self.pointer_motion_focus();
        pointer.motion(
            self,
            focus,
            &MotionEvent {
                location: self.pointer_location,
                serial: SERIAL_COUNTER.next_serial(),
                time: self.clock.now().as_millis(),
            },
        );
        pointer.frame(self);
        self.request_cursor_update(old);
    }

    /// Where a motion to `position` leaves the pointer, `None` when a lock holds it.
    pub(crate) fn constrained_pointer_position(
        &mut self,
        position: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        let Some(active) = &mut self.pointer_constraint else {
            return Some(position);
        };
        let pointer = self.seat.get_pointer()?;
        let copy = &mut active.region;
        // The constraint and the input region sit behind the same lock of the surface's data, so
        // one of the two has to be copied.
        let has_region =
            with_pointer_constraint(
                &active.surface,
                &pointer,
                |constraint| match &*constraint? {
                    PointerConstraint::Locked(_) => None,
                    PointerConstraint::Confined(confined) => {
                        copy.rects.clear();
                        let region = confined.region();
                        if let Some(region) = region {
                            copy.rects.extend_from_slice(&region.rects);
                        }
                        Some(region.is_some())
                    }
                },
            )?;
        let region = has_region.then_some(&active.region);
        let size =
            with_renderer_surface_state(&active.surface, |state| state.surface_size()).flatten()?;
        let local = self.pointer_location - active.origin;
        let clipped = compositor::with_states(&active.surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            confine_motion(
                local,
                position - active.origin,
                Rectangle::from_size(size),
                attributes.current().input_region.as_ref(),
                region,
            )
        });
        Some(active.origin + clipped)
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {
        self.sync_pointer_constraint();
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        if let Some(active) = &mut self.pointer_constraint
            && active.surface == *surface
            && location.x.is_finite()
            && location.y.is_finite()
        {
            active.cursor_hint = Some(location);
        }
    }
}

fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = compositor::get_parent(&root) {
        root = parent;
    }
    root
}

fn confine_motion(
    start: Point<f64, Logical>,
    end: Point<f64, Logical>,
    bounds: Rectangle<i32, Logical>,
    input: Option<&RegionAttributes>,
    region: Option<&RegionAttributes>,
) -> Point<f64, Logical> {
    let clipped = confine_segment(start, end, bounds, input, region);
    if clipped == end {
        return end;
    }
    let horizontal = confine_segment(clipped, (end.x, clipped.y).into(), bounds, input, region);
    confine_segment(
        horizontal,
        (horizontal.x, end.y).into(),
        bounds,
        input,
        region,
    )
}

/// Crossings held on the stack: both ends of a motion and the edges of 15 rectangles.
const INLINE_CROSSINGS: usize = 2 + 4 * 15;

fn confine_segment(
    start: Point<f64, Logical>,
    end: Point<f64, Logical>,
    bounds: Rectangle<i32, Logical>,
    input: Option<&RegionAttributes>,
    region: Option<&RegionAttributes>,
) -> Point<f64, Logical> {
    let delta = end - start;
    let at = |t: f64| start + Point::from((delta.x * t, delta.y * t));
    let contains = |point: Point<f64, Logical>| {
        bounds.to_f64().contains(point)
            && input.is_none_or(|input| input.contains(point.to_i32_floor()))
            && region.is_none_or(|region| region.contains(point.to_i32_floor()))
    };
    if input.is_none() && region.is_none() && contains(start) && contains(end) {
        return end;
    }
    let region_rects =
        |region: Option<&RegionAttributes>| region.map_or(0, |region| region.rects.len());
    let capacity = 2 + 4 * (1 + region_rects(input) + region_rects(region));
    let mut inline = [0.0; INLINE_CROSSINGS];
    let mut heap = Vec::new();
    let buffer = if capacity <= INLINE_CROSSINGS {
        &mut inline[..]
    } else {
        heap.resize(capacity, 0.0);
        &mut heap[..]
    };
    buffer[1] = 1.0;
    let mut count = 2;
    let rectangles = std::iter::once(&bounds).chain(
        input
            .into_iter()
            .chain(region)
            .flat_map(|region| region.rects.iter().map(|(_, rect)| rect)),
    );
    for rect in rectangles {
        let rect = rect.to_f64();
        for (offset, movement, low, high) in [
            (start.x, delta.x, rect.loc.x, rect.loc.x + rect.size.w),
            (start.y, delta.y, rect.loc.y, rect.loc.y + rect.size.h),
        ] {
            if movement != 0.0 {
                for crossing in [low, high].map(|edge| (edge - offset) / movement) {
                    if crossing > 0.0 && crossing < 1.0 {
                        buffer[count] = crossing;
                        count += 1;
                    }
                }
            }
        }
    }
    let crossings = &mut buffer[..count];
    crossings.sort_unstable_by(f64::total_cmp);
    for interval in crossings.windows(2) {
        let [enter, exit] = *interval else {
            unreachable!("windows has length two")
        };
        let middle = at(enter.midpoint(exit));
        if !contains(middle) {
            let inset = 1.0 / (256.0 * delta.x.abs().max(delta.y.abs()).max(1.0));
            return at((enter - inset).max(0.0));
        }
    }
    if contains(end) {
        end
    } else {
        let inset = 1.0 / (256.0 * delta.x.abs().max(delta.y.abs()).max(1.0));
        at((1.0 - inset).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::wayland::compositor::RectangleKind::{Add, Subtract};

    #[test]
    fn a_region_of_many_rectangles_confines_like_a_plain_one() {
        let bounds = Rectangle::from_size((200, 200).into());
        let plain = RegionAttributes {
            rects: vec![(Add, Rectangle::from_size((100, 200).into()))],
        };
        // Columns that touch cover the same area with far more edges to cross.
        let columns = RegionAttributes {
            rects: (0..100)
                .map(|x| (Add, Rectangle::new((x, 0).into(), (1, 200).into())))
                .collect(),
        };
        let start = (20.5, 20.0).into();
        for end in [(300.0, 20.0), (90.0, 150.0), (-40.0, 260.0), (20.5, 20.0)] {
            assert_eq!(
                confine_motion(start, end.into(), bounds, None, Some(&columns)),
                confine_motion(start, end.into(), bounds, None, Some(&plain)),
                "{end:?}"
            );
        }
    }

    #[test]
    fn confinement_clips_to_surface_input_and_constraint_regions_without_crossing_holes() {
        let bounds = Rectangle::from_size((200, 200).into());
        let input = RegionAttributes {
            rects: vec![(Add, Rectangle::new((10, 10).into(), (100, 100).into()))],
        };
        let region = RegionAttributes {
            rects: vec![
                (Add, bounds),
                (Subtract, Rectangle::new((50, 0).into(), (10, 200).into())),
            ],
        };
        let start = (20.0, 20.0).into();
        for (end, input, region, edge) in [
            ((300.0, 20.0), None, None, 200.0),
            ((200.0, 20.0), None, None, 200.0),
            ((190.0, 20.0), Some(&input), None, 110.0),
            ((100.0, 20.0), Some(&input), Some(&region), 50.0),
        ] {
            let clipped = confine_motion(start, end.into(), bounds, input, region);
            assert!(clipped.x < edge && clipped.x >= edge - 1.0 / 256.0);
            assert_eq!(clipped.y, 20.0);
        }
        assert_eq!(
            confine_motion(
                start,
                (30.0, 40.0).into(),
                bounds,
                Some(&input),
                Some(&region)
            ),
            (30.0, 40.0).into()
        );
        assert_eq!(confine_motion(start, start, bounds, None, None), start);
        let clipped = confine_motion(start, (-100.0, 20.0).into(), bounds, None, None);
        assert!(clipped.x >= 0.0 && clipped.x <= 1.0 / 256.0);
        let sliding = confine_motion(start, (300.0, 100.0).into(), bounds, None, None);
        assert!(sliding.x < 200.0 && sliding.x > 199.0);
        assert_eq!(sliding.y, 100.0);
    }
}
