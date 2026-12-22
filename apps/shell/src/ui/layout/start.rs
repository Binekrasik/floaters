//! The Start panel and its tiles.
use super::OUTPUT_MARGIN;
use crate::model::preferences::TileSize;
use thornyui::{Direction, Rect};

const START_WIDTH_PREFERRED: u32 = 720;
const START_HEIGHT_PREFERRED: u32 = 560;
const PANEL_PADDING: u32 = 20;
const PANEL_PADDING_COMPACT: u32 = 12;
const APPS_WIDTH: u32 = 240;
const COLUMN_GAP: u32 = 16;
pub(crate) const TILE_UNIT: u32 = 64;
pub(crate) const TILE_GAP: u32 = 8;
const NARROW_WIDTH: u32 = 720;
const COMPACT_WIDTH: u32 = 360;

/// Which half of a narrow Start's single column shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StartTab {
    #[default]
    Apps,
    Pinned,
}

/// Start geometry on one output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StartLayout {
    /// Output-local panel rectangle, clamped to the work area.
    pub(crate) panel: Rect,
    pub(crate) narrow: bool,
    pub(crate) search: Rect,
    /// The narrow layout's Apps and Pinned tabs, panel-local.
    pub(crate) tabs: Option<(Rect, Rect)>,
    /// Application list column, panel-local; empty in the narrow layout's Pinned tab.
    pub(crate) apps: Rect,
    /// Tile column, panel-local; empty in the narrow layout's Apps tab.
    pub(crate) tiles: Rect,
}

/// Per-theme sizes Start's layout needs, so large text keeps its controls from clipping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StartMetrics {
    pub(crate) direction: Direction,
    pub(crate) search_height: u32,
    pub(crate) tab_height: u32,
}

impl Default for StartMetrics {
    fn default() -> Self {
        Self {
            direction: Direction::LeftToRight,
            search_height: 40,
            tab_height: 36,
        }
    }
}

/// `work_area` less the output margin, which yields on tiny outputs so the result stays inside it.
pub(super) fn inset_work_area(work_area: Rect) -> Rect {
    let margin_x = OUTPUT_MARGIN.min(work_area.width.saturating_sub(1) / 2);
    let margin_y = OUTPUT_MARGIN.min(work_area.height.saturating_sub(1) / 2);
    Rect::new(
        work_area.x + margin_x,
        work_area.y + margin_y,
        work_area.width.saturating_sub(margin_x * 2),
        work_area.height.saturating_sub(margin_y * 2),
    )
}

/// Computes Start's geometry inside the output-local `work_area`.
///
/// A right-to-left language anchors the panel to the right and swaps its columns.
pub(crate) fn start_layout(
    work_area: Rect,
    tab: StartTab,
    search_mode: bool,
    metrics: StartMetrics,
) -> StartLayout {
    let bounds = inset_work_area(work_area);
    let width = START_WIDTH_PREFERRED.min(bounds.width);
    let height = START_HEIGHT_PREFERRED.min(bounds.height);
    let x = match metrics.direction {
        Direction::LeftToRight => bounds.x,
        Direction::RightToLeft => bounds.right() - width,
    };
    let panel = Rect::new(x, bounds.bottom() - height, width, height);
    let padding = if width < COMPACT_WIDTH {
        PANEL_PADDING_COMPACT
    } else {
        PANEL_PADDING
    };
    let padding_x = padding.min(width / 2);
    let padding_y = padding.min(height / 2);
    let inner_width = width.saturating_sub(padding_x * 2);
    let inner = Rect::new(0, 0, width, height);
    let search = Rect::new(
        padding_x,
        padding_y,
        inner_width,
        metrics
            .search_height
            .min(height.saturating_sub(padding_y * 2)),
    );
    let mut body_top = search.bottom() + TILE_GAP;
    let narrow = width < NARROW_WIDTH;
    let tabs = (narrow && !search_mode).then(|| {
        let half = inner_width / 2;
        let tab_height = metrics.tab_height;
        let tabs = (
            Rect::new(padding_x, body_top, half, tab_height),
            Rect::new(
                padding_x + half,
                body_top,
                inner_width.saturating_sub(half),
                tab_height,
            ),
        );
        body_top = body_top.saturating_add(tab_height + TILE_GAP);
        tabs
    });
    let body_height = height.saturating_sub(body_top + padding_y);
    let (apps, tiles) = if search_mode {
        (
            Rect::new(padding_x, body_top, inner_width, body_height),
            Rect::default(),
        )
    } else if narrow {
        match tab {
            StartTab::Apps => (
                Rect::new(padding_x, body_top, inner_width, body_height),
                Rect::default(),
            ),
            StartTab::Pinned => (
                Rect::default(),
                Rect::new(padding_x, body_top, inner_width, body_height),
            ),
        }
    } else {
        let tiles_x = padding_x + APPS_WIDTH + COLUMN_GAP;
        (
            Rect::new(padding_x, body_top, APPS_WIDTH, body_height),
            Rect::new(
                tiles_x,
                body_top,
                inner_width.saturating_sub(APPS_WIDTH + COLUMN_GAP),
                body_height,
            ),
        )
    };
    let place = |rect: Rect| {
        let rect = rect.clamped_to(inner);
        match metrics.direction {
            Direction::LeftToRight => rect,
            Direction::RightToLeft => rect.mirrored(width),
        }
    };
    StartLayout {
        panel,
        narrow,
        search: search.clamped_to(inner),
        tabs: tabs.map(|(first, second)| (place(first), place(second))),
        apps: place(apps),
        tiles: place(tiles),
    }
}

/// The columns available for tiles in `width` pixels, at least one.
pub(crate) fn tile_columns(width: u32) -> u32 {
    ((width + TILE_GAP) / (TILE_UNIT + TILE_GAP)).max(1)
}

/// The grid cells a tile spans in `columns`, constrained so a wide tile fits.
fn tile_cells(size: TileSize, columns: u32) -> (u32, u32) {
    let (width, height) = match size {
        TileSize::Small => (1, 1),
        TileSize::Medium => (2, 2),
        TileSize::Wide => (4, 2),
    };
    let width = width.min(columns).max(1);
    (width, if width == 1 { 1 } else { height })
}

/// One placed tile's cell span, panel-local top-left is the caller's group origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TilePlacement {
    pub(crate) column: u32,
    pub(crate) row: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl TilePlacement {
    /// Pixel rectangle relative to the group's content origin.
    pub(crate) fn rect(self) -> Rect {
        Rect::new(
            self.column * (TILE_UNIT + TILE_GAP),
            self.row * (TILE_UNIT + TILE_GAP),
            self.width * TILE_UNIT + (self.width - 1) * TILE_GAP,
            self.height * TILE_UNIT + (self.height - 1) * TILE_GAP,
        )
    }
}

/// First-fit placement of `tiles` on a grid `columns` cells wide. Returns one placement per tile.
pub(crate) fn flow_tiles(tiles: &[TileSize], columns: u32) -> Vec<TilePlacement> {
    let columns = columns.max(1);
    let columns_usize = usize::try_from(columns).unwrap_or(1).max(1);
    let mut occupied: Vec<bool> = Vec::new();
    let mut placements = Vec::with_capacity(tiles.len());
    for tile in tiles {
        let (width, height) = tile_cells(*tile, columns);
        let (w, h) = (
            usize::try_from(width).unwrap_or(1),
            usize::try_from(height).unwrap_or(1),
        );
        let mut row = 0_usize;
        'search: loop {
            for column in 0..=(columns_usize - w) {
                let rows_needed = (row + h) * columns_usize;
                if occupied.len() < rows_needed {
                    occupied.resize(rows_needed, false);
                }
                let free = (0..h)
                    .all(|dy| (0..w).all(|dx| !occupied[(row + dy) * columns_usize + column + dx]));
                if free {
                    for dy in 0..h {
                        for dx in 0..w {
                            occupied[(row + dy) * columns_usize + column + dx] = true;
                        }
                    }
                    placements.push(TilePlacement {
                        column: u32::try_from(column).unwrap_or(0),
                        row: u32::try_from(row).unwrap_or(0),
                        width,
                        height,
                    });
                    break 'search;
                }
            }
            row += 1;
        }
    }
    placements
}

/// Grid rows used by `placements`.
pub(crate) fn rows_used(placements: &[TilePlacement]) -> u32 {
    placements
        .iter()
        .map(|placement| placement.row + placement.height)
        .max()
        .unwrap_or(0)
}
