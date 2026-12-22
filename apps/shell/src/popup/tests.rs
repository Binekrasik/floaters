use super::*;
use crate::{
    model::{locale::Strings, preferences::Preferences},
    popup::menus::{
        DISPLAY_SETTINGS, Setting, choose_radio, last_page_start, missing_pin_rows,
        taskbar_menu_rows,
    },
};
use thornyui::menu::Kind;

fn strings() -> std::sync::Arc<Strings> {
    crate::model::locale::Locale::resolve("en").strings
}

#[test]
fn a_missing_pin_offers_replacement_and_removal_but_not_launching() {
    let catalog = crate::model::catalog::test_catalog(&[
        ("free", "Free App", None),
        ("pinned", "Pinned App", None),
    ]);
    let pinned = vec!["gone".to_owned(), "pinned".to_owned()];
    let rows = missing_pin_rows(&strings(), "gone", &catalog, &pinned);
    assert_eq!(rows.len(), 2, "replace and remove, nothing else: {rows:?}");
    assert_eq!(rows[0].label, "Replace with");
    assert_eq!(rows[0].action, None);
    assert_eq!(rows[0].submenu.len(), 1);
    assert_eq!(rows[0].submenu[0].label, "Free App");
    assert_eq!(
        rows[0].submenu[0].action,
        Some(MenuAction::ReplacePin {
            missing: "gone".into(),
            replacement: "free".into(),
        })
    );
    assert_eq!(
        rows[1].action,
        Some(MenuAction::ToggleTaskbarPin("gone".into()))
    );
    let launches = rows.iter().any(|row| {
        matches!(
            row.action,
            Some(MenuAction::Launch(_) | MenuAction::NewInstance(_))
        )
    });
    assert!(!launches, "a missing application cannot launch");
}

#[test]
fn a_missing_pin_with_no_replacements_only_offers_removal() {
    let catalog = crate::model::catalog::test_catalog(&[]);
    let rows = missing_pin_rows(&strings(), "gone", &catalog, &["gone".to_owned()]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "Remove missing application");
}

#[test]
fn groups_are_separated_once_and_empty_groups_drop_out() {
    let row = |label: &str| MenuEntry::plain(label, MenuAction::Activate(1));
    let rows = grouped([
        vec![row("a")],
        Vec::new(),
        vec![row("b"), row("c")],
        Vec::new(),
    ]);
    let kinds: Vec<Kind> = rows.iter().map(MenuEntry::kind).collect();
    assert_eq!(
        kinds,
        [Kind::Action, Kind::Separator, Kind::Action, Kind::Action]
    );
    assert_eq!(grouped([Vec::new(), Vec::new()]).len(), 0);
}

#[test]
fn the_taskbar_menu_offers_display_settings_when_installed() {
    let preferences = Preferences::default();
    let without = taskbar_menu_rows(
        &strings(),
        &preferences,
        &crate::model::catalog::test_catalog(&[]),
    );
    assert!(without.iter().all(|row| row.label != "Display settings"));
    let catalog =
        crate::model::catalog::test_catalog(&[(DISPLAY_SETTINGS, "Display settings", None)]);
    let rows = taskbar_menu_rows(&strings(), &preferences, &catalog);
    let kinds: Vec<Kind> = rows.iter().map(MenuEntry::kind).collect();
    assert_eq!(kinds, [Kind::Toggle(false), Kind::Separator, Kind::Action]);
    let last = rows.last().expect("a row");
    assert_eq!(last.label, "Display settings");
    assert_eq!(
        last.action,
        Some(MenuAction::Launch(DISPLAY_SETTINGS.to_owned()))
    );
}

#[test]
fn setting_rows_tick_what_is_on_and_toggling_flips_it() {
    let strings = strings();
    let mut preferences = Preferences::default();
    let row = MenuEntry::setting(Setting::CompactTaskbar, &strings, &preferences);
    assert_eq!(row.kind(), Kind::Toggle(false));
    assert_eq!(row.label, "Compact taskbar");
    assert_eq!(
        row.action,
        Some(MenuAction::Toggle(Setting::CompactTaskbar))
    );
    Setting::CompactTaskbar.set(&mut preferences, true);
    assert!(preferences.compact_taskbar);
    let row = MenuEntry::setting(Setting::CompactTaskbar, &strings, &preferences);
    assert_eq!(row.kind(), Kind::Toggle(true));
}

#[test]
fn choosing_a_radio_row_turns_off_only_its_own_group() {
    let radio = |id: i32, on: bool| MenuEntry {
        toggled: Some(on),
        ..MenuEntry::plain(
            format!("Choice {id}"),
            MenuAction::TrayMenuItem {
                address: ":1.2/item".into(),
                id,
                radio: true,
            },
        )
    };
    let check = MenuEntry {
        toggled: Some(true),
        ..MenuEntry::plain(
            "Check",
            MenuAction::TrayMenuItem {
                address: ":1.2/item".into(),
                id: 9,
                radio: false,
            },
        )
    };
    let mut rows = vec![
        radio(1, true),
        MenuEntry::separator(),
        radio(2, true),
        radio(3, false),
        check,
        MenuEntry::separator(),
        radio(4, true),
    ];
    choose_radio(&mut rows, 3);
    let toggled: Vec<_> = rows.iter().map(|row| row.toggled).collect();
    assert_eq!(
        toggled,
        [
            Some(true),
            None,
            Some(false),
            Some(true),
            Some(true),
            None,
            Some(true)
        ]
    );
}

#[test]
fn the_last_page_starts_on_a_row_and_fits_the_remaining_windows() {
    assert_eq!(last_page_start(1, 1, 1), 0);
    assert_eq!(last_page_start(2, 2, 2), 0);
    assert_eq!(last_page_start(3, 2, 2), 2);
    assert_eq!(last_page_start(7, 3, 6), 3);
}

#[test]
fn rounded_input_regions_stay_inside_the_panel_and_clip_the_corners() {
    let panel = Rect::new(24, 24, 300, 200);
    let region = rounded_rect_region(panel, 10);
    assert_eq!(region.len(), 21);
    for rect in &region {
        assert!(rect.x >= 24 && rect.y >= 24);
        assert!(rect.right() <= 324);
        assert!(rect.bottom() <= 224);
    }
    let top_row = &region[0];
    assert!(top_row.x > 24, "the corner is clipped");
    assert!(top_row.width < 300);
    assert_eq!(region.last().map(|rect| rect.width), Some(300));
    assert_eq!(rounded_rect_region(panel, 0).len(), 1);
}
