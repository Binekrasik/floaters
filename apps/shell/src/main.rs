//! A layer-shell taskbar, Metro Start, window picker, wallpaper and Alt+Tab overlay on `ThornyUI`.
//!
//! [`runtime`] owns the `calloop` event loop, Wayland layer surfaces, input routing and wgpu/CPU
//! presentation. Blocking work runs on owned worker threads in [`runtime::service`] and background workers
//! in [`runtime`]: a snapshot subscription keeps the taskbar current, and against a compositor
//! without one the shell polls snapshots every 250 ms. GIO launches apps, which outlive shell
//! shutdown.
mod app;
mod keyboard_layouts;
mod model;
mod popup;
mod runtime;
mod sound;
mod start;
mod status;
mod switcher;
mod taskbar;
mod tray;
mod ui;
mod wallpaper;

use anyhow::{Context as _, Result};
use app::{Mode, Shell};
use floaters_ipc::Snapshot;
use model::preferences::Preferences;
use runtime::service::Service;
use smithay_client_toolkit::reexports::calloop::ping::make_ping;

fn main() -> Result<()> {
    if std::env::args()
        .skip(1)
        .any(|argument| argument == "--help" || argument == "-h")
    {
        println!(
            "Floaters taskbar, Start and Alt+Tab overlay\n\nUsage: WAYLAND_DISPLAY=wayland-floaters floaters-shell [--switcher-only]\n\nClick Start or press Super to open Start. Type to search installed apps.\nSettings live in $XDG_CONFIG_HOME/floaters/shell.toml.\n--switcher-only draws only the Alt+Tab overlay."
        );
        return Ok(());
    }
    let mode = if std::env::args()
        .skip(1)
        .any(|argument| argument == "--switcher-only")
    {
        Mode::SwitcherOnly
    } else {
        Mode::Full
    };
    // Icons of installed apps are parsed often, and usvg warns about every harmless `none` in them.
    let filter = env_logger::Env::default().default_filter_or("warn,usvg=error");
    env_logger::Builder::from_env(filter).init();
    let socket = floaters_ipc::default_socket_path()
        .context("set FLOATERS_SOCKET, or XDG_RUNTIME_DIR and WAYLAND_DISPLAY")?;
    let snapshot = runtime::ipc::snapshot(&socket)
        .context("read initial shell desktop snapshot")?
        .unwrap_or(Snapshot {
            workspace: 0,
            workspaces: vec![0],
            overview: false,
            animating: false,
            focused: None,
            windows: Vec::new(),
            outputs: Vec::new(),
            layers: Vec::new(),
            switcher: None,
            next_switcher: None,
            next_switcher_reverse: None,
            keyboard: floaters_ipc::KeyboardLayouts::default(),
            shell: floaters_ipc::ShellIntegration::default(),
        });
    let settings_path = model::preferences::config_path()
        .inspect_err(|error| eprintln!("floaters-shell: locate settings: {error:#}"))
        .ok();
    // Startup precedes the UI, so reading the file here cannot stall input handling.
    let initial_preferences = settings_path
        .as_deref()
        .map_or_else(
            Preferences::default,
            |path| match model::preferences::load(path) {
                Ok(preferences) => preferences.unwrap_or_default(),
                Err(error) => {
                    eprintln!("floaters-shell: ignoring invalid settings: {error:#}");
                    Preferences::default()
                }
            },
        );
    let (ping, ping_source) = make_ping().context("create event loop wakeup")?;
    let desktop = (mode == Mode::Full).then(|| initial_preferences.network_check.clone());
    let (service, requests, channels) = Service::start(socket, settings_path, desktop, &ping)?;
    let shell = Shell::new(snapshot, requests, mode, initial_preferences);
    let outcome = runtime::run(shell, channels, ping, ping_source);
    drop(service);
    outcome
}
