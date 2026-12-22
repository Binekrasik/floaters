//! The notification area: `StatusNotifierItem` icons beside the clock, most of them in a drawer
//! that opens from a chevron.
//!
//! [`host`] talks to applications over D-Bus on its own thread and reports each item as a
//! [`TrayItem`]. The shell keeps the items in arrival order and splits them with [`arrange`]:
//! icons pinned in `shell.toml` sit on the taskbar in pin order, the rest go in the drawer in
//! the saved drawer order. Passive items, which ask not to be shown, appear in neither.
pub(crate) mod host;
pub(crate) mod view;

use std::sync::Arc;
use thornyui::Image;

/// Side, in physical pixels, of the image an application's own pixels are scaled to. Twice the
/// icon's logical size, so it stays sharp at scale 2 and averages cleanly at scale 1.
pub(crate) const PIXMAP_SIZE: u32 = 32;

/// How an item is drawn.
#[derive(Clone, Debug)]
pub(crate) enum TrayIcon {
    /// A themed icon name or an absolute file path, for the shell's icon loader.
    Named(String),
    /// Pixels the application sent, scaled to [`PIXMAP_SIZE`].
    Pixmap(Arc<Image>),
    /// Nothing to draw; the shell shows its fallback icon.
    None,
}

/// What an item says about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayStatus {
    /// Nothing to report; the item is not shown.
    Passive,
    Active,
    /// The item wants attention and shows its attention icon.
    NeedsAttention,
}

/// One application's icon.
#[derive(Clone, Debug)]
pub(crate) struct TrayItem {
    /// Bus name and object path, unique while the item lives.
    pub(crate) address: String,
    /// The identity pins and the drawer order remember, from [`tray_key`].
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) tooltip: String,
    pub(crate) icon: TrayIcon,
    pub(crate) status: TrayStatus,
    /// Whether the item exports a menu.
    pub(crate) has_menu: bool,
    /// Whether a primary click shows the menu instead of activating the item.
    pub(crate) item_is_menu: bool,
}

impl TrayItem {
    pub(crate) fn shown(&self) -> bool {
        self.status != TrayStatus::Passive
    }

    /// The text for the item's tooltip and accessible name.
    pub(crate) fn label(&self) -> &str {
        if self.tooltip.is_empty() {
            &self.title
        } else {
            &self.tooltip
        }
    }
}

/// One row of an item's exported menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuNode {
    pub(crate) id: i32,
    pub(crate) label: String,
    pub(crate) enabled: bool,
    /// Whether a check or radio row is on; `None` for other rows.
    pub(crate) toggle: Option<bool>,
    /// Whether the row is one choice of a group, which a click turns on rather than flips.
    pub(crate) radio: bool,
    pub(crate) separator: bool,
    pub(crate) children: Vec<MenuNode>,
}

/// What the D-Bus thread reports.
#[derive(Debug)]
pub(crate) enum TrayEvent {
    /// A new item, or new properties of a known one, matched by address.
    Item(Box<TrayItem>),
    /// The item at this address went away.
    Removed(String),
    /// The menu asked for with `token`.
    Menu {
        address: String,
        token: u64,
        nodes: Vec<MenuNode>,
    },
}

/// What the shell asks of an item. Coordinates are desktop pixels, which items use to place
/// windows of their own.
#[derive(Debug)]
pub(crate) enum TrayRequest {
    Activate { address: String, x: i32, y: i32 },
    SecondaryActivate { address: String, x: i32, y: i32 },
    Scroll { address: String, delta: i32 },
    Menu { address: String, token: u64 },
    MenuClicked { address: String, id: i32 },
}

/// The identity pins and the drawer order remember for an item.
///
/// Usually the item's `Id`. Chromium and Electron number their icons instead
/// (`chrome_status_icon_1`), so those, and items without an `Id`, go by their title.
pub(crate) fn tray_key(id: &str, title: &str) -> String {
    let generic = id.is_empty() || id.starts_with("chrome_status_icon");
    let key = if generic && !title.is_empty() {
        title
    } else {
        id
    };
    key.chars()
        .filter(|character| !character.is_control())
        .take(crate::model::preferences::MAX_NAME_LENGTH)
        .collect()
}

/// The shown items split into the taskbar's, in pin order, and the drawer's, in drawer order.
/// Items the drawer order does not list follow it in the order they appeared.
pub(crate) fn arrange<'a>(
    items: &'a [TrayItem],
    pins: &[String],
    order: &[String],
) -> (Vec<&'a TrayItem>, Vec<&'a TrayItem>) {
    let shown = || items.iter().filter(|item| item.shown());
    let pinned = pins
        .iter()
        .filter_map(|key| shown().find(|item| &item.key == key))
        .collect();
    let mut drawer: Vec<&TrayItem> = shown().filter(|item| !pins.contains(&item.key)).collect();
    drawer.sort_by_key(|item| {
        order
            .iter()
            .position(|key| *key == item.key)
            .unwrap_or(order.len())
    });
    (pinned, drawer)
}

/// Moves `key` in `list` to just before `before`, or to the end when `before` is `None` or not
/// listed. Keys stay unique.
pub(crate) fn place(list: &mut Vec<String>, key: &str, before: Option<&str>) {
    list.retain(|candidate| candidate != key);
    let index = before
        .and_then(|before| list.iter().position(|candidate| candidate == before))
        .unwrap_or(list.len());
    list.insert(index, key.to_owned());
    list.truncate(crate::model::preferences::MAX_TRAY_ITEMS);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str, status: TrayStatus) -> TrayItem {
        TrayItem {
            address: format!(":1.1/{key}"),
            key: key.to_owned(),
            title: key.to_owned(),
            tooltip: String::new(),
            icon: TrayIcon::None,
            status,
            has_menu: false,
            item_is_menu: false,
        }
    }

    fn keys(items: &[&TrayItem]) -> Vec<String> {
        items.iter().map(|item| item.key.clone()).collect()
    }

    #[test]
    fn pins_go_on_the_taskbar_in_pin_order_and_the_rest_in_drawer_order() {
        let items = [
            item("a", TrayStatus::Active),
            item("b", TrayStatus::Active),
            item("c", TrayStatus::NeedsAttention),
            item("d", TrayStatus::Active),
            item("hidden", TrayStatus::Passive),
        ];
        let pins = ["c".to_owned(), "gone".to_owned(), "a".to_owned()];
        let order = ["d".to_owned(), "hidden".to_owned()];
        let (pinned, drawer) = arrange(&items, &pins, &order);
        assert_eq!(keys(&pinned), ["c", "a"]);
        assert_eq!(
            keys(&drawer),
            ["d", "b"],
            "unlisted icons follow in arrival order"
        );
    }

    #[test]
    fn placing_moves_a_key_before_another_or_to_the_end() {
        let mut list = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        place(&mut list, "c", Some("a"));
        assert_eq!(list, ["c", "a", "b"]);
        place(&mut list, "c", None);
        assert_eq!(list, ["a", "b", "c"]);
        place(&mut list, "new", Some("b"));
        assert_eq!(list, ["a", "new", "b", "c"]);
        place(&mut list, "a", Some("missing"));
        assert_eq!(list, ["new", "b", "c", "a"]);
    }

    #[test]
    fn numbered_chromium_icons_go_by_their_title() {
        assert_eq!(tray_key("steam", "Steam"), "steam");
        assert_eq!(tray_key("chrome_status_icon_1", "Discord"), "Discord");
        assert_eq!(tray_key("", "Title"), "Title");
        assert_eq!(tray_key("chrome_status_icon_1", ""), "chrome_status_icon_1");
    }
}
