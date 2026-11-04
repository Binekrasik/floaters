//! Publish session cursor defaults on the private X server before clients create their cursors.
use anyhow::{Context, Result};
use smithay::{
    reexports::x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, PropMode},
        wrapper::ConnectionExt,
    },
    xwayland::{X11Wm, xwm::settings::Value},
};

pub(super) fn configure(
    wm: &mut X11Wm,
    display_number: u32,
    cursor: &crate::cursor::ThemedCursor,
) -> Result<()> {
    let settings = &cursor.settings;
    wm.set_xsettings(
        [
            (
                "Gtk/CursorThemeName".into(),
                Value::String(settings.name.clone()),
            ),
            (
                "Gtk/CursorThemeSize".into(),
                Value::Integer(
                    i32::try_from(settings.size).expect("cursor size is bounded to 256"),
                ),
            ),
        ]
        .into_iter(),
    )
    .context("set cursor XSETTINGS")?;
    cursor.set_x11_cursor(wm).context("set X11 root cursor")?;

    let (connection, screen) =
        smithay::reexports::x11rb::connect(Some(&format!(":{display_number}")))
            .context("connect to private X server for cursor resources")?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .context("X11 screen missing")?
        .root;
    let resources = format!(
        "Xcursor.theme:\t{}\nXcursor.size:\t{}\n",
        settings.name.replace('\\', "\\\\"),
        settings.size,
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
        .context("set cursor X resources")?;
    connection.flush().context("flush cursor defaults")?;
    Ok(())
}
