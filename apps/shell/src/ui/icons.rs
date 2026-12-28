//! The shell's menu and status icons.
//!
//! Most icons follow [`thornyui::menu`]'s icon style: a 16-unit SVG of 1-unit outlines with round
//! caps and joins. Axis-aligned strokes sit on half units, so they cover whole pixels at 16
//! logical pixels and scale 1 or 2.
//!
//! The status area's icons are Material Symbols Rounded (Apache License 2.0,
//! `assets/icons/LICENSE-material-symbols.txt`), instances of the variable font at optical size 20.
//! Each has the weight that makes its strokes about 1.3 units wide at the size it is drawn: 350
//! for the speaker, 325 for the battery, 100 for Wi-Fi, 400 for the
//! hotspot and 450 for the other network and Bluetooth icons. The view boxes make the icons about as tall as the
//! microphone, or as wide as the speaker with both waves. The two microphones are redrawn after
//! Material's with a larger capsule, which makes it as heavy as the speaker's cone beside it.
//!
//! Path ids tell [`crate::ui::symbol`], which keeps the icons sharp at any scale in the taskbar and
//! the sound popups, what a path is for:
//!
//! - The speaker has the same cone at every volume, with the waves and the cross as `badge`s.
//! - The muted microphone has the whole one, transparent, to take its place on the pixel grid from,
//!   so muting doesn't move it, and what the slash leaves of it as the `cut`.
//! - A battery is 17.6 by 9 units with its paths split into the body, `level` and `badge`. The
//!   performance badge is `keyboard_double_arrow_up` at weight 700, reduced to fit the end of a
//!   shortened battery.
//! - The `dot`s of the wired, Wi-Fi and hotspot icons blink.
//! - A `sign` is the exclamation mark of `wifi_tethering_error` or the question mark of
//!   `globe_2_question` in the bottom right corner. It clears the body around it, so the body is
//!   the same with and without one.
//!
//! Wi-Fi is `android_wifi_3_bar`, whose bars are the dot and two arcs. The symbols have no fewer
//! bars, so the bars a weaker signal lacks are faint instead.
use thornyui::Icon;

macro_rules! icons {
    ($($(#[doc = $doc:literal])* $constant:ident = $name:literal;)*) => {
        $(
            $(#[doc = $doc])*
            pub(crate) const $constant: Icon = Icon::new($name, svg!($name));
        )*

        /// Every icon with its SVG.
        pub(crate) const ALL: &[(Icon, &[u8])] = &[$(($constant, svg!($name))),*];
    };
}

macro_rules! svg {
    ($name:literal) => {
        include_bytes!(concat!("../../assets/icons/", $name, ".svg"))
    };
}

icons! {
    /// Starts an application.
    LAUNCH = "launch";
    /// Opens display settings: a monitor on a stand.
    DISPLAY = "display";
    /// Opens another window of a running application.
    NEW_WINDOW = "new-window";
    /// Pins to the taskbar or Start.
    PIN = "pin";
    /// Removes a pin.
    UNPIN = "unpin";
    /// Minimizes a window.
    MINIMIZE = "minimize";
    /// Maximizes a window.
    MAXIMIZE = "maximize";
    /// Returns a maximized or tiled window to its floating size.
    RESTORE = "restore";
    /// Closes windows.
    CLOSE = "close";
    /// Keeps a window above the others: a window in front of another.
    ON_TOP = "on-top";
    /// Lists a group's windows.
    WINDOWS = "windows";
    /// Puts another application in a missing one's place.
    REPLACE = "replace";
    /// Removes an item for good.
    TRASH = "trash";
    /// Moves a tile.
    MOVE = "move";
    /// Renames a tile group.
    RENAME = "rename";
    /// Adds something new.
    PLUS = "plus";
    /// The taskbar's own settings.
    TASKBAR = "taskbar";
    /// An output that is muted or at 0 %.
    VOLUME_OFF = "volume-off";
    /// An output from 1 to 35 %.
    VOLUME_LOW = "volume-low";
    /// An output from 36 to 75 %.
    VOLUME_MEDIUM = "volume-medium";
    /// An output above 75 %.
    VOLUME_HIGH = "volume-high";
    /// A microphone that records.
    MICROPHONE = "microphone";
    /// A microphone that is muted or at 0 %.
    MICROPHONE_MUTED = "microphone-muted";
    /// A battery without a badge.
    BATTERY = "battery";
    /// A charging battery: a bolt.
    BATTERY_CHARGING = "battery-charging";
    /// A battery in the power saver profile: a plus.
    BATTERY_SAVER = "battery-saver";
    /// A battery in the performance profile: two chevrons pointing up.
    BATTERY_PERFORMANCE = "battery-performance";
    /// No network connection: a crossed out globe.
    NETWORK_NONE = "network-none";
    /// A wired connection.
    ETHERNET = "ethernet";
    /// A wired connection without internet access.
    ETHERNET_ALERT = "ethernet-alert";
    /// A wired connection behind a login page.
    ETHERNET_QUESTION = "ethernet-question";
    /// Wi-Fi with a weak signal.
    WIFI_1 = "wifi-1";
    /// Weak Wi-Fi without internet access.
    WIFI_1_ALERT = "wifi-1-alert";
    /// Weak Wi-Fi behind a login page.
    WIFI_1_QUESTION = "wifi-1-question";
    /// Wi-Fi with a fair signal.
    WIFI_2 = "wifi-2";
    /// Fair Wi-Fi without internet access.
    WIFI_2_ALERT = "wifi-2-alert";
    /// Fair Wi-Fi behind a login page.
    WIFI_2_QUESTION = "wifi-2-question";
    /// Wi-Fi with a good signal.
    WIFI_3 = "wifi-3";
    /// Good Wi-Fi without internet access.
    WIFI_3_ALERT = "wifi-3-alert";
    /// Good Wi-Fi behind a login page.
    WIFI_3_QUESTION = "wifi-3-question";
    /// A hotspot.
    HOTSPOT = "hotspot";
    /// A hotspot that failed or is blocked.
    HOTSPOT_ALERT = "hotspot-alert";
    /// Bluetooth that is off.
    BLUETOOTH_OFF = "bluetooth-off";
    /// Bluetooth without a connected device.
    BLUETOOTH = "bluetooth";
    /// Bluetooth with a connected device.
    BLUETOOTH_CONNECTED = "bluetooth-connected";
}

/// `icon`'s SVG, when it is one of the shell's icons.
pub(crate) fn svg(icon: Icon) -> Option<&'static [u8]> {
    ALL.iter()
        .find(|(candidate, _)| candidate.name() == icon.name())
        .map(|&(_, svg)| svg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thornyui::Glyphs;

    #[test]
    fn every_icon_rasterizes_with_visible_coverage() {
        let mut glyphs = Glyphs::new();
        for &(icon, _) in ALL {
            let mask = glyphs.icon(icon, 16).expect("a bundled icon parses");
            let covered = (0..16)
                .flat_map(|y| (0..16).map(move |x| (x, y)))
                .filter(|&(x, y)| mask.pixel(x, y).is_some_and(|pixel| pixel[3] > 0))
                .count();
            assert!(covered > 8, "{} draws something", icon.name());
        }
    }
}
