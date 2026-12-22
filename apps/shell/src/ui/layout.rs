//! Layout shared by rendering, input and the published minimize targets.
//!
//! Every rectangle comes from one deterministic function, so what `ThornyUI` draws, what the
//! pointer hits and what the compositor animates toward cannot disagree. All values are logical
//! pixels and pure functions of the sizes passed in.
use crate::model::preferences::TileSize;
use floaters_ipc::{TaskbarButton, TaskbarLayout};
use thornyui::{Direction, Rect};

pub(crate) const BAR_HEIGHT: u32 = 44;
pub(crate) const COMPACT_BAR_HEIGHT: u32 = 32;
const CLOCK_WIDTH: u32 = 88;
const DESKTOP_WIDTH: u32 = 8;
/// Height of the running indicator under an application button.
pub(crate) const PILL_HEIGHT: u32 = 2;
/// Space between the running indicator and the dot that marks more windows.
pub(crate) const MULTI_GAP: u32 = 3;

/// Visual density of the taskbar, derived from its configured height.
///
/// Both densities space the bar with one length, [`BarDensity::gap`]: between the bar's edges
/// and its tiles, between neighbouring tiles, and from the screen edge to Start. Groups of
/// controls, such as Search and the application buttons when they crowd together, sit two gaps
/// apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BarDensity {
    #[default]
    Regular,
    Compact,
}

impl BarDensity {
    pub(crate) const fn height(self) -> u32 {
        match self {
            Self::Regular => BAR_HEIGHT,
            Self::Compact => COMPACT_BAR_HEIGHT,
        }
    }

    /// The bar's one spacing length.
    pub(crate) const fn gap(self) -> u32 {
        match self {
            Self::Regular => 4,
            Self::Compact => 2,
        }
    }

    /// The side of a button's square highlight tile.
    pub(crate) const fn tile(self) -> u32 {
        self.height() - self.gap() * 2
    }

    /// The width of a button's slot: its tile and one gap, half on each side.
    pub(crate) const fn button_width(self) -> u32 {
        self.tile() + self.gap()
    }

    pub(crate) const fn app_icon(self) -> u32 {
        match self {
            Self::Regular => 24,
            Self::Compact => 18,
        }
    }

    /// The size the Start mark is drawn at. Other marks scale from it to look the same size.
    pub(crate) const fn chrome_mark(self) -> u32 {
        match self {
            Self::Regular => 19,
            Self::Compact => 16,
        }
    }

    pub(crate) const fn tile_radius(self) -> f32 {
        match self {
            Self::Regular => 5.0,
            Self::Compact => 4.0,
        }
    }

    pub(crate) const fn pill_active_width(self) -> u32 {
        match self {
            Self::Regular => 12,
            Self::Compact => 8,
        }
    }

    pub(crate) const fn pill_inactive_width(self) -> u32 {
        match self {
            Self::Regular => 6,
            Self::Compact => 4,
        }
    }

    pub(crate) const fn multi_mark(self) -> u32 {
        match self {
            Self::Regular => 3,
            Self::Compact => 2,
        }
    }

    pub(crate) const fn divider_height(self) -> u32 {
        match self {
            Self::Regular => 16,
            Self::Compact => 12,
        }
    }

    /// The width of a notification-area icon's slot, and of the drawer's chevron.
    pub(crate) const fn tray_slot(self) -> u32 {
        match self {
            Self::Regular => 28,
            Self::Compact => 24,
        }
    }

    pub(crate) const fn from_height(height: u32) -> Option<Self> {
        match height {
            BAR_HEIGHT => Some(Self::Regular),
            COMPACT_BAR_HEIGHT => Some(Self::Compact),
            _ => None,
        }
    }
}
/// Side of a notification-area icon, in logical pixels.
pub(crate) const TRAY_ICON: u32 = 16;
/// Below these widths the clock, then Search, then Start give up their space to applications.
const CLOCK_MINIMUM_WIDTH: u32 = 360;
const SEARCH_MINIMUM_WIDTH: u32 = 200;
const START_MINIMUM_WIDTH: u32 = 100;

/// One visible application button; `group` indexes the caller's group list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AppSlot {
    pub(crate) group: usize,
    pub(crate) rect: Rect,
}

/// The whole taskbar's geometry for one panel width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BarLayout {
    pub(crate) start: Option<Rect>,
    pub(crate) search: Option<Rect>,
    pub(crate) apps: Vec<AppSlot>,
    pub(crate) overflow: Option<Rect>,
    /// Groups reachable only through `overflow`, in order.
    pub(crate) overflowed: Vec<usize>,
    pub(crate) clock: Option<Rect>,
    pub(crate) desktop: Option<Rect>,
    /// The tray icons pinned to the taskbar that fit, in pin order. Pinned icons past these
    /// show in the drawer.
    pub(crate) tray: Vec<Rect>,
    /// The chevron that opens the tray drawer, when the drawer holds icons.
    pub(crate) chevron: Option<Rect>,
    /// The status area between the tray and the clock, when it has something to show.
    pub(crate) status: Option<Rect>,
}

impl BarLayout {
    /// The rectangle a group's windows minimize toward: its button, or the overflow button.
    pub(crate) fn target_of(&self, group: usize) -> Option<Rect> {
        self.apps
            .iter()
            .find(|slot| slot.group == group)
            .map(|slot| slot.rect)
            .or(self.overflow)
    }
}

fn slot(x: u32, width: u32, height: u32) -> Rect {
    Rect::new(x, 0, width, height)
}

/// What a panel's layout depends on besides its width and groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BarOptions {
    pub(crate) direction: Direction,
    /// Width the clock's labels need; the clock never gets less than its default width.
    pub(crate) clock_width: u32,
    pub(crate) density: BarDensity,
    /// Tray icons pinned to the taskbar.
    pub(crate) tray_icons: usize,
    /// Whether tray icons wait in the drawer.
    pub(crate) tray_drawer: bool,
    /// Width the status area's indicators need; zero leaves the area out.
    pub(crate) status_width: u32,
}

impl Default for BarOptions {
    fn default() -> Self {
        Self {
            direction: Direction::LeftToRight,
            clock_width: CLOCK_WIDTH,
            density: BarDensity::Regular,
            tray_icons: 0,
            tray_drawer: false,
            status_width: 0,
        }
    }
}

/// Lays out `group_count` application groups on a panel `width` pixels wide.
///
/// Start and Search sit at the start edge, the clock and Show desktop at the end, with the status
/// area just before the clock and the tray's chevron and pinned icons before that. The
/// application buttons are centred on the bar, moving aside only when they would cover Search or
/// the controls at the end. Groups that do not fit go behind an overflow button, so every group stays reachable.
/// On very narrow panels the clock, then Search, then Start, give up their space first. A
/// right-to-left language mirrors the whole bar, so Show desktop still reaches a screen edge and
/// Start the other.
pub(crate) fn bar_layout(width: u32, group_count: usize, options: BarOptions) -> BarLayout {
    let layout = bar_layout_left_to_right(
        width,
        group_count,
        BarOptions {
            clock_width: options.clock_width.max(CLOCK_WIDTH),
            ..options
        },
    );
    match options.direction {
        Direction::LeftToRight => layout,
        Direction::RightToLeft => mirror_bar(layout, width),
    }
}

fn mirror_bar(layout: BarLayout, width: u32) -> BarLayout {
    let mirror = |rect: Option<Rect>| rect.map(|rect| rect.mirrored(width));
    BarLayout {
        start: mirror(layout.start),
        search: mirror(layout.search),
        apps: layout
            .apps
            .into_iter()
            .map(|slot| AppSlot {
                group: slot.group,
                rect: slot.rect.mirrored(width),
            })
            .collect(),
        overflow: mirror(layout.overflow),
        overflowed: layout.overflowed,
        clock: mirror(layout.clock),
        desktop: mirror(layout.desktop),
        tray: layout
            .tray
            .into_iter()
            .map(|rect| rect.mirrored(width))
            .collect(),
        chevron: mirror(layout.chevron),
        status: mirror(layout.status),
    }
}

/// The status area, the pinned tray icons and the drawer's chevron, from the clock toward the
/// bar's start: all hidden with the clock.
fn end_controls(
    width: u32,
    clock: Option<Rect>,
    options: BarOptions,
) -> (Option<Rect>, Vec<Rect>, Option<Rect>) {
    let BarOptions {
        density,
        tray_icons,
        tray_drawer,
        status_width,
        ..
    } = options;
    let bar_height = density.height();
    // The status area shows with the clock while it takes at most a sixth of the bar.
    let status = clock
        .filter(|_| status_width > 0 && status_width <= width / 6)
        .map(|clock| {
            slot(
                clock.x.saturating_sub(status_width),
                status_width,
                bar_height,
            )
        });
    // The tray shows with the clock, and takes at most a third of what the clock and status
    // area leave.
    let end = status.or(clock);
    let (tray, chevron) = end.map_or((Vec::new(), None), |end| {
        let side = density.tray_slot();
        let budget = end.x / 3;
        let room = usize::try_from((budget / side).saturating_sub(1)).unwrap_or(0);
        let shown = tray_icons.min(room);
        let chevron_shown = tray_drawer || shown < tray_icons;
        let count = u32::try_from(shown).unwrap_or(0) + u32::from(chevron_shown);
        let left = end.x.saturating_sub(count * side);
        let chevron = chevron_shown.then(|| slot(left, side, bar_height));
        let first = left + if chevron_shown { side } else { 0 };
        let tray = (0..u32::try_from(shown).unwrap_or(0))
            .map(|index| slot(first + index * side, side, bar_height))
            .collect();
        (tray, chevron)
    });
    (status, tray, chevron)
}

fn bar_layout_left_to_right(width: u32, group_count: usize, options: BarOptions) -> BarLayout {
    let BarOptions {
        clock_width,
        density,
        ..
    } = options;
    let bar_height = density.height();
    let gap = density.gap();
    let button = density.button_width();
    let desktop =
        (width >= DESKTOP_WIDTH).then(|| slot(width - DESKTOP_WIDTH, DESKTOP_WIDTH, bar_height));
    // Start's tile is one gap from the screen edge, as far as from Search's. A slot puts the
    // smaller half of an odd gap before its tile, so Start's slot starts at the larger half.
    let start_x = gap - gap / 2;
    let start = (width >= START_MINIMUM_WIDTH).then(|| slot(start_x, button, bar_height));
    let search =
        (width >= SEARCH_MINIMUM_WIDTH).then(|| slot(start_x + button, button, bar_height));
    // A wide clock label yields before it can eat the application buttons.
    let clock_width = clock_width
        .min(width.saturating_sub(DESKTOP_WIDTH) / 3)
        .max(CLOCK_WIDTH);
    let clock_shown = width >= CLOCK_MINIMUM_WIDTH.max(clock_width + DESKTOP_WIDTH);
    let clock =
        clock_shown.then(|| slot(width - DESKTOP_WIDTH - clock_width, clock_width, bar_height));
    let apps_left = match (&start, &search) {
        (_, Some(search)) => search.right() + gap,
        (Some(start), None) => start.right() + gap,
        (None, None) => 0,
    };
    let (status, tray, chevron) = end_controls(width, clock, options);
    let tray_left = chevron
        .or_else(|| tray.first().copied())
        .or(status)
        .map(|rect| rect.x);
    let apps_right = match (&clock, tray_left) {
        (_, Some(left)) => left.saturating_sub(gap),
        (Some(clock), None) => clock.x.saturating_sub(gap),
        (None, None) => desktop.map_or(width, |desktop| desktop.x),
    };
    let available = apps_right.saturating_sub(apps_left);
    let capacity = usize::try_from(available / button).unwrap_or(0);
    let overflowing = group_count > capacity;
    let visible = if overflowing {
        capacity.saturating_sub(1)
    } else {
        group_count
    };
    let buttons_width = u32::try_from(visible).expect("visible groups fit the bar") * button;
    let overflow_width = if overflowing {
        button.min(available - buttons_width)
    } else {
        0
    };
    let block = buttons_width + overflow_width;
    // Centred on the whole bar, then pushed clear of Search and the clock.
    let first = (width.saturating_sub(block) / 2)
        .min(apps_right - block)
        .max(apps_left);
    let apps = (0..visible)
        .map(|group| AppSlot {
            group,
            rect: slot(
                first + u32::try_from(group).expect("visible groups fit the bar") * button,
                button,
                bar_height,
            ),
        })
        .collect();
    let overflow =
        (overflow_width > 0).then(|| slot(first + buttons_width, overflow_width, bar_height));
    let overflowed = if overflowing {
        (visible..group_count).collect()
    } else {
        Vec::new()
    };
    BarLayout {
        start,
        search,
        apps,
        overflow,
        overflowed,
        clock,
        desktop,
        tray,
        chevron,
        status,
    }
}

/// The minimize targets for `groups`' windows under `layout`.
///
/// `windows_of` returns one group's window IDs. Windows in a visible group share its button;
/// overflowed windows share the overflow button.
pub(crate) fn published_layout(
    layout: &BarLayout,
    workspace: u8,
    group_count: usize,
    windows_of: impl Fn(usize) -> Vec<u64>,
) -> TaskbarLayout {
    let mut buttons = Vec::new();
    for group in 0..group_count {
        let Some(rect) = layout.target_of(group) else {
            continue;
        };
        for window in windows_of(group) {
            if buttons.len() >= 512 {
                break;
            }
            buttons.push(TaskbarButton {
                window,
                geometry: [rect.x, rect.y, rect.width, rect.height],
            });
        }
    }
    TaskbarLayout { workspace, buttons }
}

/// Whole logical pixels of a non-negative floating-point length.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "viewport lengths are non-negative and bounded by the output size; `as` saturates"
)]
pub(crate) fn whole_pixels(length: f32) -> u32 {
    length.max(0.0).round() as u32
}

// ---------------------------------------------------------------------------- Start panel --

const START_WIDTH_PREFERRED: u32 = 720;
const START_HEIGHT_PREFERRED: u32 = 560;
const OUTPUT_MARGIN: u32 = 8;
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
fn inset_work_area(work_area: Rect) -> Rect {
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

// --------------------------------------------------------------------------------- popups --

/// A panel of `width` by `height` clamped into the inset work area, aiming for `(x, y)`.
fn clamped_panel(work_area: Rect, x: u32, y: u32, width: u32, height: u32) -> Rect {
    let bounds = inset_work_area(work_area);
    let width = width.min(bounds.width);
    let height = height.min(bounds.height);
    Rect::new(
        x.clamp(bounds.x, bounds.right() - width),
        y.clamp(bounds.y, bounds.bottom() - height),
        width,
        height,
    )
}

/// A menu's position above a taskbar `anchor_x`, clamped inside the work area on both axes.
///
/// `width` and `height` are the panel size; returns the output-local panel rectangle.
pub(crate) fn menu_above(work_area: Rect, anchor_x: u32, width: u32, height: u32) -> Rect {
    clamped_panel(work_area, anchor_x, u32::MAX, width, height)
}

/// A menu's position above a floating panel whose top edge is at `above_y`, staying clear of it.
///
/// Leaves [`OUTPUT_MARGIN`] between the menu's bottom and `above_y`, clamping height into the
/// space above `above_y` when that fits so the menu scrolls instead of covering the panel beneath.
pub(crate) fn menu_above_y(
    work_area: Rect,
    anchor_x: u32,
    above_y: u32,
    width: u32,
    height: u32,
) -> Rect {
    let bounds = inset_work_area(work_area);
    let max_bottom = above_y.saturating_sub(OUTPUT_MARGIN);
    if max_bottom <= bounds.y {
        return clamped_panel(work_area, anchor_x, bounds.y, width, height);
    }
    let width = width.min(bounds.width);
    let available = max_bottom.min(bounds.bottom()).saturating_sub(bounds.y);
    let height = height.min(available).max(1);
    Rect::new(
        anchor_x.clamp(bounds.x, bounds.right() - width),
        max_bottom.min(bounds.bottom()).saturating_sub(height),
        width,
        height,
    )
}

/// A menu's position at a point, clamped inside the work area on both axes.
pub(crate) fn menu_at(work_area: Rect, x: u32, y: u32, width: u32, height: u32) -> Rect {
    clamped_panel(work_area, x, y, width, height)
}

/// Where a panel of `width` goes above a taskbar control at `anchor`, aligned to its start edge.
pub(crate) fn anchored_x(anchor: Rect, width: u32, direction: Direction) -> u32 {
    match direction {
        Direction::LeftToRight => anchor.x,
        Direction::RightToLeft => anchor.right().saturating_sub(width),
    }
}

/// A submenu's position beside `parent`, on its inline-end side when that fits.
///
/// Otherwise it flips to the other side, inward at the work area's edge.
pub(crate) fn submenu_beside(
    work_area: Rect,
    parent: Rect,
    row_y: u32,
    size: (u32, u32),
    direction: Direction,
) -> Rect {
    let bounds = inset_work_area(work_area);
    let width = size.0.min(bounds.width);
    let right = (parent.right() + width <= bounds.right()).then_some(parent.right());
    let left = (parent.x >= bounds.x + width).then(|| parent.x - width);
    let x = match direction {
        Direction::LeftToRight => right.or(left),
        Direction::RightToLeft => left.or(right),
    }
    .unwrap_or(bounds.x);
    clamped_panel(work_area, x, row_y, size.0, size.1)
}

/// Extra surface margin around a shaped panel for its shadow.
pub(crate) const SHADOW_MARGIN: u32 = 24;

/// A popup's layer surface and the panel inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PopupSurface {
    /// Output-local surface rectangle.
    pub(crate) surface: Rect,
    /// Surface-local panel rectangle.
    pub(crate) panel: Rect,
}

/// Grows `panel` (output-local) by `margin` for a shadow, clipped to `output_size`.
pub(crate) fn popup_surface(
    panel: Rect,
    margin: u32,
    output_width: u32,
    output_height: u32,
) -> PopupSurface {
    let left = margin.min(panel.x);
    let top = margin.min(panel.y);
    let right = margin.min(output_width.saturating_sub(panel.right()));
    let bottom = margin.min(output_height.saturating_sub(panel.bottom()));
    PopupSurface {
        surface: Rect::new(
            panel.x - left,
            panel.y - top,
            panel.width + left + right,
            panel.height + top + bottom,
        ),
        panel: Rect::new(left, top, panel.width, panel.height),
    }
}

/// Space between a card's edges and its preview; the title row sits half of it from the top.
const CARD_PADDING: u32 = 6;
const PREVIEW_WIDTH: u32 = 216;
const PREVIEW_HEIGHT: u32 = 122;
/// Vertical gap between a card's title row and its preview.
const PREVIEW_GAP: u32 = 2;
const CARD_WIDTH: u32 = PREVIEW_WIDTH + CARD_PADDING * 2;
/// A card with a title row of [`TITLE_ROW`] fits its preview exactly.
const CARD_HEIGHT: u32 = CARD_PADDING / 2 + TITLE_ROW + PREVIEW_GAP + PREVIEW_HEIGHT + CARD_PADDING;
/// The title row height cards are sized for; larger text shrinks the preview instead.
const TITLE_ROW: u32 = 28;
const CLOSE_SIZE: u32 = 24;
const PICKER_PADDING: u32 = 6;
const PICKER_GAP: u32 = 6;
pub(crate) const PICKER_ICON: u32 = 20;

/// One picker card, panel-local.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardLayout {
    pub(crate) window: u64,
    pub(crate) card: Rect,
    pub(crate) icon: Rect,
    pub(crate) title: Rect,
    pub(crate) close: Rect,
    pub(crate) preview: Rect,
}

impl CardLayout {
    /// The card reflected across a panel `width` wide, its parts swapping sides with it.
    fn mirrored(self, width: u32) -> Self {
        Self {
            window: self.window,
            card: self.card.mirrored(width),
            icon: self.icon.mirrored(width),
            title: self.title.mirrored(width),
            close: self.close.mirrored(width),
            preview: self.preview.mirrored(width),
        }
    }
}

/// The picker's geometry, centred above a taskbar button whose centre is at `centre_x`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerLayout {
    pub(crate) panel: Rect,
    pub(crate) columns: usize,
    /// Cards that fit at once; further windows are reached by paging `first_visible`.
    pub(crate) capacity: usize,
    pub(crate) cards: Vec<CardLayout>,
}

/// Lays out cards for `windows`, shrinking them and limiting rows to the work area.
pub(crate) fn picker_layout(
    work_area: Rect,
    centre_x: u32,
    windows: &[u64],
    first_visible: usize,
    title_row: u32,
    direction: Direction,
) -> PickerLayout {
    let bounds = inset_work_area(work_area);
    let bound_width = bounds.width.max(1);
    let bound_height = bounds.height.max(1);
    // Padding yields on tiny outputs so the cards stay inside the clamped panel.
    let padding_x = PICKER_PADDING.min(bound_width.saturating_sub(1) / 2);
    let padding_y = PICKER_PADDING.min(bound_height.saturating_sub(1) / 2);
    let inner_width = bound_width - padding_x * 2;
    let inner_height = bound_height - padding_y * 2;
    let count = windows.len().max(1);
    let columns = usize::try_from((inner_width + PICKER_GAP) / (CARD_WIDTH + PICKER_GAP))
        .unwrap_or(1)
        .clamp(1, count);
    let columns_u32 = u32::try_from(columns).unwrap_or(1);
    let card_width = ((inner_width + PICKER_GAP) / columns_u32 - PICKER_GAP).clamp(1, CARD_WIDTH);
    let rows_fit = usize::try_from((inner_height + PICKER_GAP) / (CARD_HEIGHT + PICKER_GAP))
        .unwrap_or(1)
        .max(1);
    let rows = windows.len().div_ceil(columns).clamp(1, rows_fit);
    let rows_u32 = u32::try_from(rows).unwrap_or(1);
    let card_height = ((inner_height + PICKER_GAP) / rows_u32 - PICKER_GAP).clamp(1, CARD_HEIGHT);
    let content_width = columns_u32 * card_width + (columns_u32 - 1) * PICKER_GAP;
    let content_height = rows_u32 * card_height + (rows_u32 - 1) * PICKER_GAP;
    let (width, height) = (
        content_width + padding_x * 2,
        content_height + padding_y * 2,
    );
    let panel = menu_above(work_area, centre_x.saturating_sub(width / 2), width, height);
    let first = first_visible.min(windows.len().saturating_sub(1));
    let visible = windows.get(first..).unwrap_or(&[]);
    let cards = visible
        .iter()
        .take(rows * columns)
        .enumerate()
        .map(|(index, window)| {
            let column = u32::try_from(index % columns).unwrap_or(0);
            let row = u32::try_from(index / columns).unwrap_or(0);
            let card = Rect::new(
                padding_x + column * (card_width + PICKER_GAP),
                padding_y + row * (card_height + PICKER_GAP),
                card_width,
                card_height,
            );
            let card = card_layout(*window, card, title_row);
            match direction {
                Direction::LeftToRight => card,
                Direction::RightToLeft => card.mirrored(panel.width),
            }
        })
        .collect();
    PickerLayout {
        panel,
        columns,
        capacity: rows * columns,
        cards,
    }
}

/// A card's parts, each kept inside the card on both axes however small the card is.
fn card_layout(window: u64, card: Rect, title_row: u32) -> CardLayout {
    let inset = (CARD_PADDING / 2).min(card.width / 2).min(card.height / 2);
    let close_size = CLOSE_SIZE.min(card.width).min(card.height);
    let close = Rect::new(
        card.right().saturating_sub(close_size + inset).max(card.x),
        card.y + inset,
        close_size,
        close_size,
    )
    .clamped_to(card);
    let title_band = title_row.min(card.height.saturating_sub(inset));
    let icon_size = PICKER_ICON.min(title_band).min(card.width);
    let icon = Rect::new(
        card.x + CARD_PADDING.min(card.width.saturating_sub(icon_size)),
        card.y + inset + title_band.saturating_sub(icon_size) / 2,
        icon_size,
        icon_size,
    )
    .clamped_to(card);
    let title_x = (icon.right() + 6).min(close.x);
    let title = Rect::new(
        title_x,
        card.y + inset,
        close.x.saturating_sub(title_x + 4),
        title_band,
    )
    .clamped_to(card);
    let preview_top = inset + title_band + PREVIEW_GAP;
    let preview_width = PREVIEW_WIDTH.min(card.width.saturating_sub(CARD_PADDING * 2));
    let preview = Rect::new(
        card.x + card.width.saturating_sub(preview_width) / 2,
        card.y + preview_top.min(card.height),
        preview_width,
        PREVIEW_HEIGHT.min(card.height.saturating_sub(preview_top + inset)),
    )
    .clamped_to(card);
    CardLayout {
        window,
        card,
        icon,
        title,
        close,
        preview,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_paging_reaches_windows_beyond_its_capacity() {
        let windows: Vec<u64> = (1..=12).collect();
        let area = Rect::new(0, 0, 640, 300);
        let first = picker_layout(area, 10, &windows, 0, 28, Direction::LeftToRight);
        assert!(first.capacity < windows.len());
        assert_eq!(first.cards.len(), first.capacity);
        let last_page = windows.len() - first.capacity;
        let paged = picker_layout(area, 10, &windows, last_page, 28, Direction::LeftToRight);
        assert_eq!(paged.panel, first.panel);
        assert_eq!(paged.cards.last().map(|card| card.window), Some(12));
    }

    #[test]
    fn taskbar_order_widths_and_gaps_match_the_specification() {
        for density in [BarDensity::Regular, BarDensity::Compact] {
            let height = density.height();
            let button = density.button_width();
            let gap = density.gap();
            let options = BarOptions {
                density,
                ..BarOptions::default()
            };
            let layout = bar_layout(1920, 3, options);
            let start = layout.start.expect("Start fits");
            assert_eq!(start, slot(start.x, button, height), "{density:?}");
            assert!(start.x <= gap, "{density:?} Start hugs the edge");
            assert_eq!(layout.search, Some(slot(start.right(), button, height)));
            // Three buttons centre on the bar, one after another.
            let first = (1920 - 3 * button) / 2;
            for (index, app) in (0..).zip(&layout.apps) {
                assert_eq!(app.rect, slot(first + index * button, button, height));
            }
            assert_eq!(layout.overflow, None);
            let desktop = slot(1920 - DESKTOP_WIDTH, DESKTOP_WIDTH, height);
            assert_eq!(layout.desktop, Some(desktop));
            let clock = slot(desktop.x - CLOCK_WIDTH, CLOCK_WIDTH, height);
            assert_eq!(layout.clock, Some(clock));
        }
    }

    #[test]
    fn the_status_area_sits_between_the_tray_and_the_clock() {
        for direction in [Direction::LeftToRight, Direction::RightToLeft] {
            let options = BarOptions {
                direction,
                tray_icons: 1,
                status_width: 70,
                ..BarOptions::default()
            };
            let layout = bar_layout(1920, 30, options);
            let clock = layout.clock.expect("the clock fits");
            let status = layout.status.expect("the status area fits");
            let tray = layout.tray[0];
            assert_eq!(status.width, 70);
            if direction == Direction::LeftToRight {
                assert_eq!(status.right(), clock.x);
                assert_eq!(tray.right(), status.x);
            } else {
                assert_eq!(clock.right(), status.x);
                assert_eq!(status.right(), tray.x);
            }
            let clear = |rect: Rect| rect.right() <= status.x || rect.x >= status.right();
            assert!(layout.apps.iter().all(|slot| clear(slot.rect)));
            assert!(layout.overflow.is_none_or(clear));
        }
        // Without indicators, or on a bar too narrow for them, the area stays out.
        assert_eq!(bar_layout(1920, 3, BarOptions::default()).status, None);
        let narrow = BarOptions {
            status_width: 70,
            ..BarOptions::default()
        };
        assert_eq!(bar_layout(400, 3, narrow).status, None);
    }

    #[test]
    fn the_tray_sits_before_the_clock_with_its_chevron_first() {
        let options = BarOptions {
            tray_icons: 2,
            tray_drawer: true,
            ..BarOptions::default()
        };
        let layout = bar_layout(1920, 30, options);
        let clock = layout.clock.expect("the clock fits");
        let side = BarDensity::Regular.tray_slot();
        let chevron = slot(clock.x - 3 * side, side, BAR_HEIGHT);
        assert_eq!(layout.chevron, Some(chevron));
        assert_eq!(
            layout.tray,
            [
                slot(clock.x - 2 * side, side, BAR_HEIGHT),
                slot(clock.x - side, side, BAR_HEIGHT)
            ]
        );
        let last = layout.apps.last().expect("buttons fit").rect;
        assert!(last.right() <= chevron.x - BarDensity::Regular.gap());

        let pinned_only = bar_layout(
            1920,
            3,
            BarOptions {
                tray_drawer: false,
                ..options
            },
        );
        assert_eq!(pinned_only.chevron, None, "an empty drawer has no chevron");
        assert_eq!(pinned_only.tray.len(), 2);

        let crowded = bar_layout(
            500,
            3,
            BarOptions {
                tray_icons: 20,
                tray_drawer: false,
                ..options
            },
        );
        assert!(crowded.tray.len() < 20);
        assert!(
            crowded.chevron.is_some(),
            "icons that do not fit go in the drawer"
        );

        let mirrored = bar_layout(
            1920,
            3,
            BarOptions {
                direction: Direction::RightToLeft,
                ..options
            },
        );
        let chevron = mirrored.chevron.expect("chevron");
        assert!(mirrored.tray.iter().all(|rect| rect.right() <= chevron.x));
    }

    #[test]
    fn one_gap_spaces_the_tiles_from_each_other_and_from_every_edge() {
        for density in [BarDensity::Regular, BarDensity::Compact] {
            let gap = density.gap();
            let tile = density.tile();
            assert_eq!(
                density.height(),
                tile + gap * 2,
                "{density:?} top and bottom"
            );
            let layout = bar_layout(
                1280,
                3,
                BarOptions {
                    density,
                    ..BarOptions::default()
                },
            );
            let start = layout.start.expect("Start");
            let search = layout.search.expect("Search");
            // Tiles sit centred in their slots, half a gap from each side.
            let tile_x = |rect: Rect| rect.x + (rect.width - tile) / 2;
            assert_eq!(tile_x(start), gap, "{density:?} screen edge");
            assert_eq!(tile_x(search) - (tile_x(start) + tile), gap);
            let apps = &layout.apps;
            assert_eq!(tile_x(apps[1].rect) - (tile_x(apps[0].rect) + tile), gap);
        }
    }

    #[test]
    fn application_buttons_centre_until_they_would_cover_search_or_the_clock() {
        let layout = bar_layout(1280, 5, BarOptions::default());
        let block = 5 * BarDensity::Regular.button_width();
        assert_eq!(layout.apps[0].rect.x, (1280 - block) / 2);
        let crowded = bar_layout(640, 10, BarOptions::default());
        let search = crowded.search.expect("Search fits");
        let clock = crowded.clock.expect("the clock fits");
        let last = crowded.apps.last().expect("buttons fit").rect;
        let gap = BarDensity::Regular.gap();
        assert!(crowded.apps[0].rect.x >= search.right() + gap);
        assert!(last.right() <= clock.x - gap);
    }

    #[test]
    fn overflow_keeps_hit_sizes_and_reaches_every_group() {
        for density in [BarDensity::Regular, BarDensity::Compact] {
            let options = BarOptions {
                density,
                ..BarOptions::default()
            };
            let height = density.height();
            let app_width = density.button_width();
            for width in [
                0, 7, 8, 50, 99, 100, 150, 199, 200, 300, 359, 360, 500, 700, 1280, 3840,
            ] {
                for count in [0_usize, 1, 2, 3, 8, 40, 512] {
                    let layout = bar_layout(width, count, options);
                    let rects: Vec<Rect> = layout
                        .start
                        .iter()
                        .chain(layout.search.iter())
                        .chain(layout.apps.iter().map(|slot| &slot.rect))
                        .chain(layout.overflow.iter())
                        .chain(layout.clock.iter())
                        .chain(layout.desktop.iter())
                        .copied()
                        .collect();
                    for (index, rect) in rects.iter().enumerate() {
                        assert!(
                            rect.right() <= width,
                            "{density:?} {width}x{count}: {rect:?}"
                        );
                        assert_eq!(rect.height, height);
                        for other in &rects[index + 1..] {
                            assert!(
                                rect.right() <= other.x || other.right() <= rect.x,
                                "{density:?} {width}x{count}: {rect:?} overlaps {other:?}"
                            );
                        }
                    }
                    for app in &layout.apps {
                        assert_eq!(app.rect.width, app_width);
                    }
                    let mut shown: Vec<usize> = layout.apps.iter().map(|slot| slot.group).collect();
                    shown.extend(&layout.overflowed);
                    assert_eq!(
                        shown,
                        (0..count).collect::<Vec<_>>(),
                        "{density:?} {width}x{count}"
                    );
                    if !layout.overflowed.is_empty() && width >= 56 {
                        assert!(layout.overflow.is_some(), "{density:?} {width}x{count}");
                    }
                }
            }
        }
    }

    #[test]
    fn minimize_targets_use_the_button_or_overflow_and_match_layout() {
        let layout = bar_layout(400, 20, BarOptions::default());
        assert!(layout.overflow.is_some());
        let published = published_layout(&layout, 2, 20, |group| {
            vec![group as u64 * 2, group as u64 * 2 + 1]
        });
        assert_eq!(published.workspace, 2);
        let visible = layout.apps.len();
        for group in 0..20 {
            let expected = layout.target_of(group).expect("target");
            let rects: Vec<_> = published
                .buttons
                .iter()
                .filter(|b| b.window == group as u64 * 2 || b.window == group as u64 * 2 + 1)
                .map(|b| b.geometry)
                .collect();
            assert_eq!(
                rects,
                vec![[expected.x, expected.y, expected.width, expected.height]; 2]
            );
            if group < visible {
                assert_eq!(expected.width, BarDensity::Regular.button_width());
            } else {
                assert_eq!(Some(expected), layout.overflow);
            }
        }
    }

    #[test]
    fn start_matches_preferred_size_and_columns_on_a_large_output() {
        let work_area = Rect::new(0, 0, 1920, 1036);
        let layout = start_layout(work_area, StartTab::Apps, false, StartMetrics::default());
        assert_eq!(layout.panel, Rect::new(8, 1036 - 8 - 560, 720, 560));
        assert!(!layout.narrow);
        assert_eq!(layout.search.height, 40);
        assert_eq!(layout.search.width, 680);
        assert_eq!(layout.apps.width, 240);
        assert_eq!(layout.tiles.width, 424);
        assert_eq!(layout.tiles.x, layout.apps.right() + 16);
    }

    fn inside(rect: Rect, bounds: Rect) -> bool {
        rect.x >= bounds.x
            && rect.y >= bounds.y
            && rect.right() <= bounds.right()
            && rect.bottom() <= bounds.bottom()
    }

    #[test]
    fn start_stays_inside_the_work_area_and_its_panel_on_both_axes() {
        for (width, height) in [
            (1, 1),
            (8, 8),
            (15, 15),
            (16, 16),
            (120, 80),
            (320, 200),
            (359, 640),
            (360, 640),
            (719, 500),
            (720, 500),
            (1280, 800),
        ] {
            let work_area = Rect::new(0, 0, width, height);
            for direction in [Direction::LeftToRight, Direction::RightToLeft] {
                let metrics = StartMetrics {
                    direction,
                    ..StartMetrics::default()
                };
                for search_mode in [false, true] {
                    let layout = start_layout(work_area, StartTab::Pinned, search_mode, metrics);
                    assert!(inside(layout.panel, work_area), "{width}x{height}");
                    assert_eq!(layout.narrow, layout.panel.width < 720);
                    let local = Rect::new(0, 0, layout.panel.width, layout.panel.height);
                    let tabs = layout.tabs.iter().flat_map(|(a, b)| [*a, *b]);
                    for rect in tabs.chain([layout.search, layout.apps, layout.tiles]) {
                        assert!(inside(rect, local), "{width}x{height}: {rect:?}");
                    }
                    if search_mode {
                        assert!(layout.tiles.is_empty());
                        assert_eq!(layout.tabs, None);
                    }
                }
            }
        }
        let compact = start_layout(
            Rect::new(0, 0, 340, 600),
            StartTab::Apps,
            false,
            StartMetrics::default(),
        );
        assert_eq!(compact.search.x, 12);
    }

    #[test]
    fn start_mirrors_its_position_and_columns_for_right_to_left_languages() {
        let work_area = Rect::new(0, 0, 1920, 1036);
        let metrics = StartMetrics {
            direction: Direction::RightToLeft,
            ..StartMetrics::default()
        };
        let layout = start_layout(work_area, StartTab::Apps, false, metrics);
        assert_eq!(layout.panel.right(), 1920 - 8);
        assert_eq!(layout.apps.width, 240);
        assert_eq!(layout.apps.right(), layout.panel.width - 20);
        assert!(
            layout.tiles.right() < layout.apps.x,
            "tiles sit left of the app list"
        );
        assert_eq!(
            layout.search.x, 20,
            "search spans the panel in either direction"
        );
    }

    #[test]
    fn a_taller_search_field_takes_its_height_from_the_list_not_the_panel() {
        let work_area = Rect::new(0, 0, 1280, 800);
        let metrics = StartMetrics {
            search_height: 60,
            ..StartMetrics::default()
        };
        let layout = start_layout(work_area, StartTab::Apps, false, metrics);
        assert_eq!(layout.search.height, 60);
        assert_eq!(layout.apps.y, 20 + 60 + TILE_GAP);
        assert_eq!(layout.panel.height, 560);
    }

    #[test]
    fn tiles_flow_first_fit_and_constrain_wide_tiles() {
        let tiles = [
            TileSize::Wide,
            TileSize::Medium,
            TileSize::Small,
            TileSize::Small,
        ];
        let six = flow_tiles(&tiles, 6);
        assert_eq!(
            six[0],
            TilePlacement {
                column: 0,
                row: 0,
                width: 4,
                height: 2
            }
        );
        assert_eq!(
            six[1],
            TilePlacement {
                column: 4,
                row: 0,
                width: 2,
                height: 2
            }
        );
        assert_eq!(
            six[2],
            TilePlacement {
                column: 0,
                row: 2,
                width: 1,
                height: 1
            }
        );
        assert_eq!(
            six[3],
            TilePlacement {
                column: 1,
                row: 2,
                width: 1,
                height: 1
            }
        );
        assert_eq!(six[0].rect(), Rect::new(0, 0, 280, 136));
        assert_eq!(six[1].rect(), Rect::new(288, 0, 136, 136));
        assert_eq!(six[2].rect(), Rect::new(0, 144, 64, 64));
        let narrow = flow_tiles(&[TileSize::Wide], 3);
        assert_eq!(
            narrow[0],
            TilePlacement {
                column: 0,
                row: 0,
                width: 3,
                height: 2
            }
        );
        let single = flow_tiles(&[TileSize::Wide, TileSize::Medium], 1);
        assert_eq!(
            single[0],
            TilePlacement {
                column: 0,
                row: 0,
                width: 1,
                height: 1
            }
        );
        assert_eq!(
            single[1],
            TilePlacement {
                column: 0,
                row: 1,
                width: 1,
                height: 1
            }
        );
        assert_eq!(rows_used(&six), 3);
        assert_eq!(tile_columns(424), 6);
        assert_eq!(tile_columns(0), 1);
    }

    #[test]
    fn popups_stay_inside_the_work_area_and_flip_submenus_inward() {
        let work_area = Rect::new(0, 0, 1280, 756);
        let menu = menu_above(work_area, 1200, 240, 200);
        assert_eq!(menu.right(), 1280 - 8);
        assert_eq!(menu.bottom(), 756 - 8);
        let ltr = Direction::LeftToRight;
        let submenu = submenu_beside(work_area, menu, 400, (200, 100), ltr);
        assert_eq!(
            submenu.right(),
            menu.x,
            "flips to the parent's left at the output edge"
        );
        let parent = Rect::new(600, 100, 200, 100);
        let submenu = submenu_beside(work_area, parent, 120, (200, 100), ltr);
        assert_eq!(submenu.x, 800, "opens to the right when there is room");
        let rtl = submenu_beside(work_area, parent, 120, (200, 100), Direction::RightToLeft);
        assert_eq!(rtl.right(), 600, "right-to-left menus open to the left");
        let cornered = submenu_beside(
            work_area,
            Rect::new(8, 100, 200, 100),
            120,
            (200, 100),
            Direction::RightToLeft,
        );
        assert_eq!(cornered.x, 208, "and flip inward at the screen edge");
        for tiny in [
            Rect::new(0, 0, 50, 30),
            Rect::new(0, 0, 15, 15),
            Rect::new(0, 0, 8, 8),
            Rect::new(0, 0, 2, 1),
        ] {
            let panels = [
                menu_above(tiny, 0, 240, 200),
                menu_above(tiny, 500, 240, 200),
                menu_at(tiny, 40, 20, 240, 200),
                submenu_beside(
                    tiny,
                    Rect::new(0, 0, 1, 1),
                    0,
                    (240, 200),
                    Direction::LeftToRight,
                ),
            ];
            for panel in panels {
                assert!(inside(panel, tiny), "{tiny:?}: {panel:?}");
            }
        }
    }

    #[test]
    fn compact_taskbar_shrinks_and_centers_and_mirrors_cleanly() {
        assert_eq!(BarDensity::from_height(44), Some(BarDensity::Regular));
        assert_eq!(BarDensity::from_height(32), Some(BarDensity::Compact));
        assert_eq!(BarDensity::from_height(30), None);
        let options = BarOptions {
            density: BarDensity::Compact,
            clock_width: 140,
            ..BarOptions::default()
        };
        let button = BarDensity::Compact.button_width();
        let ltr = bar_layout(1280, 3, options);
        let start = ltr.start.expect("Start fits");
        assert_eq!(start, slot(start.x, button, COMPACT_BAR_HEIGHT));
        assert_eq!(
            ltr.search,
            Some(slot(start.right(), button, COMPACT_BAR_HEIGHT))
        );
        assert_eq!(
            ltr.apps[0].rect,
            slot((1280 - 3 * button) / 2, button, COMPACT_BAR_HEIGHT)
        );
        assert_eq!(
            ltr.clock,
            Some(slot(1280 - DESKTOP_WIDTH - 140, 140, COMPACT_BAR_HEIGHT))
        );
        assert_eq!(
            ltr.desktop,
            Some(slot(
                1280 - DESKTOP_WIDTH,
                DESKTOP_WIDTH,
                COMPACT_BAR_HEIGHT
            ))
        );

        let rtl = bar_layout(
            1280,
            3,
            BarOptions {
                direction: Direction::RightToLeft,
                ..options
            },
        );
        assert_eq!(
            rtl.desktop,
            Some(slot(0, DESKTOP_WIDTH, COMPACT_BAR_HEIGHT))
        );
        assert_eq!(rtl.start, Some(start.mirrored(1280)));
        assert_eq!(rtl.apps[0].rect, ltr.apps[0].rect.mirrored(1280));
    }

    #[test]
    fn the_taskbar_mirrors_for_right_to_left_languages_and_keeps_both_screen_edges() {
        let options = BarOptions {
            direction: Direction::RightToLeft,
            ..BarOptions::default()
        };
        let layout = bar_layout(1920, 3, options);
        let ltr = bar_layout(1920, 3, BarOptions::default());
        assert_eq!(
            layout.desktop,
            Some(slot(0, DESKTOP_WIDTH, BAR_HEIGHT)),
            "Show desktop reaches the screen edge"
        );
        assert_eq!(
            layout.start,
            ltr.start.map(|start| start.mirrored(1920)),
            "Start sits at the other edge"
        );
        assert!(layout.apps[0].rect.x < layout.search.unwrap().x);
        assert!(layout.apps[1].rect.right() <= layout.apps[0].rect.x);
        assert_eq!(layout.apps[0].rect, ltr.apps[0].rect.mirrored(1920));
        let overflowing = bar_layout(400, 20, options);
        assert_eq!(
            overflowing.overflow,
            bar_layout(400, 20, BarOptions::default())
                .overflow
                .map(|r| r.mirrored(400))
        );
    }

    #[test]
    fn a_wide_clock_label_widens_its_slot_without_taking_every_button() {
        let wide = BarOptions {
            clock_width: 160,
            ..BarOptions::default()
        };
        let layout = bar_layout(1280, 2, wide);
        assert_eq!(
            layout.clock,
            Some(slot(1280 - DESKTOP_WIDTH - 160, 160, BAR_HEIGHT))
        );
        let narrow = BarOptions {
            clock_width: 2000,
            ..BarOptions::default()
        };
        let layout = bar_layout(400, 2, narrow);
        assert!(layout.clock.is_none_or(|clock| clock.width <= 400 / 3));
    }

    #[test]
    fn the_shadow_margin_is_clipped_to_the_output_and_never_moves_the_panel() {
        let placement = popup_surface(Rect::new(8, 100, 300, 200), 24, 1280, 800);
        assert_eq!(placement.panel, Rect::new(8, 24, 300, 200));
        assert_eq!(placement.surface.x, 0);
        assert_eq!(placement.surface.x + placement.panel.x, 8);
        let corner = popup_surface(Rect::new(0, 0, 100, 100), 24, 100, 100);
        assert_eq!(corner.surface, Rect::new(0, 0, 100, 100));
    }

    #[test]
    fn picker_cards_keep_their_proportions_and_shrink_to_fit() {
        let work_area = Rect::new(0, 0, 1920, 1036);
        let windows: Vec<u64> = (1..=3).collect();
        let layout = picker_layout(work_area, 400, &windows, 0, 28, Direction::LeftToRight);
        assert_eq!(layout.columns, 3);
        assert_eq!(layout.cards.len(), 3);
        assert_eq!(layout.cards[0].card.width, 228);
        assert_eq!(layout.cards[0].card.height, 161);
        assert_eq!(layout.cards[0].preview.width, 216);
        assert_eq!(layout.cards[0].preview.height, 122);
        // The preview sits as far from the card's sides as from its bottom.
        let card = layout.cards[0].card;
        let preview = layout.cards[0].preview;
        assert_eq!(preview.x - card.x, card.bottom() - preview.bottom());
        assert!(layout.panel.bottom() <= 1036 - 8);
        assert_eq!(layout.panel.x + layout.panel.width / 2, 400);
        for (width, height) in [
            (1, 1),
            (8, 8),
            (15, 15),
            (16, 16),
            (40, 30),
            (120, 20),
            (200, 100),
            (320, 240),
            (800, 600),
        ] {
            let area = Rect::new(0, 0, width, height);
            let many: Vec<u64> = (1..=64).collect();
            for title_row in [28, 60] {
                let layout = picker_layout(area, 10, &many, 0, title_row, Direction::RightToLeft);
                assert!(
                    inside(layout.panel, area),
                    "{width}x{height}: {:?}",
                    layout.panel
                );
                let local = Rect::new(0, 0, layout.panel.width, layout.panel.height);
                for card in &layout.cards {
                    assert!(inside(card.card, local), "{width}x{height}: {card:?}");
                    for part in [card.icon, card.title, card.close, card.preview] {
                        assert!(
                            inside(part, card.card),
                            "{width}x{height}: {part:?} of {card:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn picker_cards_run_right_to_left_for_right_to_left_languages() {
        let area = Rect::new(0, 0, 1920, 1036);
        let windows: Vec<u64> = (1..=3).collect();
        let ltr = picker_layout(area, 400, &windows, 0, 28, Direction::LeftToRight);
        let rtl = picker_layout(area, 400, &windows, 0, 28, Direction::RightToLeft);
        assert!(rtl.cards[0].card.x > rtl.cards[1].card.x);
        assert_eq!(rtl.cards[0].card.right(), rtl.panel.width - PICKER_PADDING);
        assert_eq!(
            rtl.cards[0].preview,
            ltr.cards[0].preview.mirrored(ltr.panel.width)
        );
        assert!(
            rtl.cards[0].icon.x > rtl.cards[0].close.x,
            "icons take the inline start"
        );
    }

    #[test]
    fn a_card_too_short_for_its_preview_gets_none_outside_it() {
        let card = Rect::new(4, 4, 200, 30);
        let parts = card_layout(1, card, 28);
        assert_eq!(parts.preview.height, 0);
        assert!(inside(parts.preview, card));
        assert!(inside(parts.close, card));
        assert!(inside(parts.title, card));
        assert!(inside(parts.icon, card));
    }

    #[test]
    fn menu_above_y_stays_clear_of_the_panel_beneath() {
        let work_area = Rect::new(0, 0, 1280, 676);
        let drawer_top = 676 - OUTPUT_MARGIN - 44;
        let menu = menu_above_y(work_area, 1100, drawer_top, 220, 200);
        assert!(inside(menu, work_area));
        assert_eq!(menu.bottom(), drawer_top - OUTPUT_MARGIN);
        assert_eq!(menu.right(), 1280 - OUTPUT_MARGIN);

        // A menu taller than the space above the drawer shrinks instead of overlapping it.
        let tall = menu_above_y(work_area, 900, drawer_top, 200, 1000);
        assert!(inside(tall, work_area));
        assert!(tall.bottom() <= drawer_top - OUTPUT_MARGIN);
    }
}
