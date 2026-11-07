//! A layer-shell taskbar and searchable launcher, painted on the CPU and presented through
//! `wl_shm`. All UI and IPC run on one calloop thread. A snapshot subscription redraws the
//! taskbar when the desktop changes; against a compositor without one, the shell polls
//! snapshots every 250 ms. Application discovery runs before input dispatch. GIO launches
//! apps, which outlive shell shutdown.
mod catalog;
mod ipc;
mod surface;
mod ui;
mod wayland;

use anyhow::{Context, Result};
use floaters_ipc::{Command, Snapshot, TaskbarLayout, WindowAction};
use smithay_client_toolkit::{
    compositor::CompositorState,
    output::OutputState,
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, Mode, PostAction,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
    },
    registry::RegistryState,
    seat::SeatState,
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell},
    },
    shm::Shm,
};
use std::{path::PathBuf, process::Child, time::Duration};
use surface::Surface;
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer, wl_surface::WlSurface,
    },
};

struct Launcher {
    surface: Surface,
    query: String,
    selected: usize,
    first: usize,
    status: Option<String>,
}

struct Launch {
    child: Child,
    name: String,
}

/// The snapshot subscription's state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Watching {
    /// Not subscribed; the next tick polls a snapshot and subscribes again.
    No,
    Yes,
    /// The compositor rejected the subscription; poll snapshots for this session.
    Unsupported,
}

struct Shell {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    layers: LayerShell,
    shm: Shm,
    connection: Connection,
    queue: QueueHandle<Self>,
    handle: LoopHandle<'static, Self>,
    watching: Watching,
    panels: Vec<Surface>,
    launcher: Option<Launcher>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    hover: Option<(WlSurface, (f64, f64))>,
    pressed: Option<WlSurface>,
    font: ab_glyph::FontArc,
    applications: Vec<catalog::Application>,
    ipc: PathBuf,
    snapshot: Snapshot,
    launches: Vec<Launch>,
    failure: Option<anyhow::Error>,
    exit: bool,
}

impl Shell {
    fn create_panel(&mut self, output: WlOutput) {
        if self.panels.len() >= 16 || self.panels.iter().any(|panel| panel.output == output) {
            return;
        }
        let layer = self.layers.create_layer_surface(
            &self.queue,
            self.compositor.create_surface(&self.queue),
            Layer::Top,
            Some("floaters-taskbar"),
            Some(&output),
        );
        layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, ui::BAR_HEIGHT);
        layer.set_exclusive_zone(i32::try_from(ui::BAR_HEIGHT).expect("bar height fits i32"));
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        self.panels.push(Surface::new(layer, output));
    }

    fn toggle_launcher(&mut self, output: WlOutput) {
        if self.launcher.is_some() {
            self.close_launcher();
            return;
        }
        let layer = self.layers.create_layer_surface(
            &self.queue,
            self.compositor.create_surface(&self.queue),
            Layer::Overlay,
            Some("floaters-launcher"),
            Some(&output),
        );
        layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT);
        layer.set_margin(0, 0, 8, 8);
        layer.set_size(ui::MENU_SIZE.0, ui::MENU_SIZE.1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.commit();
        self.launcher = Some(Launcher {
            surface: Surface::new(layer, output),
            query: String::new(),
            selected: 0,
            first: 0,
            status: None,
        });
        self.dirty_panels();
    }

    fn close_launcher(&mut self) {
        self.launcher = None;
        self.dirty_panels();
    }

    fn dirty_panels(&mut self) {
        for panel in &mut self.panels {
            panel.dirty = true;
        }
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        if snapshot != self.snapshot {
            self.snapshot = snapshot;
            self.dirty_panels();
        }
    }

    /// Subscribes to snapshot changes. The compositor answers with the current snapshot,
    /// which also resynchronizes state missed while unsubscribed.
    fn watch(&mut self) {
        let (mut watch, stream) = match ipc::Watch::connect(&self.ipc) {
            Ok(connection) => connection,
            Err(error) => {
                eprintln!("floaters-shell: snapshot subscription failed: {error:#}");
                return;
            }
        };
        let source = Generic::new(stream, Interest::READ, Mode::Level);
        let inserted = self.handle.insert_source(source, move |_, stream, shell| {
            Ok(match watch.read(stream) {
                ipc::WatchEvent::Snapshots(snapshot) => {
                    if let Some(snapshot) = snapshot {
                        shell.apply_snapshot(snapshot);
                    }
                    PostAction::Continue
                }
                ipc::WatchEvent::Unsupported => {
                    shell.watching = Watching::Unsupported;
                    PostAction::Remove
                }
                ipc::WatchEvent::Closed => {
                    shell.watching = Watching::No;
                    PostAction::Remove
                }
            })
        });
        match inserted {
            Ok(_) => self.watching = Watching::Yes,
            Err(error) => eprintln!("floaters-shell: register snapshot subscription: {error}"),
        }
    }

    fn tick(&mut self) -> Result<()> {
        if self.watching != Watching::Yes
            && let Some(snapshot) = ipc::snapshot(&self.ipc)?
        {
            self.apply_snapshot(snapshot);
        }
        if self.watching == Watching::No {
            self.watch();
        }
        let mut index = 0;
        while index < self.launches.len() {
            if let Some(status) = self.launches[index]
                .child
                .try_wait()
                .context("reap application launcher")?
            {
                let launch = self.launches.swap_remove(index);
                if !status.success() {
                    self.show_error(format!("Could not open {}", launch.name));
                }
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    fn show_error(&mut self, message: String) {
        eprintln!("floaters-shell: {message}");
        if let Some(launcher) = &mut self.launcher {
            launcher.status = Some(message);
            launcher.surface.dirty = true;
        }
    }

    fn matching_apps(&self) -> Vec<usize> {
        let query = self
            .launcher
            .as_ref()
            .map(|launcher| launcher.query.to_lowercase())
            .unwrap_or_default();
        self.applications
            .iter()
            .enumerate()
            .filter(|(_, app)| app.matches(&query))
            .map(|(index, _)| index)
            .collect()
    }

    fn launch_selected(&mut self) {
        let Some(selected) = self.launcher.as_ref().map(|launcher| launcher.selected) else {
            return;
        };
        let matches = self.matching_apps();
        let Some(app) = matches
            .get(selected)
            .and_then(|index| self.applications.get(*index))
        else {
            return;
        };
        if self.launches.len() >= 64 {
            self.show_error("Too many application launches in progress".into());
            return;
        }
        match app.target.command().env_remove("WAYLAND_SOCKET").spawn() {
            Ok(child) => {
                self.launches.push(Launch {
                    child,
                    name: app.name.clone(),
                });
                self.close_launcher();
            }
            Err(error) => self.show_error(format!(
                "Could not launch {}: {error}. Install gio.",
                app.name
            )),
        }
    }

    fn action(&mut self, action: WindowAction, window: Option<u64>) {
        self.close_launcher();
        match ipc::request(&self.ipc, Command::Action { action, window }) {
            Ok(Some(_)) => {}
            Ok(None) => self.show_error(
                "Floaters did not reply; the action may already have been applied.".into(),
            ),
            Err(error) => self.show_error(format!("{error:#}")),
        }
        if let Err(error) = self.tick() {
            self.failure = Some(error);
            self.exit = true;
        }
    }

    fn move_selection(&mut self, delta: i32) {
        let count = self.matching_apps().len();
        if let Some(launcher) = &mut self.launcher {
            launcher.selected = launcher
                .selected
                .saturating_add_signed(isize::try_from(delta).expect("small selection step"))
                .min(count.saturating_sub(1));
            let rows = ui::visible_rows(launcher.surface.window.size.get().1).max(1);
            launcher.first = launcher
                .first
                .min(launcher.selected)
                .max(launcher.selected.saturating_sub(rows - 1));
            launcher.surface.dirty = true;
        }
    }

    fn draw(&mut self) -> Result<bool> {
        let mut retry = false;
        for panel in &mut self.panels {
            let size = panel.window.size.get();
            if size.0 == 0 || size.1 == 0 {
                continue;
            }
            if panel.dirty && panel.can_draw() {
                let hover = self
                    .hover
                    .as_ref()
                    .filter(|(surface, _)| surface == panel.window.layer.wl_surface())
                    .map(|(_, position)| *position);
                let canvas = ui::taskbar(
                    size,
                    &self.font,
                    &self.snapshot,
                    self.launcher.is_some(),
                    hover,
                );
                retry |= !panel.draw(&canvas.pixels, &self.shm, &self.queue)?;
            }
            if panel.dirty {
                continue;
            }
            let Some(info) = self.output_state.info(&panel.output) else {
                continue;
            };
            let (x, y) = info.logical_position.unwrap_or(info.location);
            let Some(output) = self.snapshot.outputs.iter().find(|output| {
                output.geometry[0] == i64::from(x) && output.geometry[1] == i64::from(y)
            }) else {
                continue;
            };
            let layout = TaskbarLayout {
                workspace: self.snapshot.workspace,
                buttons: ui::task_buttons(&self.snapshot, size.0)
                    .into_iter()
                    .map(|task| floaters_ipc::TaskbarButton {
                        window: task.id,
                        geometry: [task.rect.x, task.rect.y, task.rect.width, task.rect.height],
                    })
                    .collect(),
            };
            if panel.taskbar_layout.as_ref() != Some(&layout) {
                self.connection.flush().context("flush taskbar frame")?;
                if ipc::request(
                    &self.ipc,
                    Command::Taskbar {
                        output: output.id,
                        layout: layout.clone(),
                    },
                )?
                .is_none()
                {
                    retry = true;
                    continue;
                }
                panel.taskbar_layout = Some(layout);
            }
        }
        let matches = self.matching_apps();
        if let Some(launcher) = &mut self.launcher {
            let size = launcher.surface.window.size.get();
            if launcher.surface.dirty && launcher.surface.can_draw() && size.0 > 0 && size.1 > 0 {
                let apps: Vec<_> = matches
                    .iter()
                    .filter_map(|index| self.applications.get(*index))
                    .collect();
                let canvas = ui::launcher(
                    size,
                    &self.font,
                    &apps,
                    &launcher.query,
                    launcher.selected,
                    launcher.first,
                    launcher.status.as_deref(),
                );
                retry |= !launcher
                    .surface
                    .draw(&canvas.pixels, &self.shm, &self.queue)?;
            }
        }
        Ok(retry)
    }
}

fn main() -> Result<()> {
    if std::env::args()
        .skip(1)
        .any(|argument| argument == "--help" || argument == "-h")
    {
        println!(
            "Floaters taskbar and application launcher\n\nUsage: WAYLAND_DISPLAY=wayland-floaters floaters-shell\n\nClick Start to search installed apps. Enter opens, Escape closes.\nClick a task to activate or minimize it; right-click requests close."
        );
        return Ok(());
    }
    let applications = catalog::discover();
    let font = ui::load_font()?;
    let ipc = ipc::socket_path()?;
    let snapshot = ipc::snapshot(&ipc)
        .context("read initial shell desktop snapshot")?
        .unwrap_or(Snapshot {
            workspace: 0,
            animating: false,
            focused: None,
            windows: Vec::new(),
            outputs: Vec::new(),
            layers: Vec::new(),
        });
    let connection = Connection::connect_to_env().context("connect shell to Wayland")?;
    let (globals, event_queue) = registry_queue_init(&connection)?;
    let queue = event_queue.handle();
    let mut event_loop = EventLoop::<Shell>::try_new()?;
    let mut shell = Shell {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &queue),
        output_state: OutputState::new(&globals, &queue),
        compositor: CompositorState::bind(&globals, &queue)?,
        layers: LayerShell::bind(&globals, &queue)?,
        shm: Shm::bind(&globals, &queue)?,
        connection: connection.clone(),
        queue,
        handle: event_loop.handle(),
        watching: Watching::No,
        panels: Vec::new(),
        launcher: None,
        keyboard: None,
        pointer: None,
        hover: None,
        pressed: None,
        font,
        applications,
        ipc,
        snapshot,
        launches: Vec::new(),
        failure: None,
        exit: false,
    };
    WaylandSource::new(connection, event_queue)
        .insert(event_loop.handle())
        .map_err(|error| error.error)?;
    shell.watch();
    event_loop
        .handle()
        .insert_source(
            Timer::from_duration(Duration::from_millis(250)),
            |_, (), shell| {
                if let Err(error) = shell.tick() {
                    shell.failure = Some(error);
                    shell.exit = true;
                }
                TimeoutAction::ToDuration(Duration::from_millis(250))
            },
        )
        .map_err(|error| error.error)?;
    let mut timeout = None;
    while !shell.exit {
        event_loop.dispatch(timeout, &mut shell)?;
        timeout = if shell.draw()? {
            Some(Duration::from_millis(4))
        } else {
            None
        };
    }
    shell.failure.map_or(Ok(()), Err)
}
