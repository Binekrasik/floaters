//! Interactive resizing and rearranging of tiled windows, on the event-loop thread.
//!
//! A dragged tile keeps its placement and geometry in the policy until it is released; only where
//! it is drawn follows the pointer, through [`Animations::drag_tile`]. The tiles around it pull on
//! it, and releasing it drops it into the one that does: its own, another window's, which it swaps
//! with, or a free one. Where no tile pulls on it, it becomes a floating window.
//!
//! [`Animations::drag_tile`]: crate::animation::Animations::drag_tile
use crate::{animation::VisualRect, state::State};
use floaters_core::{OutputId, Placement, Rect, ResizeEdge, TileDrop, WindowId};
use smithay::utils::{Logical, Point};
use std::time::Instant;

/// The furthest a tile pulls on a dragged window, in logical pixels. Beyond it the window is loose.
const PULL: f64 = 192.0;
/// The most of a window's or tile's smaller side that the pull may reach over, so that small tiles
/// leave room between them where a window is loose.
const PULL_SHARE: f64 = 0.4;

/// A pointer or finger dragging a tile.
#[derive(Clone, Copy)]
pub(crate) struct TileDrag {
    pub(crate) id: WindowId,
    /// Where the window was drawn when it was grabbed.
    pub(crate) grabbed: Rect,
    pub(crate) start: Point<f64, Logical>,
    pub(crate) position: Point<f64, Logical>,
}

/// What releasing a dragged tile does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Release {
    /// The window's own tile holds it.
    Return,
    Drop(TileDrop),
    /// No tile holds it.
    Untile,
}

/// The hold of one tile on a dragged window.
#[derive(Clone, Copy, Debug)]
struct Pull {
    /// The nearest position that lines the window up with the tile.
    rest: (f64, f64),
    distance: f64,
    reach: f64,
}

impl Pull {
    /// `None` when `free`, where the window would be without any pull, is out of reach.
    fn new(free: VisualRect, tile: Rect) -> Option<Self> {
        let tile = VisualRect::from(tile);
        let smaller = free.w.min(free.h).min(tile.w).min(tile.h);
        let reach = PULL.min(smaller * PULL_SHARE);
        let x = aligned(free.x, free.w, tile.x, tile.w, reach);
        let y = aligned(free.y, free.h, tile.y, tile.h, reach);
        let distance = (free.x - x).hypot(free.y - y);
        (distance < reach).then_some(Self {
            rest: (x, y),
            distance,
            reach,
        })
    }

    /// `free` as this pull lets it be drawn: at a distance `d`, `d³ / reach²` from the tile. The
    /// tile barely gives at first, the window catches up with the pointer as it comes loose, and
    /// nothing is left of the pull at `reach`, so there is no jump.
    fn apply(self, free: VisualRect) -> VisualRect {
        let slack = (self.distance / self.reach).powi(2);
        let (x, y) = self.rest;
        VisualRect {
            x: x + (free.x - x) * slack,
            y: y + (free.y - y) * slack,
            ..free
        }
    }
}

/// The position nearest to `position` that lines a window up with either end of a tile along one
/// axis. When the two ends are too close together for their pulls to stay apart, every position
/// between them counts as lined up.
fn aligned(position: f64, length: f64, tile: f64, tile_length: f64, reach: f64) -> f64 {
    let end = tile + tile_length - length;
    let (low, high) = (tile.min(end), tile.max(end));
    if high - low < 2.0 * reach {
        position.clamp(low, high)
    } else if position < f64::midpoint(low, high) {
        low
    } else {
        high
    }
}

/// Where a window dragged to `free` is drawn, and what releasing it there does. The nearest tile
/// holds it; of two equally near ones, the one under `pointer`.
fn hold(
    free: VisualRect,
    pointer: Point<f64, Logical>,
    home: Rect,
    drops: Vec<TileDrop>,
) -> (VisualRect, Release) {
    let nearest = std::iter::once((home, Release::Return))
        .chain(
            drops
                .into_iter()
                .map(|drop| (drop.geometry, Release::Drop(drop))),
        )
        .filter_map(|(tile, release)| {
            let elsewhere = !tile.contains(pointer.x, pointer.y);
            Some((Pull::new(free, tile)?, elsewhere, release))
        })
        .min_by(|(a, a_elsewhere, _), (b, b_elsewhere, _)| {
            a.distance
                .total_cmp(&b.distance)
                .then(a_elsewhere.cmp(b_elsewhere))
        });
    let (visual, release) = nearest.map_or((free, Release::Untile), |(pull, _, release)| {
        (pull.apply(free), release)
    });
    // Whole pixels keep the content sharp.
    let visual = VisualRect {
        x: visual.x.round(),
        y: visual.y.round(),
        ..visual
    };
    (visual, release)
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

    /// `None` when the window isn't tiled any more.
    fn hold_tile(&self, drag: &TileDrag) -> Option<(VisualRect, Release)> {
        let window = self
            .policy
            .window(drag.id)
            .filter(|window| matches!(window.placement(), Placement::Snapped(_)))?;
        let home = window.geometry();
        let delta = drag.position - drag.start;
        let free = VisualRect {
            x: f64::from(drag.grabbed.x()) + delta.x,
            y: f64::from(drag.grabbed.y()) + delta.y,
            ..home.into()
        };
        let output = self
            .output_at(drag.position)
            .map_or(window.output(), |(output, _)| output);
        let drops = self.policy.tile_drops(drag.id, output);
        Some(hold(free, drag.position, home, drops))
    }

    /// The tile a dragged window moves to if it is released now.
    pub(crate) fn tile_drop(&self, drag: &TileDrag) -> Option<TileDrop> {
        match self.hold_tile(drag)?.1 {
            Release::Drop(drop) => Some(drop),
            Release::Return | Release::Untile => None,
        }
    }

    /// Draws a dragged tile at the pointer, held back by the tile that pulls on it.
    pub(crate) fn drag_tile(&mut self, drag: &TileDrag) {
        let Some((visual, _)) = self.hold_tile(drag) else {
            return;
        };
        self.animations.drag_tile(drag.id, visual);
        self.sync_tiling_preview_and_timer(Instant::now());
        self.request_redraw();
    }

    /// Releases a dragged tile. It glides into the tile that holds it, whose window glides the
    /// other way, or shrinks to its floating size under the pointer.
    pub(crate) fn release_tile(&mut self, drag: &TileDrag) {
        let Some(home) = self
            .policy
            .window(drag.id)
            .map(floaters_core::Window::output)
        else {
            return;
        };
        let released = match self.hold_tile(drag) {
            None | Some((_, Release::Return)) => None,
            Some((_, Release::Drop(drop))) => match self.policy.drop_tile(drag.id, drop) {
                Ok(()) => Some((drop.output, drop.occupant)),
                Err(error) => {
                    tracing::debug!(?error, "tile drop rejected");
                    None
                }
            },
            Some((visual, Release::Untile)) => self
                .untile_at(drag.id, visual, drag.position)
                .map(|output| (output, None)),
        };
        let Some((output, occupant)) = released else {
            self.return_tile(drag.id);
            return;
        };
        let now = Instant::now();
        self.animations.glide(drag.id, output, now);
        if let Some(occupant) = occupant {
            self.animations.glide(occupant, home, now);
        }
        self.configure_windows();
    }

    /// Makes a tile drawn at `visual` a floating window that `pointer` holds at the same spot of
    /// its title bar. Returns the output it is on, or `None` if it stays tiled.
    fn untile_at(
        &mut self,
        id: WindowId,
        visual: VisualRect,
        pointer: Point<f64, Logical>,
    ) -> Option<OutputId> {
        let window = self.policy.window(id)?;
        let output = self
            .output_at(pointer)
            .map_or(window.output(), |(output, _)| output);
        let geometry = crate::input::restored_drag_geometry(
            visual.rounded_rect()?,
            window.restore_geometry(),
            pointer,
        )?;
        self.scene_changed();
        let result = self
            .policy
            .restore(id)
            .and_then(|()| self.policy.move_resize(id, output, geometry));
        if let Err(error) = result {
            tracing::debug!(?error, "untile dragged window");
            return None;
        }
        Some(output)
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
    use floaters_core::Snap;

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect::new(x, y, w, h).unwrap()
    }
    fn drop(snap: Snap, geometry: Rect) -> TileDrop {
        TileDrop {
            output: OutputId(1),
            snap,
            geometry,
            occupant: None,
        }
    }
    /// `home` dragged by its top left corner to `(x, y)`.
    fn held(home: Rect, x: f64, y: f64, drops: &[TileDrop]) -> (f64, Release) {
        let free = VisualRect {
            x,
            y,
            ..home.into()
        };
        let (visual, release) = hold(free, (x + 1.0, y + 1.0).into(), home, drops.to_vec());
        (visual.x, release)
    }

    #[test]
    fn a_tile_holds_a_window_until_its_pull_is_gone() {
        let home = rect(0, 0, 640, 800);
        let next = drop(Snap::Right, rect(640, 0, 640, 800));
        let at = |x: f64| held(home, x, 0.0, &[next]);
        assert_eq!(at(0.0), (0.0, Release::Return));
        assert_eq!(at(PULL / 4.0), (3.0, Release::Return));
        assert_eq!(at(PULL / 2.0), (24.0, Release::Return));
        assert_eq!(at(PULL - 1.0).1, Release::Return);
        for x in [PULL, 300.0, 640.0 - PULL] {
            assert_eq!(at(x), (x, Release::Untile), "loose between the tiles");
        }
        assert_eq!(at(640.0 - PULL / 2.0), (616.0, Release::Drop(next)));
        assert_eq!(at(640.0), (640.0, Release::Drop(next)));
        assert_eq!(held(home, 640.0, PULL, &[next]).1, Release::Untile);
        let mut previous = 0.0;
        for step in 0..=900 {
            let (x, _) = at(f64::from(step));
            assert!((0.0..=4.0).contains(&(x - previous)), "a jump at {step}");
            previous = x;
        }
    }

    #[test]
    fn small_tiles_leave_room_to_come_loose() {
        let home = rect(0, 0, 300, 200);
        let next = drop(Snap::BottomLeft, rect(0, 200, 300, 200));
        assert_eq!(held(home, 0.0, 79.0, &[next]).1, Release::Return);
        assert_eq!(held(home, 0.0, 100.0, &[next]).1, Release::Untile);
        assert_eq!(held(home, 0.0, 121.0, &[next]).1, Release::Drop(next));
    }

    #[test]
    fn tiles_of_another_size_hold_a_window_at_either_end() {
        let home = rect(1400, 0, 520, 1000);
        let wide = drop(Snap::Left, rect(0, 0, 1400, 1000));
        for (x, expected) in [
            (0.0, Release::Drop(wide)),
            (440.0, Release::Untile),
            (880.0, Release::Drop(wide)),
        ] {
            assert_eq!(held(home, x, 0.0, &[wide]), (x, expected));
        }
        // A window a little larger or smaller than the tile fits anywhere between the ends.
        assert_eq!(aligned(50.0, 600.0, 0.0, 700.0, PULL), 50.0);
        assert_eq!(aligned(150.0, 600.0, 0.0, 700.0, PULL), 100.0);
        assert_eq!(aligned(-150.0, 700.0, 0.0, 600.0, PULL), -100.0);
    }

    #[test]
    fn the_pointer_decides_between_equally_near_tiles() {
        let home = rect(0, 0, 640, 800);
        let top = drop(Snap::TopRight, rect(640, 0, 640, 400));
        let bottom = drop(Snap::BottomRight, rect(640, 400, 640, 400));
        for drops in [[top, bottom], [bottom, top]] {
            assert_eq!(held(home, 640.0, 0.0, &drops).1, Release::Drop(top));
            assert_eq!(held(home, 640.0, 400.0, &drops).1, Release::Drop(bottom));
        }
    }
}
