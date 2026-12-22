//! The shell's menu and status icons.
//!
//! Most icons follow [`thornyui::menu`]'s icon style: a 16-unit SVG of 1-unit outlines with round
//! caps and joins. Axis-aligned strokes sit on half units, so they cover whole pixels at 16
//! logical pixels and scale 1 or 2.
//!
//! The speaker, microphone and battery are Material Symbols Rounded (Apache License 2.0,
//! `assets/icons/LICENSE-material-symbols.txt`), instances of the variable font at optical size 20.
//! Each has the weight that makes its strokes about 1.3 units wide at the size it is drawn: 350
//! for the speaker, 400 for the microphone and 325 for the battery. The speaker has the same
//! cone at every volume, with the waves and the cross as separate badges, the microphone uses a wider view box so its height matches the
//! speaker and text, and a battery is 17.6 by 9 units with its paths split into the body, `level`
//! and `badge`. The performance badge is `keyboard_double_arrow_up` at weight 700, reduced to fit
//! the end of a shortened battery. Both the taskbar and the sound popups draw them through
//! [`crate::ui::symbol`], which keeps them sharp at any scale.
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
