//! Keep the `RandR` primary output on the desktop's primary one, which need not be at the X11
//! origin, and announce work area changes to X11 clients that only re-read `_NET_WORKAREA` after a `RandR`
//! event. Steam's display manager (`vgui2_s.so`) is one: it listens for `RandR` notifications but
//! not for root property changes, so its popups keep the work area they saw at startup.
//!
//! The announcement switches the `RandR` primary output away and back, which makes the X server
//! send `RRScreenChangeNotify` and `RROutputChangeNotify` while leaving the layout as it was.
//! It runs on its own thread and X connection because it needs replies, and Xwayland can be
//! waiting on the compositor while it answers.
use anyhow::{Context, Result};
use smithay::reexports::x11rb::{
    self,
    connection::Connection,
    protocol::{randr::ConnectionExt as _, xproto::Window},
    rust_connection::RustConnection,
};
use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

/// Changes that arrive this close together become one announcement.
const COALESCE: Duration = Duration::from_millis(150);

pub(super) struct ScreenChange {
    sender: Sender<Option<String>>,
}

impl ScreenChange {
    /// Starts the announcing thread. It connects on its first announcement and ends when this
    /// handle is dropped or the X server goes away.
    pub(super) fn spawn(display_number: u32) -> Result<Self> {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("x11-screen-change".into())
            .spawn(move || run(display_number, &receiver))
            .context("spawn X11 screen change thread")?;
        Ok(Self { sender })
    }

    /// Queues one announcement that leaves the output named `primary` as the primary one, or the
    /// current primary without a name. Never blocks.
    pub(super) fn announce(&self, primary: Option<String>) {
        // A closed channel means the thread lost its X connection; nothing is left to tell.
        let _ = self.sender.send(primary);
    }
}

fn run(display_number: u32, receiver: &Receiver<Option<String>>) {
    let mut connection = None;
    while let Ok(mut name) = receiver.recv() {
        thread::sleep(COALESCE);
        while let Ok(newer) = receiver.try_recv() {
            name = newer;
        }
        if connection.is_none() {
            match connect(display_number) {
                Ok(opened) => connection = Some(opened),
                Err(error) => {
                    tracing::warn!(?error, "connect for X11 screen change announcements");
                    return;
                }
            }
        }
        let Some((connection, root)) = &connection else {
            return;
        };
        if let Err(error) = pulse_primary(connection, *root, name.as_deref()) {
            tracing::warn!(?error, "announce X11 work area change");
            return;
        }
    }
}

fn connect(display_number: u32) -> Result<(RustConnection, Window)> {
    let (connection, screen) = x11rb::connect(Some(&format!(":{display_number}")))
        .context("connect to private X server")?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .context("X11 screen missing")?
        .root;
    connection
        .randr_query_version(1, 3)?
        .reply()
        .context("negotiate RandR 1.3")?;
    Ok((connection, root))
}

/// Takes the primary output away and makes the output called `name` primary, or the current one
/// again. The X server reports each change, and clients that refresh their display list on it
/// read the new work area.
fn pulse_primary(connection: &RustConnection, root: Window, name: Option<&str>) -> Result<()> {
    let current = connection.randr_get_output_primary(root)?.reply()?.output;
    let named = match name {
        Some(name) => active_output(connection, root, Some(name))?,
        None => None,
    };
    let primary = named.unwrap_or(current);
    let away = if primary == x11rb::NONE {
        let Some(output) = active_output(connection, root, None)? else {
            return Ok(());
        };
        output
    } else {
        x11rb::NONE
    };
    connection.randr_set_output_primary(root, away)?;
    connection
        .randr_set_output_primary(root, primary)?
        .check()
        .context("set RandR primary output")?;
    Ok(())
}

/// The first output that drives a CRTC and is called `name`, if one is given.
fn active_output(
    connection: &RustConnection,
    root: Window,
    name: Option<&str>,
) -> Result<Option<u32>> {
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    for output in resources.outputs {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.crtc != x11rb::NONE && name.is_none_or(|name| info.name == name.as_bytes()) {
            return Ok(Some(output));
        }
    }
    Ok(None)
}
