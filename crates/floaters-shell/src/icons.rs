//! The shell's menu and status icons.
//!
//! Every icon follows [`thornyui::menu`]'s icon style: a 16-unit SVG of 1-unit outlines with round
//! caps and joins. Axis-aligned strokes sit on half units, so they cover whole pixels at 16
//! logical pixels and scale 1 or 2.
use thornyui::Icon;

macro_rules! icon {
    ($name:literal) => {
        Icon::new(
            $name,
            include_bytes!(concat!("../assets/icons/", $name, ".svg")),
        )
    };
}

/// Starts an application.
pub(crate) const LAUNCH: Icon = icon!("launch");
/// Opens display settings: a monitor on a stand.
pub(crate) const DISPLAY: Icon = icon!("display");
/// Opens another window of a running application.
pub(crate) const NEW_WINDOW: Icon = icon!("new-window");
/// Pins to the taskbar or Start.
pub(crate) const PIN: Icon = icon!("pin");
/// Removes a pin.
pub(crate) const UNPIN: Icon = icon!("unpin");
/// Minimizes a window.
pub(crate) const MINIMIZE: Icon = icon!("minimize");
/// Maximizes a window.
pub(crate) const MAXIMIZE: Icon = icon!("maximize");
/// Restores a maximized window.
pub(crate) const RESTORE: Icon = icon!("restore");
/// Closes windows.
pub(crate) const CLOSE: Icon = icon!("close");
/// Keeps a window above the others: a window in front of another.
pub(crate) const ON_TOP: Icon = icon!("on-top");
/// Lists a group's windows.
pub(crate) const WINDOWS: Icon = icon!("windows");
/// Puts another application in a missing one's place.
pub(crate) const REPLACE: Icon = icon!("replace");
/// Removes an item for good.
pub(crate) const TRASH: Icon = icon!("trash");
/// Moves a tile.
pub(crate) const MOVE: Icon = icon!("move");
/// Renames a tile group.
pub(crate) const RENAME: Icon = icon!("rename");
/// Adds something new.
pub(crate) const PLUS: Icon = icon!("plus");
/// The taskbar's own settings.
pub(crate) const TASKBAR: Icon = icon!("taskbar");
/// An output that is muted or at 0 %.
pub(crate) const VOLUME_OFF: Icon = icon!("volume-off");
/// An output from 1 to 35 %.
pub(crate) const VOLUME_LOW: Icon = icon!("volume-low");
/// An output from 36 to 75 %.
pub(crate) const VOLUME_MEDIUM: Icon = icon!("volume-medium");
/// An output above 75 %.
pub(crate) const VOLUME_HIGH: Icon = icon!("volume-high");
/// A microphone that records.
pub(crate) const MICROPHONE: Icon = icon!("microphone");
/// A microphone that is muted or at 0 %.
pub(crate) const MICROPHONE_MUTED: Icon = icon!("microphone-muted");

#[cfg(test)]
mod tests {
    use super::*;
    use thornyui::Glyphs;

    #[test]
    fn every_icon_rasterizes_with_visible_coverage() {
        let mut glyphs = Glyphs::new();
        for icon in [
            LAUNCH,
            NEW_WINDOW,
            PIN,
            UNPIN,
            MINIMIZE,
            MAXIMIZE,
            RESTORE,
            CLOSE,
            ON_TOP,
            WINDOWS,
            REPLACE,
            TRASH,
            MOVE,
            RENAME,
            PLUS,
            TASKBAR,
            VOLUME_OFF,
            VOLUME_LOW,
            VOLUME_MEDIUM,
            VOLUME_HIGH,
            MICROPHONE,
            MICROPHONE_MUTED,
        ] {
            let mask = glyphs.icon(icon, 16).expect("a bundled icon parses");
            let covered = (0..16)
                .flat_map(|y| (0..16).map(move |x| (x, y)))
                .filter(|&(x, y)| mask.pixel(x, y).is_some_and(|pixel| pixel[3] > 0))
                .count();
            assert!(covered > 8, "{} draws something", icon.name());
        }
    }
}
