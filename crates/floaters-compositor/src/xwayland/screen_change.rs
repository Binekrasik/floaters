//! Announce work area changes to X11 clients that only re-read `_NET_WORKAREA` after a `RandR`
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
    sender: Sender<()>,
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

    /// Queues one announcement. Never blocks.
    pub(super) fn announce(&self) {
        // A closed channel means the thread lost its X connection; nothing is left to tell.
        let _ = self.sender.send(());
    }
}

fn run(display_number: u32, receiver: &Receiver<()>) {
    let mut connection = None;
    while receiver.recv().is_ok() {
        thread::sleep(COALESCE);
        while receiver.try_recv().is_ok() {}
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
        if let Err(error) = pulse_primary(connection, *root) {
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

/// Moves the primary output to another value and straight back. The X server reports each
/// change, and clients that refresh their display list on it read the new work area.
fn pulse_primary(connection: &RustConnection, root: Window) -> Result<()> {
    let primary = connection.randr_get_output_primary(root)?.reply()?.output;
    let away = if primary == x11rb::NONE {
        let Some(output) = active_output(connection, root)? else {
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
        .context("restore RandR primary output")?;
    Ok(())
}

/// The first output that drives a CRTC.
fn active_output(connection: &RustConnection, root: Window) -> Result<Option<u32>> {
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    for output in resources.outputs {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.crtc != x11rb::NONE {
            return Ok(Some(output));
        }
    }
    Ok(None)
}
