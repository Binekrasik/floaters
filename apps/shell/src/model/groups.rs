//! Turns the desktop snapshot and pins into the taskbar's application groups.
//!
//! Decides only what exists and its order; layout and input live elsewhere. Pure over its inputs.
use crate::model::{
    catalog::Catalog,
    identity::{self, Identity},
};
use floaters_ipc::{Snapshot, Window};
use std::collections::{HashMap, HashSet};

/// A group's stable identity across snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GroupKey {
    Desktop(String),
    AppId(String),
    Window(u64),
}

/// One taskbar button's worth of windows and metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about one button"
)]
pub(crate) struct TaskGroup {
    pub(crate) key: GroupKey,
    /// Desktop entry, when the group has one.
    pub(crate) desktop_id: Option<String>,
    pub(crate) name: String,
    /// Key for the icon cache: the desktop entry's icon or the window's app ID.
    pub(crate) icon: String,
    /// Windows in first-opened order; minimized windows stay in their group.
    pub(crate) windows: Vec<u64>,
    pub(crate) pinned: bool,
    /// Whether the group holds the focused, unminimized window.
    pub(crate) focused: bool,
    /// A launch is in flight and no new window has arrived yet.
    pub(crate) pending: bool,
    /// A pinned entry whose desktop file is gone.
    pub(crate) missing_entry: bool,
}

/// Inputs to [`build`].
pub(crate) struct GroupSource<'a> {
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) catalog: &'a Catalog,
    pub(crate) pins: &'a [String],
    /// Limit to windows on this output; `None` shows every output's windows.
    pub(crate) output: Option<u32>,
    /// Desktop IDs of launches still waiting for a window.
    pub(crate) pending: &'a HashSet<String>,
}

fn key_of(identity: &Identity) -> GroupKey {
    match identity {
        Identity::Desktop(id) => GroupKey::Desktop(id.clone()),
        Identity::AppId(id) => GroupKey::AppId(id.clone()),
        Identity::Window(id) => GroupKey::Window(*id),
    }
}

fn window_label(window: &Window) -> &str {
    if window.title.is_empty() {
        &window.app_id
    } else {
        &window.title
    }
}

/// Builds the taskbar's groups: pinned first in pin order, then unpinned in first-opened order.
pub(crate) fn build(source: &GroupSource<'_>) -> Vec<TaskGroup> {
    let snapshot = source.snapshot;
    let mut windows: Vec<&Window> = snapshot
        .windows
        .iter()
        .filter(|window| {
            window.workspace == snapshot.workspace
                && source.output.is_none_or(|output| window.output == output)
        })
        .collect();
    windows.sort_by_key(|window| window.id);
    let identities: HashMap<u64, Identity> = windows
        .iter()
        .map(|window| {
            (
                window.id,
                identity::resolve(source.catalog, window.id, &window.app_id),
            )
        })
        .collect();
    let mut groups: Vec<TaskGroup> = source
        .pins
        .iter()
        .map(|desktop_id| {
            let application = source.catalog.find(desktop_id);
            TaskGroup {
                key: GroupKey::Desktop(desktop_id.clone()),
                desktop_id: Some(desktop_id.clone()),
                name: application.map_or_else(|| desktop_id.clone(), |app| app.name.clone()),
                icon: application
                    .and_then(|app| app.icon.clone())
                    .unwrap_or_else(|| desktop_id.clone()),
                windows: Vec::new(),
                pinned: true,
                focused: false,
                pending: source.pending.contains(desktop_id),
                missing_entry: application.is_none() && !source.catalog.applications().is_empty(),
            }
        })
        .collect();
    let mut index_of: HashMap<GroupKey, usize> = groups
        .iter()
        .enumerate()
        .map(|(index, group)| (group.key.clone(), index))
        .collect();
    for window in windows {
        let identity = &identities[&window.id];
        let key = key_of(identity);
        let index = *index_of.entry(key.clone()).or_insert_with(|| {
            groups.push(new_running_group(source, identity, key.clone(), window));
            groups.len() - 1
        });
        let group = &mut groups[index];
        if (window.icon_name.is_some() || window.icon_path.is_some())
            && !group_has_window_icon(&group.icon)
        {
            let desktop_icon = group
                .desktop_id
                .as_deref()
                .and_then(|id| source.catalog.find(id))
                .and_then(|app| app.icon.as_deref());
            if !group.pinned || desktop_icon.is_none() {
                group.icon = crate::switcher::icons::window_icon(window, desktop_icon);
            }
        }
        group.windows.push(window.id);
        if snapshot.focused == Some(window.id) && !window.minimized {
            group.focused = true;
        }
    }
    groups
}

fn group_has_window_icon(icon: &str) -> bool {
    icon.contains('\0') || std::path::Path::new(icon).is_absolute()
}

fn new_running_group(
    source: &GroupSource<'_>,
    identity: &Identity,
    key: GroupKey,
    window: &Window,
) -> TaskGroup {
    let application = match identity {
        Identity::Desktop(id) => source.catalog.find(id),
        Identity::AppId(_) | Identity::Window(_) => None,
    };
    let desktop_icon = application.and_then(|app| app.icon.as_deref());
    TaskGroup {
        key,
        desktop_id: application.map(|app| app.id.clone()),
        name: application.map_or_else(|| window_label(window).to_owned(), |app| app.name.clone()),
        icon: crate::switcher::icons::window_icon(window, desktop_icon),
        windows: Vec::new(),
        pinned: false,
        focused: false,
        pending: false,
        missing_entry: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::catalog;

    fn catalog() -> Catalog {
        catalog::test_catalog(&[
            ("org.gnome.Calculator", "Calculator", None),
            ("firefox", "Firefox", Some("firefox-esr")),
            ("wine-a", "Wine A", Some("Wine")),
            ("wine-b", "Wine B", Some("Wine")),
        ])
    }

    fn snapshot(windows: &[(u64, &str, u32, u32, bool)], focused: Option<u64>) -> Snapshot {
        let windows = windows
            .iter()
            .map(|(id, app_id, workspace, output, minimized)| Window {
                id: *id,
                title: format!("Window {id}"),
                app_id: (*app_id).to_owned(),
                workspace: *workspace,
                output: *output,
                geometry: [0, 0, 1, 1],
                minimized: *minimized,
                placement: "floating".to_owned(),
                always_on_top: false,
                icon_name: None,
                icon_path: None,
                pid: None,
            })
            .collect();
        Snapshot {
            workspace: 0,
            workspaces: vec![0],
            overview: false,
            animating: false,
            focused,
            windows,
            outputs: Vec::new(),
            layers: Vec::new(),
            switcher: None,
            next_switcher: None,
            next_switcher_reverse: None,
            keyboard: floaters_ipc::KeyboardLayouts::default(),
            shell: floaters_ipc::ShellIntegration::default(),
        }
    }

    fn groups(
        snapshot: &Snapshot,
        catalog: &Catalog,
        pins: &[&str],
        output: Option<u32>,
    ) -> Vec<TaskGroup> {
        let pins: Vec<String> = pins.iter().map(|pin| (*pin).to_owned()).collect();
        build(&GroupSource {
            snapshot,
            catalog,
            pins: &pins,
            output,
            pending: &HashSet::new(),
        })
    }

    #[test]
    fn pinned_keep_their_order_and_unpinned_follow_first_opened() {
        let catalog = catalog();
        let snap = snapshot(
            &[
                (5, "firefox", 0, 1, false),
                (2, "unknown", 0, 1, false),
                (9, "org.gnome.Calculator", 0, 1, false),
            ],
            Some(9),
        );
        let groups = groups(&snap, &catalog, &["org.gnome.Calculator", "firefox"], None);
        let keys: Vec<_> = groups.iter().map(|g| g.key.clone()).collect();
        assert_eq!(
            keys,
            [
                GroupKey::Desktop("org.gnome.Calculator".into()),
                GroupKey::Desktop("firefox".into()),
                GroupKey::AppId("unknown".into()),
            ]
        );
        assert_eq!(groups[0].windows, [9]);
        assert!(groups[0].focused);
        assert_eq!(groups[1].windows, [5]);
        assert_eq!(groups[2].windows, [2]);
        assert!(!groups[2].pinned);
    }

    #[test]
    fn multiple_windows_group_while_ambiguous_and_empty_identities_stay_separate() {
        let catalog = catalog();
        let snap = snapshot(
            &[
                (1, "firefox-esr", 0, 1, false),
                (2, "FIREFOX", 0, 1, true),
                (3, "Wine", 0, 1, false),
                (4, "Wine", 0, 1, false),
                (5, "", 0, 1, false),
                (6, "", 0, 1, false),
            ],
            Some(2),
        );
        let groups = groups(&snap, &catalog, &[], None);
        assert_eq!(groups.len(), 5);
        assert_eq!(
            groups[0].windows,
            [1, 2],
            "X11 class and native ID share one group"
        );
        assert!(
            !groups[0].focused,
            "a minimized focus does not mark the group active"
        );
        assert_eq!(groups[1].windows, [3]);
        assert_eq!(groups[2].windows, [4]);
        assert_eq!(groups[3].key, GroupKey::Window(5));
    }

    #[test]
    fn scope_filters_by_output_and_workspace_while_pins_appear_everywhere() {
        let catalog = catalog();
        let snap = snapshot(
            &[
                (1, "firefox", 0, 1, false),
                (2, "firefox", 0, 2, false),
                (3, "firefox", 1, 1, false),
            ],
            None,
        );
        let one = groups(&snap, &catalog, &["org.gnome.Calculator"], Some(1));
        assert_eq!(one.len(), 2);
        assert_eq!(one[1].windows, [1]);
        let all = groups(&snap, &catalog, &[], None);
        assert_eq!(all[0].windows, [1, 2]);
        let other = groups(&snap, &catalog, &["org.gnome.Calculator"], Some(2));
        assert_eq!(other[0].windows, Vec::<u64>::new());
        assert_eq!(other[1].windows, [2]);
    }

    #[test]
    fn a_missing_pin_stays_identifiable_and_a_pending_launch_is_marked() {
        let catalog = catalog();
        let snap = snapshot(&[], None);
        let pins = ["gone-app".to_owned(), "firefox".to_owned()];
        let pending: HashSet<String> = ["firefox".to_owned()].into_iter().collect();
        let groups = build(&GroupSource {
            snapshot: &snap,
            catalog: &catalog,
            pins: &pins,
            output: None,
            pending: &pending,
        });
        assert!(groups[0].missing_entry);
        assert_eq!(groups[0].name, "gone-app");
        assert!(groups[1].pending);
        assert!(!groups[1].missing_entry);
    }

    #[test]
    fn toplevel_icon_supplies_taskbar_group_icon_for_unpinned_and_iconless_pinned_apps() {
        let catalog = catalog();
        let mut snap = snapshot(
            &[
                (1, "com.mojang.minecraft", 0, 1, false),
                (2, "org.gnome.Calculator", 0, 1, false),
            ],
            Some(1),
        );
        snap.windows[0].icon_path = Some("/run/user/1000/floaters/icons/grass.png".to_owned());
        snap.windows[1].icon_path = Some("/run/user/1000/floaters/icons/calc.png".to_owned());
        let built = groups(&snap, &catalog, &["org.gnome.Calculator"], None);
        assert_eq!(
            built[0].icon, "/run/user/1000/floaters/icons/calc.png\0org.gnome.Calculator",
            "pinned group without a desktop icon adopts the running window's toplevel icon"
        );
        assert_eq!(
            built[1].icon, "/run/user/1000/floaters/icons/grass.png\0com.mojang.minecraft",
            "unpinned app without a desktop file uses its compositor-cached toplevel icon"
        );
    }
}
