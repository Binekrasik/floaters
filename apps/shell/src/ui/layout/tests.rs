use super::*;
use crate::{
    model::preferences::TileSize,
    ui::layout::{
        bar::{CLOCK_WIDTH, COMPACT_BAR_HEIGHT, DESKTOP_WIDTH, slot},
        picker::{PICKER_PADDING, card_layout},
    },
};
use thornyui::Direction;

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
    let options = BarOptions {
        tray_icons: 1,
        sound_width: 50,
        system_width: 70,
        ..BarOptions::default()
    };
    let layout = bar_layout(1920, 30, options);
    let clock = layout.clock.expect("the clock fits");
    let system = slot(clock.x - 70, 70, BAR_HEIGHT);
    let sound = slot(system.x - 50, 50, BAR_HEIGHT);
    assert_eq!((layout.sound, layout.system), (Some(sound), Some(system)));
    assert_eq!(layout.tray[0].right(), sound.x);
    let clear = |rect: Rect| rect.right() <= sound.x;
    assert!(layout.apps.iter().all(|slot| clear(slot.rect)));
    assert!(layout.overflow.is_none_or(clear));

    let mirrored = bar_layout(
        1920,
        30,
        BarOptions {
            direction: Direction::RightToLeft,
            ..options
        },
    );
    assert_eq!(mirrored.sound, Some(sound.mirrored(1920)));
    assert_eq!(mirrored.system, Some(system.mirrored(1920)));
}

#[test]
fn a_section_of_the_status_area_leaves_no_gap_when_it_is_empty() {
    for (sound_width, system_width) in [(50, 0), (0, 70), (0, 0)] {
        let options = BarOptions {
            tray_icons: 1,
            sound_width,
            system_width,
            ..BarOptions::default()
        };
        let layout = bar_layout(1920, 3, options);
        let clock = layout.clock.expect("the clock fits");
        let width = |section: Option<Rect>| section.map_or(0, |rect| rect.width);
        assert_eq!(
            (width(layout.sound), width(layout.system)),
            (sound_width, system_width)
        );
        assert_eq!(layout.tray[0].right() + sound_width + system_width, clock.x);
    }
    // On a bar too narrow for both, neither shows.
    let narrow = BarOptions {
        sound_width: 70,
        system_width: 70,
        ..BarOptions::default()
    };
    let layout = bar_layout(400, 3, narrow);
    assert_eq!((layout.sound, layout.system), (None, None));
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
