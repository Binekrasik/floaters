//! Interactive resizing and rearranging of tiled windows, on the event-loop thread.
//!
//! A dragged tile keeps its placement and geometry in the policy until it is released; only where
//! it is drawn follows the pointer, through [`Animations::drag_tile`]. Releasing it over another
//! tile swaps the two, and anywhere else sends it back.
//!
//! [`Animations::drag_tile`]: crate::animations::Animations::drag_tile
use crate::{animations::VisualRect, protocol::State};
use floaters_core::{OutputId, Placement, Rect, ResizeEdge, TileDrop, WindowId};
use smithay::utils::{Logical, Point};
use std::time::Instant;

/// How close to a tile's place a dragged window feels its pull, in logical pixels. A window has to
/// be dragged this far before it can be dropped elsewhere.
const PULL: f64 = 96.0;

/// A pointer or finger dragging a tile.
#[derive(Clone, Copy)]
pub(crate) struct TileDrag {
    pub(crate) id: WindowId,
    /// Where the window was drawn when it was grabbed.
    pub(crate) grabbed: Rect,
    pub(crate) start: Point<f64, Logical>,
    pub(crate) position: Point<f64, Logical>,
}

impl TileDrag {
    fn is_loose(&self) -> bool {
        let delta = self.position - self.start;
        delta.x.hypot(delta.y) >= PULL
    }
}

/// `free` pulled towards the nearest of `places`.
///
/// A place holds a window still at its exact position and lets go gradually: at a distance `d`
/// below [`PULL`] the window is drawn `d² / PULL` away. That makes the first pixels of a drag
/// heavy, lets the window catch up with the pointer as it comes loose, and draws it into a place
/// as it gets near, all without a jump.
fn pulled(free: VisualRect, places: impl IntoIterator<Item = Rect>) -> VisualRect {
    let nearest = places
        .into_iter()
        .map(|place| {
            let place = VisualRect::from(place);
            let x = resting(free.x, free.w, place.x, place.w);
            let y = resting(free.y, free.h, place.y, place.h);
            (x, y, (free.x - x).hypot(free.y - y))
        })
        .min_by(|a, b| a.2.total_cmp(&b.2));
    let (x, y) = match nearest {
        Some((x, y, distance)) if distance < PULL => {
            let slack = distance / PULL;
            (x + (free.x - x) * slack, y + (free.y - y) * slack)
        }
        _ => (free.x, free.y),
    };
    // Whole pixels keep the content sharp.
    VisualRect {
        x: x.round(),
        y: y.round(),
        ..free
    }
}

/// The position nearest to `position` where a window `length` long lies inside the place along one
/// axis, or covers it if the window is longer.
fn resting(position: f64, length: f64, place: f64, place_length: f64) -> f64 {
    let end = place + place_length - length;
    position.clamp(place.min(end), place.max(end))
}

impl State {
    /// Resizes a tile and its neighbours by moving `edge` to where `geometry` puts it.
    pub(crate) fn resize_tile(&mut self, id: WindowId, geometry: Rect, edge: ResizeEdge) {
        match self.policy.resize_tile(id, geometry, edge) {
            Ok(false) => {}
            Ok(true) => {
                self.sync_animations();
                for tile in self.policy.tile_group(id) {
                    self.configure_window(tile);
                }
                self.request_redraw();
            }
            Err(error) => tracing::debug!(?error, "tile resize rejected"),
        }
    }

    /// Where the dragged tile goes if it is released now.
    pub(crate) fn tile_drop(&self, drag: &TileDrag) -> Option<TileDrop> {
        if !drag.is_loose() {
            return None;
        }
        let (output, _) = self.output_at(drag.position)?;
        self.policy
            .tile_drop(drag.id, output, drag.position.x, drag.position.y)
    }

    /// Draws a dragged tile at the pointer, held back by its own place and the one below.
    pub(crate) fn drag_tile(&mut self, drag: &TileDrag) {
        let Some(window) = self
            .policy
            .window(drag.id)
            .filter(|window| matches!(window.placement(), Placement::Snapped(_)))
        else {
            return;
        };
        let home = window.geometry();
        let delta = drag.position - drag.start;
        let free = VisualRect {
            x: f64::from(drag.grabbed.x()) + delta.x,
            y: f64::from(drag.grabbed.y()) + delta.y,
            ..home.into()
        };
        let target = self.tile_drop(drag).map(|drop| drop.geometry);
        let visual = pulled(free, std::iter::once(home).chain(target));
        self.animations.drag_tile(drag.id, visual);
        self.sync_tiling_preview_and_timer(Instant::now());
        self.request_redraw();
    }

    /// Releases a dragged tile: it glides to the place below, whose window glides the other way,
    /// or back to its own.
    pub(crate) fn release_tile(&mut self, drag: &TileDrag) {
        let Some(drop) = self.tile_drop(drag) else {
            self.return_tile(drag.id);
            return;
        };
        let Some(home) = self
            .policy
            .window(drag.id)
            .map(floaters_core::Window::output)
        else {
            return;
        };
        if let Err(error) = self.policy.drop_tile(drag.id, drop) {
            tracing::debug!(?error, "tile drop rejected");
            self.return_tile(drag.id);
            return;
        }
        let now = Instant::now();
        self.animations.glide(drag.id, drop.output, now);
        if let Some(occupant) = drop.occupant {
            self.animations.glide(occupant, home, now);
        }
        self.configure_windows();
    }

    /// Glides a dragged tile back to its place. Does nothing for other windows.
    pub(crate) fn return_tile(&mut self, id: WindowId) {
        let output: Option<OutputId> = self.policy.window(id).map(floaters_core::Window::output);
        if let Some(output) = output
            && self.animations.is_dragged(id)
        {
            let now = Instant::now();
            self.animations.glide(id, output, now);
            self.sync_tiling_preview_and_timer(now);
            self.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64, y: f64) -> VisualRect {
        VisualRect {
            x,
            y,
            ..Rect::new(0, 0, 640, 800).unwrap().into()
        }
    }

    #[test]
    fn a_tile_resists_then_catches_up_and_is_drawn_into_the_next_place() {
        let home = Rect::new(0, 0, 640, 800).unwrap();
        let next = Rect::new(640, 0, 640, 800).unwrap();
        let x = |free: f64| pulled(at(free, 0.0), [home, next]).x;
        assert_eq!(x(0.0), 0.0);
        assert!(x(8.0) <= 1.0, "the first pixels barely move it");
        assert_eq!(x(PULL / 2.0), PULL / 4.0);
        for free in [PULL, 300.0, 640.0 - PULL] {
            assert_eq!(x(free), free, "loose between the places");
        }
        assert_eq!(x(640.0 - PULL / 2.0), 640.0 - PULL / 4.0);
        assert_eq!(x(640.0), 640.0);
        let mut previous = 0.0;
        for step in 0..=760 {
            let next = x(f64::from(step));
            assert!(
                next >= previous && next - previous <= 3.0,
                "no jump at {step}"
            );
            previous = next;
        }
        assert_eq!(pulled(at(-50.0, 0.0), []).x, -50.0);
    }

    #[test]
    fn places_of_another_size_hold_a_window_inside_or_over_them() {
        // Longer than the place: anywhere that covers it.
        assert_eq!(resting(500.0, 1000.0, 1000.0, 300.0), 500.0);
        assert_eq!(resting(200.0, 1000.0, 1000.0, 300.0), 300.0);
        assert_eq!(resting(1100.0, 1000.0, 1000.0, 300.0), 1000.0);
        // Shorter: anywhere inside.
        assert_eq!(resting(100.0, 200.0, 0.0, 800.0), 100.0);
        assert_eq!(resting(700.0, 200.0, 0.0, 800.0), 600.0);
    }
}
