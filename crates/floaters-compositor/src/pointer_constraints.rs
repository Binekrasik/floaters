//! Seat constraints keep absolute motion inside the focused surface while preserving relative input.
//! Constraint state belongs to the event-loop thread; cursor hints apply only when a lock ends.
use crate::protocol::State;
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
}

impl State {
    pub(crate) fn sync_pointer_constraint(&mut self) {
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
            let origin = self.surface_origin(&surface)?;
            self.constraint_allowed(&surface)
                .then_some((surface, origin))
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
            } else if let Some((_, origin)) = focus {
                self.pointer_constraint
                    .as_mut()
                    .expect("active constraint checked")
                    .origin = origin;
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
        });
    }

    fn constraint_allowed(&self, surface: &WlSurface) -> bool {
        if self.interaction.is_some()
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
        let scale = self.constraint_scale(&active.surface);
        if let Some(hint) = active.cursor_hint
            && let Some(position) = self.clamp_pointer_position(
                self.pointer_location
                    + Point::from((
                        (hint.x - (self.pointer_location.x - active.origin.x)) * scale.0,
                        (hint.y - (self.pointer_location.y - active.origin.y)) * scale.1,
                    )),
            )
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

    pub(crate) fn constrained_pointer_position(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        let Some(active) = &self.pointer_constraint else {
            return Some(position);
        };
        let pointer = self.seat.get_pointer()?;
        let region =
            with_pointer_constraint(
                &active.surface,
                &pointer,
                |constraint| match &*constraint? {
                    PointerConstraint::Locked(_) => None,
                    PointerConstraint::Confined(confined) => Some(confined.region().cloned()),
                },
            )?;
        let size =
            with_renderer_surface_state(&active.surface, |state| state.surface_size()).flatten()?;
        let input = compositor::with_states(&active.surface, |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .input_region
                .clone()
        });
        let scale = self.constraint_scale(&active.surface);
        let local = self.pointer_location - active.origin;
        let delta = position - self.pointer_location;
        let clipped = confine_motion(
            local,
            local + Point::from((delta.x / scale.0, delta.y / scale.1)),
            Rectangle::from_size(size),
            input.as_ref(),
            region.as_ref(),
        );
        Some(
            self.pointer_location
                + Point::from((
                    (clipped.x - local.x) * scale.0,
                    (clipped.y - local.y) * scale.1,
                )),
        )
    }

    fn constraint_scale(&self, surface: &WlSurface) -> (f64, f64) {
        self.window_id(&root_surface(surface))
            .and_then(|id| Some((self.windows.get(&id)?, self.policy.window(id)?)))
            .map_or((1.0, 1.0), |(managed, window)| {
                crate::scene::content_scale(managed, window.geometry(), window.placement())
            })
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
    let mut crossings = vec![0.0, 1.0];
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
                crossings.extend(
                    [low, high]
                        .map(|edge| (edge - offset) / movement)
                        .into_iter()
                        .filter(|t| *t > 0.0 && *t < 1.0),
                );
            }
        }
    }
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
