//! The look `shell.toml` asks for, which the compositor's dialogs and the overview follow.
use crate::state::State;
use floaters_ui::appearance::Appearance;
use smithay::reexports::calloop::channel;
use std::sync::mpsc;
use thornyui::{Rgba, rgba};

/// The appearance that `shell.toml` names, read on a worker thread so input never waits for the
/// disk.
#[derive(Default)]
pub(crate) struct ShellLook {
    appearance: Appearance,
    /// Wakes the worker; `None` keeps the default look.
    refresh: Option<mpsc::SyncSender<()>>,
}

impl ShellLook {
    pub(crate) fn appearance(&self) -> Appearance {
        self.appearance
    }

    /// Reads `shell.toml` again. A changed look shows as soon as it arrives.
    pub(crate) fn refresh(&self) {
        if let Some(refresh) = &self.refresh {
            // A full queue already has a read coming, and a worker that is gone logged why.
            let _ = refresh.try_send(());
        }
    }
}

/// The opaque accent of `appearance`.
pub(crate) fn accent(appearance: Appearance) -> Rgba {
    rgba(appearance.accent << 8 | 0xff)
}

impl State {
    /// Starts the worker that reads the look, now and whenever something that follows it appears.
    /// It ends with the compositor's state.
    pub(crate) fn follow_shell_look(&mut self) {
        let (refresh, requests) = mpsc::sync_channel(1);
        let (results, looks) = channel::channel();
        let inserted = self
            .handle
            .insert_source(looks, |event, (), state: &mut Self| {
                if let channel::Event::Msg(appearance) = event {
                    state.set_shell_look(appearance);
                }
            });
        if let Err(error) = inserted {
            tracing::warn!(error = %error.error, "receive the shell's look");
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("shell look".into())
            .spawn(move || {
                while requests.recv().is_ok() {
                    if results.send(Appearance::load()).is_err() {
                        break;
                    }
                }
            });
        match spawned {
            Ok(_) => {
                self.look.refresh = Some(refresh);
                self.look.refresh();
            }
            Err(error) => tracing::warn!(%error, "start the reader of the shell's look"),
        }
    }

    fn set_shell_look(&mut self, appearance: Appearance) {
        if self.look.appearance == appearance {
            return;
        }
        self.look.appearance = appearance;
        self.overview.set_accent(accent(appearance));
        if let Some(prompt) = &mut self.recovery_prompt {
            prompt.dialog.set_appearance(appearance);
        }
        self.recentre_prompt();
        if let Some(card) = &mut self.confirm {
            card.set_appearance(appearance);
        }
        self.session_lock.set_notice_appearance(appearance);
        self.request_redraw();
    }
}
