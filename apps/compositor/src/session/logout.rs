//! Logging out: asks every window to close and waits for them behind a screen that lists the apps
//! still open.
//!
//! Apps answer a close request themselves, often by asking whether to save. Their questions come up
//! behind the screen, so "Cancel" gives the desktop back with whatever is still open, and the user
//! answers there and logs out again. "Exit anyway" kills the apps and ends the session at once. The
//! session ends by itself once no window is left.
//!
//! Clients without windows, such as the shell and background services, aren't waited for: they end
//! with their connection. Under uwsm the screen stays up while `uwsm stop` stops the session's
//! units; see [`crate::runtime::lifecycle`].
use crate::{
    overlays::{
        dialog::{Tone, View, action, arrangement},
        prompt::{Choice, PromptKind},
    },
    scene::icon_spec,
    state::State,
    window::{WindowSurface, title_bar},
};
use floaters_core::WindowId;
use smithay::reexports::{
    calloop::channel,
    rustix::process::{Pid, Signal, getpid, kill_process},
    wayland_server::{Resource, backend::ClientId},
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};
use thornyui::{FontWeight, Image, Theme};
use thornyui_widgets::{
    Element,
    widgets::{Align, container, hstack, image, scroll_view, text, vstack},
};

/// How long "Exit anyway" ignores input after the screen appears, so a double click on "Log out"
/// doesn't throw away unsaved work.
const ARM_DELAY: Duration = Duration::from_millis(500);
/// Side of an app's icon in logical pixels.
const ICON: f32 = 32.0;
/// Side of the picture loaded for it, enough for the largest output scale of 3.
const ICON_PIXELS: u32 = 96;
const ROW_HEIGHT: f32 = 44.0;
const ROW_GAP: f32 = 4.0;
/// Rows that show at once; the list scrolls past them.
const VISIBLE_ROWS: u8 = 5;

/// A session that is ending.
pub(crate) struct Logout {
    since: Instant,
    /// Set once no window is left and the session ends for good.
    ending: bool,
    /// What the desktop entries call the apps, by lowercase app ID, once they were read.
    names: HashMap<String, String>,
    /// What the screen lists.
    apps: Vec<App>,
}

impl Logout {
    #[cfg(test)]
    pub(crate) fn apps(&self) -> &[App] {
        &self.apps
    }

    /// Lets "Exit anyway" work at once.
    #[cfg(test)]
    pub(crate) fn arm(&mut self) {
        self.since -= ARM_DELAY;
    }

    pub(crate) fn is_ending(&self) -> bool {
        self.ending
    }
}

/// An app that still has windows.
#[derive(Clone, Debug)]
pub(crate) struct App {
    pub(crate) name: String,
    /// The window's title, or how many windows there are.
    pub(crate) detail: String,
    pub(crate) responding: bool,
    icon: Option<Arc<Image>>,
}

impl PartialEq for App {
    fn eq(&self, other: &Self) -> bool {
        let icon = |app: &Self| app.icon.as_ref().map(Arc::as_ptr);
        (&self.name, &self.detail, self.responding, icon(self))
            == (&other.name, &other.detail, other.responding, icon(other))
    }
}

/// A readable name for `app_id` without its desktop entry: the last part of a reversed domain
/// name, capitalized.
fn fallback_name(app_id: &str) -> String {
    let last = app_id
        .rsplit('.')
        .find(|part| !part.is_empty())
        .unwrap_or("Unknown app");
    let mut characters = last.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

/// The screen's dialog for `logout`.
pub(crate) fn view(logout: Option<&Logout>) -> View<Choice> {
    let apps = logout.map(|logout| logout.apps.clone()).unwrap_or_default();
    let ending = logout.is_some_and(Logout::is_ending);
    Box::new(move |theme| {
        let body = match (ending, apps.len()) {
            (true, _) | (_, 0) => "Ending the session…",
            (_, 1) => {
                "This app is still open. Cancel to go back and save your work, or exit anyway and \
                 lose what isn't saved."
            }
            _ => {
                "These apps are still open. Cancel to go back and save your work, or exit anyway \
                 and lose what isn't saved."
            }
        };
        let mut buttons = Vec::new();
        if !ending {
            buttons.push(action("Cancel", Tone::Plain, Choice::Dismiss));
        }
        buttons.push(action("Exit anyway", Tone::Destructive, Choice::Confirm));
        let list = (!apps.is_empty()).then(|| list(theme, &apps));
        arrangement(theme, "Logging out", body, list, buttons)
    })
}

fn list(theme: &Theme, apps: &[App]) -> Element<Choice> {
    let rows = vstack(apps.iter().map(|app| row(theme, app)))
        .spacing(ROW_GAP)
        .align(Align::Stretch);
    if apps.len() <= usize::from(VISIBLE_ROWS) {
        return rows.into();
    }
    // Half a row more shows that the list goes on.
    let height = (ROW_HEIGHT + ROW_GAP) * (f32::from(VISIBLE_ROWS) + 0.5);
    scroll_view(rows).height(theme.text(height)).into()
}

fn row(theme: &Theme, app: &App) -> Element<Choice> {
    let icon: Element<Choice> = match &app.icon {
        Some(icon) => image(Arc::clone(icon)).size(ICON, ICON).into(),
        None => container(text("")).width(ICON).height(ICON).into(),
    };
    let mut lines = vec![text(app.name.clone()).weight(FontWeight::SEMIBOLD).into()];
    let detail = if app.responding {
        (!app.detail.is_empty()).then(|| (app.detail.clone(), theme.text_secondary))
    } else {
        Some(("Not responding".to_owned(), theme.warning))
    };
    lines.extend(detail.map(|(detail, color)| text(detail).size(12.0).color(color).into()));
    container(
        hstack([icon, vstack(lines).spacing(1.0).into()])
            .spacing(12.0)
            .align(Align::Center),
    )
    .min_height(theme.text(ROW_HEIGHT))
    .align_y(Align::Center)
    .into()
}

impl State {
    /// Asks every app to close and ends the session once they have. Without open apps, or without
    /// an output to show them on, it ends at once.
    pub(crate) fn log_out(&mut self) {
        if self.logout.is_some() {
            return;
        }
        self.logout = Some(Logout {
            since: Instant::now(),
            ending: false,
            names: HashMap::new(),
            apps: Vec::new(),
        });
        let apps = self.open_apps();
        if let Some(logout) = &mut self.logout {
            logout.apps = apps;
        }
        if self.windows.is_empty() || !self.show_desktop_prompt(PromptKind::Logout) {
            self.recovery_prompt = None;
            self.finish_logout();
            return;
        }
        tracing::info!(windows = self.windows.len(), "logging out");
        self.name_open_apps();
        for window in self.windows.values() {
            window.surface.send_close();
        }
    }

    /// Ends the session now that nothing is left to wait for.
    fn finish_logout(&mut self) {
        if let Some(logout) = &mut self.logout {
            logout.ending = true;
        }
        self.show_logout();
        self.exit_session();
    }

    /// Kills every app and exits without waiting for anything.
    pub(crate) fn exit_anyway(&mut self) {
        if self
            .logout
            .as_ref()
            .is_some_and(|logout| logout.since.elapsed() < ARM_DELAY)
        {
            return;
        }
        self.kill_apps();
        self.running = false;
    }

    /// Kills the processes behind all windows. X11 clients are disconnected instead, since only
    /// Xwayland knows their processes and it may take its time to answer.
    fn kill_apps(&self) {
        let mut processes = BTreeSet::new();
        for (id, window) in &self.windows {
            if let WindowSurface::Wayland(surface) = &window.surface
                && let Some(client) = surface.wl_surface().client()
                && let Ok(credentials) = client.get_credentials(&self.display)
            {
                processes.insert(credentials.pid);
            }
            self.disconnect_window(*id);
        }
        for process in processes {
            // The kernel reports 0 for a process outside this PID namespace. The warden's
            // connection was made by the compositor, so it carries the compositor's own ID.
            if process > 1
                && let Some(process) = Pid::from_raw(process)
                && process != getpid()
                && let Err(error) = kill_process(process, Signal::KILL)
            {
                tracing::debug!(?error, ?process, "kill an app");
            }
        }
    }

    /// Follows the apps that are still open, and ends the session once there are none.
    pub(crate) fn refresh_logout(&mut self) {
        if self.logout.as_ref().is_none_or(Logout::is_ending) {
            return;
        }
        if self.windows.is_empty() {
            self.finish_logout();
            return;
        }
        let apps = self.open_apps();
        if let Some(logout) = &mut self.logout
            && logout.apps != apps
        {
            logout.apps = apps;
            self.show_logout();
        }
    }

    /// Shows what changed about the logout on its screen.
    fn show_logout(&mut self) {
        let view = view(self.logout.as_ref());
        if let Some(prompt) = &mut self.recovery_prompt
            && prompt.kind == PromptKind::Logout
        {
            prompt.dialog.show(view);
            self.recentre_prompt();
            self.request_redraw();
        }
    }

    /// The apps with windows, in the order they opened. Windows of one client with one app ID count
    /// as one app.
    fn open_apps(&self) -> Vec<App> {
        /// The client, if it speaks Wayland itself, and the app ID or X11 class.
        type Owner = (Option<ClientId>, String);
        let mut groups: Vec<(Owner, Vec<WindowId>)> = Vec::new();
        let mut windows: Vec<_> = self.windows.iter().collect();
        windows.sort_by_key(|(_, window)| window.external_id);
        for (id, window) in windows {
            let client = match &window.surface {
                WindowSurface::Wayland(surface) => {
                    surface.wl_surface().client().map(|client| client.id())
                }
                WindowSurface::X11 { .. } => None,
            };
            let key = (client, window.surface.metadata().1);
            match groups.iter_mut().find(|(known, _)| *known == key) {
                Some((_, ids)) => ids.push(*id),
                None => groups.push((key, vec![*id])),
            }
        }
        groups
            .into_iter()
            .map(|((_, app_id), ids)| self.open_app(&app_id, &ids))
            .collect()
    }

    fn open_app(&self, app_id: &str, ids: &[WindowId]) -> App {
        let windows = || ids.iter().filter_map(|id| self.windows.get(id));
        let title = windows()
            .next()
            .map(|window| window.surface.metadata().0)
            .unwrap_or_default();
        let known = self
            .logout
            .as_ref()
            .and_then(|logout| logout.names.get(&app_id.to_lowercase()).cloned());
        let name = known.unwrap_or_else(|| {
            if app_id.is_empty() && !title.is_empty() {
                title.clone()
            } else {
                fallback_name(app_id)
            }
        });
        let detail = match ids.len() {
            1 if title == name => String::new(),
            1 => title,
            count => format!("{count} windows"),
        };
        App {
            name,
            detail,
            responding: windows().all(|window| !window.probe.unresponsive),
            icon: windows()
                .next()
                .and_then(|window| title_bar::icon(&icon_spec(window), ICON_PIXELS)),
        }
    }

    /// Reads what the desktop entries call the open apps on a worker thread, which ends with its
    /// answer.
    fn name_open_apps(&self) {
        let app_ids: BTreeSet<String> = self
            .windows
            .values()
            .map(|window| window.surface.metadata().1.to_lowercase())
            .filter(|app_id| !app_id.is_empty())
            .collect();
        let (results, names) = channel::channel();
        let inserted = self.handle.insert_source(names, |event, (), state| {
            if let channel::Event::Msg(names) = event
                && let Some(logout) = &mut state.logout
            {
                logout.names = names;
                state.refresh_logout();
            }
        });
        if let Err(error) = inserted {
            tracing::warn!(error = %error.error, "receive app names");
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("app names".into())
            .spawn(move || {
                let data_dirs = floaters_desktop::dirs::data_dirs();
                // The compositor may have stopped listening, which is fine.
                let _ = results.send(floaters_desktop::entries::names(&data_dirs, &app_ids));
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "start the reader of app names");
        }
    }

    /// Redraws what shows window icons after one was loaded.
    pub(crate) fn window_icons_loaded(&mut self) {
        self.refresh_logout();
        self.request_redraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_without_an_entry_are_named_after_their_id() {
        assert_eq!(fallback_name("org.gnome.TextEditor"), "TextEditor");
        assert_eq!(fallback_name("kitty"), "Kitty");
        assert_eq!(fallback_name("trailing."), "Trailing");
        assert_eq!(fallback_name(""), "Unknown app");
    }
}
