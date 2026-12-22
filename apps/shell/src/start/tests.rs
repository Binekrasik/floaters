use super::{navigation::stepped, *};
use crate::{
    model::{
        catalog,
        preferences::{Tile, TileGroup, TileSize},
    },
    start::tiles::{drop_target, move_tile_in, tile_group_layouts, tile_in_direction},
};

fn groups() -> Vec<TileGroup> {
    vec![
        TileGroup {
            name: "A".into(),
            tiles: vec![
                Tile {
                    desktop_id: "one".into(),
                    size: TileSize::Medium,
                },
                Tile {
                    desktop_id: "two".into(),
                    size: TileSize::Small,
                },
            ],
        },
        TileGroup {
            name: "B".into(),
            tiles: vec![Tile {
                desktop_id: "three".into(),
                size: TileSize::Small,
            }],
        },
    ]
}

#[test]
fn app_rows_insert_a_heading_for_each_letter() {
    let catalog = catalog::test_catalog(&[
        ("alpha", "alpha", None),
        ("apricot", "Apricot", None),
        ("beta", "Beta", None),
    ]);
    assert_eq!(
        app_rows(&catalog),
        [
            AppRow::Heading('A'),
            AppRow::App(0),
            AppRow::App(1),
            AppRow::Heading('B'),
            AppRow::App(2),
        ]
    );
}

#[test]
fn stepping_saturates_at_the_list_boundaries() {
    assert_eq!(stepped(0, 5, -1), 0);
    assert_eq!(stepped(4, 5, 1), 4);
    assert_eq!(stepped(2, 5, 1), 3);
    assert_eq!(stepped(0, 0, 1), 0);
}

#[test]
fn moving_a_tile_within_and_between_groups_keeps_every_tile() {
    let mut arrangement = groups();
    let mut tile = TileRef { group: 0, tile: 0 };
    move_tile_in(&mut arrangement, &mut tile, TileRef { group: 0, tile: 1 });
    assert_eq!(tile, TileRef { group: 0, tile: 1 });
    assert_eq!(arrangement[0].tiles[1].desktop_id, "one");
    move_tile_in(&mut arrangement, &mut tile, TileRef { group: 1, tile: 0 });
    assert_eq!(tile, TileRef { group: 1, tile: 0 });
    assert_eq!(arrangement[1].tiles[0].desktop_id, "one");
    assert_eq!(arrangement[1].tiles[1].desktop_id, "three");
    assert_eq!(arrangement[0].tiles.len() + arrangement[1].tiles.len(), 3);
}

#[test]
fn vertical_tile_navigation_crosses_rows_and_groups_by_position() {
    let groups = vec![
        TileGroup {
            name: "A".into(),
            tiles: vec![
                Tile {
                    desktop_id: "wide".into(),
                    size: TileSize::Wide,
                },
                Tile {
                    desktop_id: "under".into(),
                    size: TileSize::Small,
                },
            ],
        },
        TileGroup {
            name: "B".into(),
            tiles: vec![Tile {
                desktop_id: "next".into(),
                size: TileSize::Medium,
            }],
        },
    ];
    let layouts = tile_group_layouts(&groups, 4, 28);
    let wide = TileRef { group: 0, tile: 0 };
    let under = TileRef { group: 0, tile: 1 };
    let next = TileRef { group: 1, tile: 0 };
    assert_eq!(tile_in_direction(&layouts, wide, true), Some(under));
    assert_eq!(tile_in_direction(&layouts, under, true), Some(next));
    assert_eq!(tile_in_direction(&layouts, next, false), Some(under));
    assert_eq!(tile_in_direction(&layouts, wide, false), None);
    assert_eq!(tile_in_direction(&layouts, next, true), None);
}

#[test]
fn drop_targets_follow_tile_positions_across_groups() {
    let groups = groups();
    let layouts = tile_group_layouts(&groups, 6, 28);
    let first = &layouts[0];
    // Left half of the first tile inserts before it.
    assert_eq!(
        drop_target(&groups, &layouts, 10, first.content_y + 10),
        Some(TileRef { group: 0, tile: 0 })
    );
    // Past every tile in the group's row appends.
    assert_eq!(
        drop_target(&groups, &layouts, 400, first.content_y + 10),
        Some(TileRef { group: 0, tile: 2 })
    );
    let second = &layouts[1];
    assert_eq!(
        drop_target(&groups, &layouts, 10, second.content_y + 10),
        Some(TileRef { group: 1, tile: 0 })
    );
}
