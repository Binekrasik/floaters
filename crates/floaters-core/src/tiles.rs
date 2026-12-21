//! Tiled placement: the halves and quarters of a work area and the dividers between them.
//!
//! Each workspace of each output has one vertical and one horizontal divider, shared by every tile
//! there. Moving a divider resizes the tiles on both sides of it, so tiles never overlap or leave
//! gaps. The dividers start in the middle and return there when a window is tiled onto a workspace
//! that has no tiles.

use crate::windows::{Output, WindowManager};
use crate::{
    OutputId, Placement, PolicyError, Rect, ResizeEdge, Snap, Window, WindowId, WorkspaceId,
};
use std::collections::BTreeMap;

/// The least a tile shrinks to along either axis in logical pixels, if its window allows less.
const MIN_TILE: u32 = 120;

/// Where a divider sits, as an exact fraction of the work area so that a temporary change of the
/// area doesn't lose the position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Divider {
    position: u32,
    /// Never zero.
    length: u32,
}
impl Divider {
    /// Distance from the start of a `length` pixels long area, leaving both sides at least one
    /// pixel where the area has two.
    fn at(self, length: u32) -> u32 {
        let position = u64::from(self.position) * u64::from(length) / u64::from(self.length);
        u32::try_from(position)
            .unwrap_or(length)
            .clamp(1, length.saturating_sub(1).max(1))
    }
}

/// The dividers of one workspace on one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Split {
    x: Divider,
    y: Divider,
}
impl Default for Split {
    fn default() -> Self {
        let half = Divider {
            position: 1,
            length: 2,
        };
        Self { x: half, y: half }
    }
}
/// Dividers that have been moved; every other workspace has the default.
pub(crate) type Splits = BTreeMap<(OutputId, WorkspaceId), Split>;

pub(crate) fn split_of(splits: &Splits, output: OutputId, workspace: WorkspaceId) -> Split {
    splits
        .get(&(output, workspace))
        .copied()
        .unwrap_or_default()
}

/// What a tile covers along one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Span {
    BeforeDivider,
    AfterDivider,
    Full,
}
impl Span {
    /// Offset and length within an area of `length` pixels.
    fn resolve(self, divider: Divider, length: u32) -> (u32, u32) {
        let first = divider.at(length);
        match self {
            Self::BeforeDivider => (0, first),
            // A one pixel area can't be divided; both sides cover it.
            Self::AfterDivider if first >= length => (0, length),
            Self::AfterDivider => (first, length - first),
            Self::Full => (0, length),
        }
    }
}

impl Snap {
    /// Half or quarter of the supplied work area divided in the middle, with odd pixels assigned to
    /// the right and bottom. Halves split a landscape area into left and right and a portrait one
    /// (taller than wide) into top and bottom.
    pub fn geometry(self, area: Rect) -> Rect {
        self.divided(area, Split::default())
    }
    pub(crate) fn divided(self, area: Rect, split: Split) -> Rect {
        let (horizontal, vertical) = self.spans(area);
        let (dx, width) = horizontal.resolve(split.x, area.width());
        let (dy, height) = vertical.resolve(split.y, area.height());
        Rect::new(
            i32::try_from(i64::from(area.x()) + i64::from(dx)).expect("inside valid area"),
            i32::try_from(i64::from(area.y()) + i64::from(dy)).expect("inside valid area"),
            width,
            height,
        )
        .expect("subrectangle of valid area")
    }
    fn spans(self, area: Rect) -> (Span, Span) {
        use Span::{AfterDivider, BeforeDivider, Full};
        let portrait = area.height() > area.width();
        match self {
            Self::Left if portrait => (Full, BeforeDivider),
            Self::Right if portrait => (Full, AfterDivider),
            Self::Left => (BeforeDivider, Full),
            Self::Right => (AfterDivider, Full),
            Self::TopLeft => (BeforeDivider, BeforeDivider),
            Self::TopRight => (AfterDivider, BeforeDivider),
            Self::BottomLeft => (BeforeDivider, AfterDivider),
            Self::BottomRight => (AfterDivider, AfterDivider),
        }
    }
    /// The left, right, top and bottom sides that lie on a divider.
    fn divider_sides(self, area: Rect) -> [bool; 4] {
        let (horizontal, vertical) = self.spans(area);
        [
            horizontal == Span::AfterDivider,
            horizontal == Span::BeforeDivider,
            vertical == Span::AfterDivider,
            vertical == Span::BeforeDivider,
        ]
    }
}

/// Where a dragged tile lands when it is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileDrop {
    /// Output the tile moves to.
    pub output: OutputId,
    /// Half or quarter the tile takes.
    pub snap: Snap,
    /// Geometry the tile takes.
    pub geometry: Rect,
    /// The window there, which takes the dragged window's tile in exchange.
    pub occupant: Option<WindowId>,
}

/// The tile a window has, including one it returns to from fullscreen.
fn tile(window: &Window) -> Option<Snap> {
    match (window.placement, window.fullscreen_restore) {
        (Placement::Snapped(snap), _) | (Placement::Fullscreen, Placement::Snapped(snap)) => {
            Some(snap)
        }
        _ => None,
    }
}

/// `position` kept between the sizes both sides need. Never moves past `current` to satisfy a
/// side that is already too small, so a divider can't jump when it is grabbed.
fn limited(position: i64, current: u32, length: u32, before: u32, after: u32) -> u32 {
    let lower = before.min(current);
    let upper = length.saturating_sub(after).max(current);
    u32::try_from(position.clamp(i64::from(lower), i64::from(upper))).unwrap_or(current)
}

impl WindowManager {
    fn snapped(&self, id: WindowId) -> Result<(&Window, Snap, Output), PolicyError> {
        let window = self.window(id).ok_or(PolicyError::UnknownWindow)?;
        let Placement::Snapped(snap) = window.placement else {
            return Err(PolicyError::NotTiled);
        };
        let output = self
            .outputs
            .get(&window.output)
            .copied()
            .ok_or(PolicyError::UnknownOutput)?;
        Ok((window, snap, output))
    }
    /// Whether a window, visible or not, has a tile on this workspace of this output.
    fn has_tiles(&self, output: OutputId, workspace: WorkspaceId) -> bool {
        self.windows()
            .any(|w| w.output == output && w.workspace == workspace && tile(w).is_some())
    }
    /// Centres the dividers of a workspace without tiles, before a window is tiled there.
    pub(crate) fn reset_unused_split(&mut self, output: OutputId, workspace: WorkspaceId) {
        if !self.has_tiles(output, workspace) {
            self.splits.remove(&(output, workspace));
        }
    }
    /// The geometry a window tiled to `snap` on `output` gets on the current workspace.
    pub fn tile_geometry(&self, output: OutputId, snap: Snap) -> Option<Rect> {
        let area = self.work_area(output)?;
        let split = if self.has_tiles(output, self.workspace()) {
            split_of(&self.splits, output, self.workspace())
        } else {
            Split::default()
        };
        Some(snap.divided(area, split))
    }
    /// Visible tiled windows that share dividers with the tiled window `id`, itself included.
    /// Empty when `id` isn't tiled.
    pub fn tile_group(&self, id: WindowId) -> Vec<WindowId> {
        let Ok((window, ..)) = self.snapped(id) else {
            return Vec::new();
        };
        let output = window.output;
        self.visible_tiles(output).map(|(w, _)| w.id).collect()
    }
    fn visible_tiles(&self, output: OutputId) -> impl DoubleEndedIterator<Item = (&Window, Snap)> {
        self.windows().filter_map(move |w| match w.placement {
            Placement::Snapped(snap) if w.output == output && self.is_visible(w.id) => {
                Some((w, snap))
            }
            _ => None,
        })
    }
    /// The part of `edge` that an interactive resize of `id` can move: all of it for a floating
    /// window, the sides on a divider for a tiled one, and nothing otherwise.
    pub fn resizable_edge(&self, id: WindowId, edge: ResizeEdge) -> Option<ResizeEdge> {
        if self.window(id)?.placement == Placement::Floating {
            return Some(edge);
        }
        let (_, snap, output) = self.snapped(id).ok()?;
        let mut sides = edge.sides();
        for (side, divider) in sides.iter_mut().zip(snap.divider_sides(output.work_area)) {
            *side &= divider;
        }
        ResizeEdge::from_sides(sides)
    }
    /// The side or corner of a tiled window that lies on dividers.
    pub fn divider_edge(&self, id: WindowId) -> Option<ResizeEdge> {
        let (_, snap, output) = self.snapped(id).ok()?;
        ResizeEdge::from_sides(snap.divider_sides(output.work_area))
    }
    /// Moves the dividers under `edge` of a tiled window to where `geometry` puts that edge, which
    /// resizes every tile beside them and keeps all of them tiled. Dividers stop where a visible
    /// tile would get smaller than its client's minimum size; maximum sizes don't apply to tiles.
    /// Returns whether anything moved.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`], [`PolicyError::UnknownOutput`], or
    /// [`PolicyError::NotTiled`] when the window isn't snapped.
    pub fn resize_tile(
        &mut self,
        id: WindowId,
        geometry: Rect,
        edge: ResizeEdge,
    ) -> Result<bool, PolicyError> {
        let (window, snap, output) = self.snapped(id)?;
        let (output_id, workspace) = (window.output, window.workspace);
        let area = output.work_area;
        let old = split_of(&self.splits, output_id, workspace);
        let dividers = snap.divider_sides(area);
        let grabbed = edge.sides();
        let [left, right, top, bottom]: [bool; 4] =
            std::array::from_fn(|side| dividers[side] && grabbed[side]);

        // The least size needed before and after each divider.
        let floor = |length: u32| MIN_TILE.min(length / 4).max(1);
        let mut x_needs = [floor(area.width()); 2];
        let mut y_needs = [floor(area.height()); 2];
        for (tile, snap) in self.visible_tiles(output_id) {
            let (horizontal, vertical) = snap.spans(area);
            let (width, height) = tile.size_constraints.minimum();
            for (span, needs, least) in [
                (horizontal, &mut x_needs, width),
                (vertical, &mut y_needs, height),
            ] {
                match span {
                    Span::BeforeDivider => needs[0] = needs[0].max(least),
                    Span::AfterDivider => needs[1] = needs[1].max(least),
                    Span::Full => {}
                }
            }
        }

        let mut split = old;
        if left || right {
            let start = i64::from(geometry.x()) - i64::from(area.x());
            let position = start
                + if right {
                    i64::from(geometry.width())
                } else {
                    0
                };
            let length = area.width();
            split.x = Divider {
                position: limited(position, old.x.at(length), length, x_needs[0], x_needs[1]),
                length,
            };
        }
        if top || bottom {
            let start = i64::from(geometry.y()) - i64::from(area.y());
            let position = start
                + if bottom {
                    i64::from(geometry.height())
                } else {
                    0
                };
            let length = area.height();
            split.y = Divider {
                position: limited(position, old.y.at(length), length, y_needs[0], y_needs[1]),
                length,
            };
        }
        if split.x.at(area.width()) == old.x.at(area.width())
            && split.y.at(area.height()) == old.y.at(area.height())
        {
            return Ok(false);
        }
        self.splits.insert((output_id, workspace), split);
        for slot in &mut self.slots {
            if let Some(window) = &mut slot.window
                && window.output == output_id
                && window.workspace == workspace
                && matches!(window.placement, Placement::Snapped(_))
            {
                Self::apply_placement(window, output, split);
            }
        }
        Ok(true)
    }
    /// Every place on `output` that the tiled window `id` can move to, besides its own: the tiles
    /// of other visible windows, topmost first, then the free halves and quarters. A half takes a
    /// free quarter only when its half isn't free, and a quarter never takes a half.
    /// Empty when `id` isn't tiled.
    pub fn tile_drops(&self, id: WindowId, output: OutputId) -> Vec<TileDrop> {
        let Ok((window, own, _)) = self.snapped(id) else {
            return Vec::new();
        };
        let is_own = |snap| window.output == output && snap == own;
        let mut drops: Vec<_> = self
            .visible_tiles(output)
            .rev()
            .filter(|(w, snap)| w.id != id && !is_own(*snap))
            .map(|(w, snap)| TileDrop {
                output,
                snap,
                geometry: w.geometry,
                occupant: Some(w.id),
            })
            .collect();
        let halves = [Snap::Left, Snap::Right];
        let quarters = [
            Snap::TopLeft,
            Snap::TopRight,
            Snap::BottomLeft,
            Snap::BottomRight,
        ];
        let is_half = halves.contains(&own);
        // The window's own place counts as taken, so that its quarters aren't offered.
        let mut taken: Vec<_> = drops.iter().map(|drop| drop.geometry).collect();
        if window.output == output {
            taken.push(window.geometry);
        }
        for snap in halves.into_iter().filter(|_| is_half).chain(quarters) {
            let Some(geometry) = self.tile_geometry(output, snap) else {
                continue;
            };
            if taken.iter().any(|rect| rect.overlaps_by(geometry, 1)) {
                continue;
            }
            taken.push(geometry);
            drops.push(TileDrop {
                output,
                snap,
                geometry,
                occupant: None,
            });
        }
        drops
    }
    /// Moves the tiled window `id` to `drop`, exchanging tiles with the occupant if there is one.
    /// Both stay tiled and keep their floating geometry, focus and stacking.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`], [`PolicyError::UnknownOutput`], or
    /// [`PolicyError::NotTiled`] when either window isn't snapped. Nothing changes then.
    pub fn drop_tile(&mut self, id: WindowId, drop: TileDrop) -> Result<(), PolicyError> {
        let (window, snap, _) = self.snapped(id)?;
        let (output, workspace) = (window.output, window.workspace);
        self.work_area(drop.output)
            .ok_or(PolicyError::UnknownOutput)?;
        let (target_output, target_snap) = match drop.occupant {
            Some(occupant) => {
                let (window, target, _) = self.snapped(occupant)?;
                let target_output = window.output;
                self.assign_tile(occupant, output, snap)?;
                (target_output, target)
            }
            None => (drop.output, drop.snap),
        };
        self.reset_unused_split(target_output, workspace);
        self.assign_tile(id, target_output, target_snap)
    }
    fn assign_tile(
        &mut self,
        id: WindowId,
        output_id: OutputId,
        snap: Snap,
    ) -> Result<(), PolicyError> {
        self.relocate(id, output_id)?;
        let output = *self
            .outputs
            .get(&output_id)
            .ok_or(PolicyError::UnknownOutput)?;
        let workspace = self.window(id).ok_or(PolicyError::UnknownWindow)?.workspace;
        let split = split_of(&self.splits, output_id, workspace);
        let window = self.window_mut(id)?;
        window.placement = Placement::Snapped(snap);
        Self::apply_placement(window, output, split);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SizeConstraints;

    const OUTPUT: OutputId = OutputId(1);
    const OTHER: OutputId = OutputId(2);

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect::new(x, y, w, h).unwrap()
    }
    fn desktop() -> WindowManager {
        let mut m = WindowManager::new(8);
        m.add_output(OUTPUT, rect(0, 0, 1001, 800)).unwrap();
        m
    }
    fn tiled(m: &mut WindowManager, snap: Snap) -> WindowId {
        let id = m
            .create_window(OUTPUT, WorkspaceId(0), rect(10, 20, 300, 200))
            .unwrap();
        m.snap(id, snap).unwrap();
        id
    }
    fn geometry(m: &WindowManager, id: WindowId) -> Rect {
        m.window(id).unwrap().geometry()
    }
    fn placement(m: &WindowManager, id: WindowId) -> Placement {
        m.window(id).unwrap().placement()
    }

    #[test]
    fn moving_a_divider_resizes_every_tile_beside_it_and_keeps_them_tiled() {
        let mut m = desktop();
        let left = tiled(&mut m, Snap::Left);
        let top = tiled(&mut m, Snap::TopRight);
        let bottom = tiled(&mut m, Snap::BottomRight);
        assert!(
            m.resize_tile(left, rect(0, 0, 613, 800), ResizeEdge::Right)
                .unwrap()
        );
        assert_eq!(geometry(&m, left), rect(0, 0, 613, 800));
        assert_eq!(geometry(&m, top), rect(613, 0, 388, 400));
        assert_eq!(geometry(&m, bottom), rect(613, 400, 388, 400));
        // A corner between tiles moves both dividers.
        assert!(
            m.resize_tile(bottom, rect(500, 300, 501, 500), ResizeEdge::TopLeft)
                .unwrap()
        );
        assert_eq!(geometry(&m, left), rect(0, 0, 500, 800));
        assert_eq!(geometry(&m, top), rect(500, 0, 501, 300));
        assert_eq!(geometry(&m, bottom), rect(500, 300, 501, 500));
        assert!(
            !m.resize_tile(bottom, rect(500, 300, 501, 500), ResizeEdge::TopLeft)
                .unwrap()
        );
        assert_eq!(placement(&m, left), Placement::Snapped(Snap::Left));
        // Another workspace has its own dividers.
        m.switch_workspace(WorkspaceId(1));
        assert_eq!(
            m.tile_geometry(OUTPUT, Snap::Left),
            Some(rect(0, 0, 500, 800))
        );
        m.restore(left).unwrap();
        assert_eq!(geometry(&m, left), rect(10, 20, 300, 200));
        assert_eq!(
            m.resize_tile(left, rect(0, 0, 9, 9), ResizeEdge::Right),
            Err(PolicyError::NotTiled)
        );
    }

    #[test]
    fn dividers_respect_minimum_sizes_without_jumping() {
        let mut m = desktop();
        let left = tiled(&mut m, Snap::Left);
        let right = tiled(&mut m, Snap::Right);
        let least = |width| SizeConstraints::new(width, 1, None, None).unwrap();
        m.set_size_constraints(right, least(400)).unwrap();
        m.resize_tile(left, rect(0, 0, 990, 800), ResizeEdge::Right)
            .unwrap();
        assert_eq!(geometry(&m, right), rect(601, 0, 400, 800));
        m.resize_tile(right, rect(1, 0, 1000, 800), ResizeEdge::Left)
            .unwrap();
        assert_eq!(geometry(&m, left).width(), MIN_TILE);
        // Neither window fits: the divider stays where it is.
        m.set_size_constraints(left, least(900)).unwrap();
        m.set_size_constraints(right, least(990)).unwrap();
        for width in [1, 500, 1001] {
            assert!(
                !m.resize_tile(left, rect(0, 0, width, 800), ResizeEdge::Right)
                    .unwrap()
            );
        }
    }

    #[test]
    fn only_sides_on_a_divider_resize() {
        let mut m = desktop();
        let left = tiled(&mut m, Snap::Left);
        let corner = tiled(&mut m, Snap::TopRight);
        assert_eq!(m.divider_edge(left), Some(ResizeEdge::Right));
        assert_eq!(m.divider_edge(corner), Some(ResizeEdge::BottomLeft));
        for (id, edge, expected) in [
            (left, ResizeEdge::Left, None),
            (left, ResizeEdge::TopRight, Some(ResizeEdge::Right)),
            (corner, ResizeEdge::TopRight, None),
            (corner, ResizeEdge::TopLeft, Some(ResizeEdge::Left)),
            (corner, ResizeEdge::BottomLeft, Some(ResizeEdge::BottomLeft)),
        ] {
            assert_eq!(m.resizable_edge(id, edge), expected, "{edge:?}");
        }
        m.maximize(left).unwrap();
        assert_eq!(m.resizable_edge(left, ResizeEdge::Right), None);
        m.restore(left).unwrap();
        assert_eq!(
            m.resizable_edge(left, ResizeEdge::Top),
            Some(ResizeEdge::Top)
        );
        // A portrait work area stacks its halves.
        m.snap(left, Snap::Left).unwrap();
        m.add_output(OUTPUT, rect(0, 0, 600, 1000)).unwrap();
        assert_eq!(m.divider_edge(left), Some(ResizeEdge::Bottom));
        m.resize_tile(left, rect(0, 0, 600, 700), ResizeEdge::Bottom)
            .unwrap();
        assert_eq!(geometry(&m, left), rect(0, 0, 600, 700));
    }

    #[test]
    fn dividers_survive_work_area_changes_and_center_without_tiles() {
        let mut m = desktop();
        let id = tiled(&mut m, Snap::Left);
        m.resize_tile(id, rect(0, 0, 613, 800), ResizeEdge::Right)
            .unwrap();
        m.add_output(OUTPUT, rect(0, 0, 500, 300)).unwrap();
        m.add_output(OUTPUT, rect(0, 0, 1001, 800)).unwrap();
        assert_eq!(geometry(&m, id), rect(0, 0, 613, 800));
        m.set_fullscreen(id, true).unwrap();
        m.set_fullscreen(id, false).unwrap();
        assert_eq!(geometry(&m, id), rect(0, 0, 613, 800));
        m.restore(id).unwrap();
        assert_eq!(
            m.tile_geometry(OUTPUT, Snap::Left),
            Some(rect(0, 0, 500, 800))
        );
        m.snap(id, Snap::Left).unwrap();
        assert_eq!(geometry(&m, id), rect(0, 0, 500, 800));
    }

    fn drop_at(m: &WindowManager, id: WindowId, output: OutputId, x: f64, y: f64) -> TileDrop {
        m.tile_drops(id, output)
            .into_iter()
            .find(|drop| drop.geometry.contains(x, y))
            .unwrap()
    }

    #[test]
    fn dropping_a_tile_on_another_swaps_them() {
        let mut m = desktop();
        let left = tiled(&mut m, Snap::Left);
        let top = tiled(&mut m, Snap::TopRight);
        m.resize_tile(left, rect(0, 0, 600, 800), ResizeEdge::Right)
            .unwrap();
        let drop = drop_at(&m, left, OUTPUT, 700.0, 100.0);
        assert_eq!(drop.occupant, Some(top));
        let (left_was, top_was) = (geometry(&m, left), geometry(&m, top));
        assert_eq!(drop.geometry, top_was);
        m.drop_tile(left, drop).unwrap();
        assert_eq!(geometry(&m, left), top_was);
        assert_eq!(geometry(&m, top), left_was);
        assert_eq!(placement(&m, left), Placement::Snapped(Snap::TopRight));
        assert_eq!(placement(&m, top), Placement::Snapped(Snap::Left));
        assert_eq!(m.focused(), Some(top));
        m.restore(left).unwrap();
        assert_eq!(geometry(&m, left), rect(10, 20, 300, 200));
        let untiled = TileDrop {
            occupant: Some(left),
            ..drop
        };
        assert_eq!(m.drop_tile(top, untiled), Err(PolicyError::NotTiled));
        assert_eq!(
            geometry(&m, top),
            left_was,
            "a rejected drop changes nothing"
        );
    }

    #[test]
    fn dropping_a_tile_on_free_space_moves_it() {
        let mut m = desktop();
        let id = tiled(&mut m, Snap::Left);
        let drop = drop_at(&m, id, OUTPUT, 900.0, 700.0);
        assert_eq!((drop.snap, drop.occupant), (Snap::Right, None));
        // With a quarter of that half taken, the other quarter is free.
        let other = tiled(&mut m, Snap::TopRight);
        let drop = drop_at(&m, id, OUTPUT, 900.0, 700.0);
        assert_eq!((drop.snap, drop.occupant), (Snap::BottomRight, None));
        m.drop_tile(id, drop).unwrap();
        assert_eq!(geometry(&m, id), drop.geometry);
        let drop = drop_at(&m, other, OUTPUT, 10.0, 700.0);
        assert_eq!(drop.snap, Snap::BottomLeft, "a quarter stays a quarter");
        // A minimized window doesn't hold its tile.
        m.minimize(other).unwrap();
        assert_eq!(drop_at(&m, id, OUTPUT, 900.0, 10.0).occupant, None);
    }

    #[test]
    fn tiles_swap_across_outputs_and_carry_their_floating_geometry() {
        let mut m = desktop();
        m.add_output(OTHER, rect(1001, 0, 800, 600)).unwrap();
        let left = tiled(&mut m, Snap::Left);
        let there = drop_at(&m, left, OTHER, 1100.0, 100.0);
        assert_eq!((there.snap, there.occupant), (Snap::Left, None));
        m.drop_tile(left, there).unwrap();
        assert_eq!(geometry(&m, left), rect(1001, 0, 400, 600));
        let right = tiled(&mut m, Snap::Right);
        let drop = drop_at(&m, right, OTHER, 1100.0, 100.0);
        m.drop_tile(right, drop).unwrap();
        assert_eq!(m.window(right).unwrap().output(), OTHER);
        assert_eq!(m.window(left).unwrap().output(), OUTPUT);
        assert_eq!(geometry(&m, left), rect(500, 0, 501, 800));
        assert_eq!(
            m.window(right).unwrap().restore_geometry(),
            rect(1011, 20, 300, 200)
        );
        m.remove_output(OTHER).unwrap();
        assert_eq!(geometry(&m, right), rect(0, 0, 500, 800));
    }
}
