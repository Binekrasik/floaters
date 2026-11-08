//! Shell state: the desktop snapshot, per-output panels and the launcher.
//!
//! Lives on the GPUI main thread as one entity. Views read it during render and call its methods
//! from input handlers. Blocking work goes through [`service`](crate::service) workers, whose
//! results arrive on foreground tasks this entity owns, so dropping it cancels those tasks.
use crate::{
    catalog::{self, Application},
    launcher::Launcher,
    layout::{self, ListPosition},
    service::{Event, LaunchId, Request, Requests, ServiceChannels},
    taskbar::Taskbar,
};
use floaters_ipc::{Snapshot, TaskbarLayout, WindowAction};
use gpui::{
    App, AppContext as _, Bounds, Context, DisplayId, Entity, Global, LinuxWindowBackground,
    Subscription, Task, TitlebarOptions, WindowBounds, WindowHandle, WindowId, WindowKind,
    WindowOptions,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    point, px, size,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

/// Keeps the shell alive when no panel window holds it, such as with no outputs connected.
struct ShellRoot {
    _shell: Entity<Shell>,
}
impl Global for ShellRoot {}

const MAX_PANELS: usize = 16;
const MAX_QUERY_CHARS: usize = 128;
/// Retry cadence for taskbar layouts the compositor has not applied.
const PUBLISH_RETRY: Duration = Duration::from_millis(250);

struct Panel {
    window: WindowHandle<Taskbar>,
    /// Width from the panel's configure; zero until the compositor has sized it.
    width: u32,
    /// The layout last accepted by, or in flight to, the compositor.
    sent: Option<TaskbarLayout>,
}

pub(crate) struct LauncherState {
    id: LaunchId,
    display: DisplayId,
    /// `None` between the Start click and the deferred window creation.
    window: Option<WindowHandle<Launcher>>,
    pub(crate) query: String,
    pub(crate) position: ListPosition,
    pub(crate) status: Option<String>,
    /// Guards against a second launch while the worker is starting this one.
    launching: bool,
}

impl LauncherState {
    /// A completion from a dismissed launcher cannot change its replacement.
    fn complete_launch(&mut self, id: LaunchId) -> bool {
        if self.id != id || !self.launching {
            return false;
        }
        self.launching = false;
        true
    }
}

pub(crate) struct Shell {
    pub(crate) snapshot: Snapshot,
    /// `None` until catalog discovery finishes.
    applications: Option<Vec<Application>>,
    pub(crate) launcher: Option<LauncherState>,
    panels: HashMap<DisplayId, Panel>,
    /// Displays that already got a panel. A compositor-closed panel is not reopened.
    served_displays: HashSet<DisplayId>,
    requests: Requests,
    next_launcher_id: u64,
    failure: Rc<RefCell<Option<anyhow::Error>>>,
    _tasks: [Task<()>; 4],
    _subscriptions: [Subscription; 2],
}

impl Shell {
    /// Creates the shell entity and opens a panel on every current display.
    pub(crate) fn start(
        cx: &mut App,
        snapshot: Snapshot,
        channels: ServiceChannels,
        failure: Rc<RefCell<Option<anyhow::Error>>>,
    ) {
        let shell = cx.new(|cx| Self::new(snapshot, channels, failure, cx));
        shell.update(cx, Self::reconcile_displays);
        cx.set_global(ShellRoot { _shell: shell });
    }

    fn new(
        snapshot: Snapshot,
        channels: ServiceChannels,
        failure: Rc<RefCell<Option<anyhow::Error>>>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let ServiceChannels {
            requests,
            snapshots,
            events,
        } = channels;
        let shell = cx.entity().downgrade();
        let displays = cx.observe_displays(move |_, cx| {
            // An error means the shell is gone and no display change matters anymore.
            let _ = shell.update(cx, Self::reconcile_displays);
        });
        let shell = cx.entity().downgrade();
        let closed_windows = cx.on_window_closed(move |cx, window| {
            let _ = shell.update(cx, |shell, cx| shell.window_closed(window, cx));
        });
        Self {
            snapshot,
            applications: None,
            launcher: None,
            panels: HashMap::new(),
            served_displays: HashSet::new(),
            requests,
            next_launcher_id: 0,
            failure,
            _tasks: [
                Self::discover_applications(cx),
                Self::receive_snapshots(snapshots, cx),
                Self::receive_events(events, cx),
                Self::retry_publishes(cx),
            ],
            _subscriptions: [displays, closed_windows],
        }
    }

    fn discover_applications(cx: &Context<'_, Self>) -> Task<()> {
        let discovery = cx.background_spawn(async { catalog::discover() });
        cx.spawn(async move |shell, cx| {
            let applications = discovery.await;
            let _ = shell.update(cx, |shell, cx| {
                shell.applications = Some(applications);
                cx.notify();
            });
        })
    }

    fn receive_snapshots(
        snapshots: async_channel::Receiver<Snapshot>,
        cx: &Context<'_, Self>,
    ) -> Task<()> {
        cx.spawn(async move |shell, cx| {
            while let Ok(snapshot) = snapshots.recv().await {
                if shell
                    .update(cx, |shell, cx| shell.apply_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn receive_events(events: async_channel::Receiver<Event>, cx: &Context<'_, Self>) -> Task<()> {
        cx.spawn(async move |shell, cx| {
            while let Ok(event) = events.recv().await {
                if shell
                    .update(cx, |shell, cx| shell.handle_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn retry_publishes(cx: &Context<'_, Self>) -> Task<()> {
        cx.spawn(async move |shell, cx| {
            loop {
                cx.background_executor().timer(PUBLISH_RETRY).await;
                if shell.update(cx, Self::publish_taskbars).is_err() {
                    break;
                }
            }
        })
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<'_, Self>) {
        if snapshot != self.snapshot {
            self.snapshot = snapshot;
            cx.notify();
            self.publish_taskbars(cx);
        }
    }

    fn handle_event(&mut self, event: Event, cx: &mut Context<'_, Self>) {
        match event {
            Event::Notice(message) => self.show_error(message, cx),
            Event::Launched(id) => {
                if self.complete_launch(id) {
                    self.close_launcher(cx);
                }
            }
            Event::LaunchFailed { id, message } => {
                if self.complete_launch(id) {
                    self.show_error(message, cx);
                } else {
                    eprintln!("floaters-shell: {message}");
                }
            }
            Event::TaskbarResult {
                panel,
                layout,
                applied,
            } => {
                if !applied
                    && let Some(panel) = self.panels.get_mut(&DisplayId::new(panel))
                    && panel.sent.as_ref() == Some(&layout)
                {
                    panel.sent = None;
                }
            }
            Event::Fatal(error) => self.fail(error, cx),
        }
    }

    fn complete_launch(&mut self, id: LaunchId) -> bool {
        self.launcher
            .as_mut()
            .is_some_and(|launcher| launcher.complete_launch(id))
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<'_, Self>) {
        *self.failure.borrow_mut() = Some(error);
        cx.quit();
    }

    fn show_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        eprintln!("floaters-shell: {message}");
        if let Some(launcher) = &mut self.launcher {
            launcher.status = Some(message);
            cx.notify();
        }
    }

    /// Opens a panel on each display not served yet. New `DisplayId`s mean a new output.
    fn reconcile_displays(&mut self, cx: &mut Context<'_, Self>) {
        let displays = cx.displays();
        let connected: HashSet<_> = displays.iter().map(|display| display.id()).collect();
        let removed: Vec<_> = self
            .panels
            .keys()
            .filter(|id| !connected.contains(id))
            .copied()
            .collect();
        for display in removed {
            if let Some(panel) = self.panels.remove(&display) {
                cx.defer(move |cx| {
                    let _ = panel
                        .window
                        .update(cx, |_, window, _| window.remove_window());
                });
            }
        }
        if self
            .launcher
            .as_ref()
            .is_some_and(|launcher| !connected.contains(&launcher.display))
        {
            self.close_launcher(cx);
        }
        self.served_displays
            .retain(|served| displays.iter().any(|display| display.id() == *served));
        for display in displays {
            let id = display.id();
            if self.served_displays.len() < MAX_PANELS && self.served_displays.insert(id) {
                Self::open_panel(id, cx);
            }
        }
    }

    /// Opens from a deferred callback, because GPUI draws a new window before `open_window`
    /// returns and its render reads this entity.
    fn open_panel(display: DisplayId, cx: &mut Context<'_, Self>) {
        let shell = cx.entity();
        cx.defer(move |cx| {
            if cx.find_display(display).is_none() {
                return;
            }
            let options = WindowOptions {
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "floaters-taskbar".to_owned(),
                    layer: Layer::Top,
                    anchor: Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                    exclusive_zone: Some(layout::pixels(layout::BAR_HEIGHT)),
                    exclusive_edge: None,
                    margin: None,
                    keyboard_interactivity: KeyboardInteractivity::None,
                }),
                // A width of zero makes the compositor stretch the surface between its anchors.
                window_bounds: Some(layer_window_bounds(0, layout::BAR_HEIGHT)),
                ..shell_window_options(display)
            };
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| Taskbar::new(view_shell, display, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    shell.panels.insert(
                        display,
                        Panel {
                            window,
                            width: 0,
                            sent: None,
                        },
                    );
                }
                Err(error) => shell.fail(error.context("open a taskbar panel"), cx),
            });
        });
    }

    /// Records a panel's configured width and republishes its minimize targets.
    pub(crate) fn panel_resized(
        &mut self,
        display: DisplayId,
        width: u32,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(panel) = self.panels.get_mut(&display)
            && panel.width != width
        {
            panel.width = width;
            self.publish_taskbars(cx);
        }
    }

    /// Sends each mapped panel's layout when it differs from the one last sent.
    fn publish_taskbars(&mut self, cx: &mut Context<'_, Self>) {
        for (display, panel) in &mut self.panels {
            if panel.width == 0 {
                continue;
            }
            let Some(origin) = cx
                .find_display(*display)
                .map(|screen| screen.bounds().origin)
            else {
                continue;
            };
            let (x, y) = (
                layout::origin_coordinate(origin.x),
                layout::origin_coordinate(origin.y),
            );
            let Some(output) = self
                .snapshot
                .outputs
                .iter()
                .find(|output| output.geometry[0] == x && output.geometry[1] == y)
            else {
                continue;
            };
            let layout = layout::taskbar_layout(&self.snapshot, panel.width);
            if panel.sent.as_ref() == Some(&layout) {
                continue;
            }
            panel.sent = Some(layout.clone());
            let request = Request::Taskbar {
                panel: u64::from(*display),
                output: output.id,
                layout,
            };
            if self.requests.submit(request).is_err() {
                panel.sent = None;
            }
        }
    }

    fn window_closed(&mut self, window: WindowId, cx: &mut Context<'_, Self>) {
        self.panels
            .retain(|_, panel| panel.window.window_id() != window);
        if self
            .launcher
            .as_ref()
            .and_then(|launcher| launcher.window)
            .is_some_and(|launcher| launcher.window_id() == window)
        {
            self.launcher = None;
            cx.notify();
        }
    }

    pub(crate) fn launcher_open(&self) -> bool {
        self.launcher.is_some()
    }

    pub(crate) fn toggle_launcher(&mut self, display: DisplayId, cx: &mut Context<'_, Self>) {
        if self.launcher.is_some() {
            self.close_launcher(cx);
            return;
        }
        let Some(next_id) = self.next_launcher_id.checked_add(1) else {
            self.show_error(
                "Launcher session identifiers exhausted; restart the shell.".to_owned(),
                cx,
            );
            return;
        };
        self.next_launcher_id = next_id;
        let id = LaunchId(next_id);
        self.launcher = Some(LauncherState {
            id,
            display,
            window: None,
            query: String::new(),
            position: ListPosition::default(),
            status: None,
            launching: false,
        });
        cx.notify();
        let shell = cx.entity();
        cx.defer(move |cx| {
            if !shell
                .read(cx)
                .launcher
                .as_ref()
                .is_some_and(|launcher| launcher.id == id)
            {
                return;
            }
            let options = WindowOptions {
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "floaters-launcher".to_owned(),
                    layer: Layer::Overlay,
                    anchor: Anchor::BOTTOM | Anchor::LEFT,
                    exclusive_zone: None,
                    exclusive_edge: None,
                    // Margins are in CSS order: top, right, bottom, left.
                    margin: Some((
                        px(0.0),
                        px(0.0),
                        layout::pixels(layout::MENU_MARGIN),
                        layout::pixels(layout::MENU_MARGIN),
                    )),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                }),
                window_bounds: Some(layer_window_bounds(
                    layout::MENU_SIZE.0,
                    layout::MENU_SIZE.1,
                )),
                ..shell_window_options(display)
            };
            let view_shell = shell.clone();
            let opened = cx.open_window(options, move |window, cx| {
                cx.new(|cx| Launcher::new(view_shell, window, cx))
            });
            shell.update(cx, |shell, cx| match opened {
                Ok(window) => {
                    if let Some(launcher) = &mut shell.launcher {
                        launcher.window = Some(window);
                    }
                }
                Err(error) => {
                    shell.launcher = None;
                    shell.show_error(format!("Could not open the launcher: {error:#}"), cx);
                }
            });
        });
    }

    pub(crate) fn close_launcher(&mut self, cx: &mut Context<'_, Self>) {
        let Some(launcher) = self.launcher.take() else {
            return;
        };
        cx.notify();
        let Some(window) = launcher.window else {
            return;
        };
        // Deferred so the launcher can request its own closing from its input handlers.
        cx.defer(move |cx| {
            // An error means the window already closed, which is the state we want.
            let _ = window.update(cx, |_, window, _| window.remove_window());
        });
    }

    pub(crate) fn matching_apps(&self) -> Vec<&Application> {
        let query = self
            .launcher
            .as_ref()
            .map(|launcher| launcher.query.to_lowercase())
            .unwrap_or_default();
        self.applications
            .iter()
            .flatten()
            .filter(|app| app.matches(&query))
            .collect()
    }

    pub(crate) fn applications_loading(&self) -> bool {
        self.applications.is_none()
    }

    pub(crate) fn edit_query(
        &mut self,
        edit: impl FnOnce(&mut String),
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(launcher) = &mut self.launcher {
            edit(&mut launcher.query);
            let excess = launcher
                .query
                .chars()
                .count()
                .saturating_sub(MAX_QUERY_CHARS);
            if excess > 0 {
                let kept = launcher.query.char_indices().rev().nth(excess - 1);
                if let Some((end, _)) = kept {
                    launcher.query.truncate(end);
                }
            }
            launcher.position = ListPosition::default();
            launcher.status = None;
            cx.notify();
        }
    }

    pub(crate) fn move_selection(&mut self, delta: i32, rows: usize, cx: &mut Context<'_, Self>) {
        let count = self.matching_apps().len();
        if let Some(launcher) = &mut self.launcher {
            launcher.position = launcher.position.moved(delta, count, rows);
            cx.notify();
        }
    }

    pub(crate) fn launch_selected(&mut self, cx: &mut Context<'_, Self>) {
        let Some(launcher) = &self.launcher else {
            return;
        };
        if launcher.launching {
            return;
        }
        let selected = launcher.position.selected;
        let Some(app) = self.matching_apps().get(selected).copied() else {
            return;
        };
        let request = Request::Launch {
            id: launcher.id,
            name: app.name.clone(),
            command: app.target.command(),
        };
        let name = app.name.clone();
        if self.requests.submit(request).is_err() {
            self.show_error(format!("Could not launch {name}: the shell is busy."), cx);
        } else if let Some(launcher) = &mut self.launcher {
            launcher.launching = true;
        }
    }

    pub(crate) fn select_and_launch(&mut self, row: usize, cx: &mut Context<'_, Self>) {
        if let Some(launcher) = &mut self.launcher {
            launcher.position.selected = row;
        }
        self.launch_selected(cx);
    }

    /// Minimizes the task's window when active, otherwise activates or restores it.
    ///
    /// Decided from the current snapshot because the click can land before a frame that
    /// reflects the latest snapshot has been drawn.
    pub(crate) fn toggle_task(&mut self, window: u64, cx: &mut Context<'_, Self>) {
        let active = self.snapshot.focused == Some(window)
            && self
                .snapshot
                .windows
                .iter()
                .any(|candidate| candidate.id == window && !candidate.minimized);
        let action = if active {
            WindowAction::Minimize
        } else {
            WindowAction::Activate
        };
        self.window_action(action, Some(window), cx);
    }

    /// Runs a window action once; a reply timeout does not replay it.
    pub(crate) fn window_action(
        &mut self,
        action: WindowAction,
        window: Option<u64>,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_launcher(cx);
        if self
            .requests
            .submit(Request::Action { action, window })
            .is_err()
        {
            self.show_error("The shell is busy; the action was not sent.".to_owned(), cx);
        }
    }
}

fn layer_window_bounds(width: u32, height: u32) -> WindowBounds {
    WindowBounds::Windowed(Bounds::new(
        point(px(0.0), px(0.0)),
        size(layout::pixels(width), layout::pixels(height)),
    ))
}

fn shell_window_options(display: DisplayId) -> WindowOptions {
    WindowOptions {
        titlebar: None::<TitlebarOptions>,
        focus: false,
        show: true,
        display_id: Some(display),
        linux_window_background: LinuxWindowBackground::Transparent,
        app_id: Some("floaters-shell".to_owned()),
        ..WindowOptions::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_result_cannot_complete_a_reopened_launcher() {
        let mut launcher = LauncherState {
            id: LaunchId(2),
            display: DisplayId::new(1),
            window: None,
            query: "app".to_owned(),
            position: ListPosition::default(),
            status: None,
            launching: true,
        };
        assert!(!launcher.complete_launch(LaunchId(1)));
        assert!(launcher.launching);
        assert_eq!(launcher.query, "app");
        assert!(launcher.complete_launch(LaunchId(2)));
        assert!(!launcher.launching);
        assert!(!launcher.complete_launch(LaunchId(2)));
    }
}
