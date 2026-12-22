//! Publish session cursor and DPI defaults on the private X server. Clients read them when they
//! start, so they go out before the first client connects and again when the X11 scale changes.
//!
//! X11 coordinates are physical pixels at the X11 scale (see the `xwayland` module), so the
//! cursor size and the DPI are multiplied by it. Toolkits that follow `Xft.dpi` (Xft fonts, Qt)
//! or `Xft/DPI` (GTK) draw their text at that scale.
use crate::config::schema::Scale;
use anyhow::{Context, Result};
use smithay::{
    reexports::x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, PropMode},
        wrapper::ConnectionExt,
    },
    xwayland::{X11Wm, xwm::settings::Value},
};

/// The DPI X11 assumes at scale 1.
const BASE_DPI: u32 = 96;

pub(super) fn publish(
    wm: &mut X11Wm,
    display_number: u32,
    cursor: &crate::cursor::ThemedCursor,
    scale: Scale,
) -> Result<()> {
    let settings = &cursor.settings;
    let cursor_size = scaled(settings.size, scale);
    let dpi = scaled(BASE_DPI, scale);
    wm.set_xsettings(
        [
            (
                "Gtk/CursorThemeName".into(),
                Value::String(settings.name.clone()),
            ),
            (
                "Gtk/CursorThemeSize".into(),
                Value::Integer(i32::try_from(cursor_size).context("cursor size fits i32")?),
            ),
            // XSETTINGS carries the DPI in 1/1024 units.
            (
                "Xft/DPI".into(),
                Value::Integer(i32::try_from(dpi * 1024).context("DPI fits i32")?),
            ),
        ]
        .into_iter(),
    )
    .context("set XSETTINGS")?;
    cursor
        .set_x11_cursor(wm, cursor_size)
        .context("set X11 root cursor")?;

    let (connection, screen) =
        smithay::reexports::x11rb::connect(Some(&format!(":{display_number}")))
            .context("connect to private X server for X resources")?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .context("X11 screen missing")?
        .root;
    let resources = format!(
        "Xcursor.theme:\t{}\nXcursor.size:\t{cursor_size}\nXft.dpi:\t{dpi}\n",
        settings.name.replace('\\', "\\\\"),
    );
    connection
        .change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            resources.as_bytes(),
        )?
        .check()
        .context("set X resources")?;
    connection.flush().context("flush X defaults")?;
    Ok(())
}

/// `value` at `scale`, rounded to the nearest whole number.
fn scaled(value: u32, scale: Scale) -> u32 {
    let units = u64::from(value) * u64::from(scale.units());
    u32::try_from(units.saturating_add(60) / 120).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_round_to_the_nearest_whole_value() {
        let scale = |units| Scale::from_units(units).expect("valid scale");
        assert_eq!(scaled(96, scale(144)), 115);
        assert_eq!(scaled(24, scale(144)), 29);
        assert_eq!(scaled(96, scale(120)), 96);
        assert_eq!(scaled(96, scale(180)), 144);
    }
}
