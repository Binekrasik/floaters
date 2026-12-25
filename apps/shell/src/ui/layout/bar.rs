//! The taskbar.
use crate::status::Section;
use floaters_ipc::{TaskbarButton, TaskbarLayout};
use thornyui::{Direction, Rect};

pub(crate) const BAR_HEIGHT: u32 = 44;
pub(crate) const COMPACT_BAR_HEIGHT: u32 = 32;
pub(super) const CLOCK_WIDTH: u32 = 88;
pub(super) const DESKTOP_WIDTH: u32 = 8;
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
    /// The status area's sections between the tray and the clock, each when it has something to
    /// show: the sound devices, then the connections and the battery.
    pub(crate) sound: Option<Rect>,
    pub(crate) system: Option<Rect>,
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

    /// The slot of the status area's `section`.
    pub(crate) fn section(&self, section: Section) -> Option<Rect> {
        match section {
            Section::Sound => self.sound,
            Section::System => self.system,
        }
    }
}

pub(super) fn slot(x: u32, width: u32, height: u32) -> Rect {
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
    /// Widths the status area's sections need; zero leaves a section out.
    pub(crate) sound_width: u32,
    pub(crate) system_width: u32,
}

impl Default for BarOptions {
    fn default() -> Self {
        Self {
            direction: Direction::LeftToRight,
            clock_width: CLOCK_WIDTH,
            density: BarDensity::Regular,
            tray_icons: 0,
            tray_drawer: false,
            sound_width: 0,
            system_width: 0,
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
        sound: mirror(layout.sound),
        system: mirror(layout.system),
    }
}

/// The controls between the application buttons and the clock.
struct EndControls {
    chevron: Option<Rect>,
    tray: Vec<Rect>,
    sound: Option<Rect>,
    system: Option<Rect>,
}

/// Places the system section, the sound section, the pinned tray icons and the drawer's chevron,
/// from the clock toward the bar's start: all hidden with the clock.
fn end_controls(width: u32, clock: Option<Rect>, options: BarOptions) -> EndControls {
    let BarOptions {
        density,
        tray_icons,
        tray_drawer,
        sound_width,
        system_width,
        ..
    } = options;
    let bar_height = density.height();
    // The status area shows with the clock while its sections take at most a third of the bar.
    let status_shown = sound_width.saturating_add(system_width) <= width / 3;
    let before = |end: Option<Rect>, section: u32| {
        end.filter(|_| status_shown && section > 0)
            .map(|end| slot(end.x.saturating_sub(section), section, bar_height))
    };
    let system = before(clock, system_width);
    let sound = before(system.or(clock), sound_width);
    // The tray shows with the clock, and takes at most a third of what the clock and status
    // area leave.
    let end = sound.or(system).or(clock);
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
    EndControls {
        chevron,
        tray,
        sound,
        system,
    }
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
    let EndControls {
        chevron,
        tray,
        sound,
        system,
    } = end_controls(width, clock, options);
    let tray_left = chevron
        .or_else(|| tray.first().copied())
        .or(sound)
        .or(system)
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
        sound,
        system,
    }
}

/// The minimize targets for `groups`' windows under `layout`.
///
/// `windows_of` returns one group's window IDs. Windows in a visible group share its button;
/// overflowed windows share the overflow button.
pub(crate) fn published_layout(
    layout: &BarLayout,
    workspace: u32,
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
