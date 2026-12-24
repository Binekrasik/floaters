//! The shell's accent, which outlines the selected card and the current workspace.
use crate::state::State;
use floaters_ui::appearance::{Appearance, DEFAULT_ACCENT};
use smithay::reexports::calloop::channel;
use std::sync::mpsc;
use thornyui::{Rgba, rgba};

/// The accent that `shell.toml` names, read on a worker thread.
pub(super) struct Accent {
    pub(super) color: Rgba,
    /// Wakes the worker; `None` keeps the default accent.
    refresh: Option<mpsc::SyncSender<()>>,
}

/// The opaque color `0xRRGGBB`.
fn opaque(rgb: u32) -> Rgba {
    rgba(rgb << 8 | 0xff)
}

impl Default for Accent {
    fn default() -> Self {
        Self {
            color: opaque(DEFAULT_ACCENT),
            refresh: None,
        }
    }
}

impl Accent {
    /// Reads `shell.toml` again. A changed accent shows as soon as it arrives.
    pub(super) fn refresh(&self) {
        if let Some(refresh) = &self.refresh {
            // A full queue already has a read coming, and a worker that is gone logged why.
            let _ = refresh.try_send(());
        }
    }
}

impl State {
    /// Starts the worker that reads the accent, now and whenever the overview appears. It ends
    /// with the compositor's state.
    pub(crate) fn follow_shell_accent(&mut self) {
        let (refresh, requests) = mpsc::sync_channel(1);
        let (results, colors) = channel::channel();
        let inserted = self
            .handle
            .insert_source(colors, |event, (), state: &mut Self| {
                if let channel::Event::Msg(color) = event
                    && state.overview.accent.color != color
                {
                    state.overview.accent.color = color;
                    state.request_redraw();
                }
            });
        if let Err(error) = inserted {
            tracing::warn!(error = %error.error, "receive the shell's accent");
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("shell accent".into())
            .spawn(move || {
                while requests.recv().is_ok() {
                    if results.send(opaque(Appearance::load().accent)).is_err() {
                        break;
                    }
                }
            });
        match spawned {
            Ok(_) => {
                self.overview.accent.refresh = Some(refresh);
                self.overview.accent.refresh();
            }
            Err(error) => tracing::warn!(%error, "start the reader of the shell's accent"),
        }
    }
}
