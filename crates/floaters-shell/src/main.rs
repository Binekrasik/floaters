//! A layer-shell taskbar, Metro Start, window picker, wallpaper and Alt+Tab overlay on GPUI.
//!
//! GPUI owns the event loop, windows, input and rendering. Blocking work runs on the worker
//! threads in [`service`]: a snapshot subscription keeps the taskbar current, and against a
//! compositor without one the shell polls snapshots every 250 ms. Application discovery runs on
//! GPUI's background executor. GIO launches apps, which outlive shell shutdown.
mod catalog;
mod clock;
mod groups;
mod identity;
mod ipc;
mod layout;
mod layouts;
mod locale;
mod popup;
mod preferences;
mod service;
mod shell;
mod start;
mod surface_protocols;
mod switcher;
mod taskbar;
mod wallpaper;

use anyhow::{Context as _, Result};
use floaters_ipc::Snapshot;
use gpui::{Application, QuitMode};
use preferences::Preferences;
use service::Service;
use shell::{Mode, Shell};
use std::{cell::RefCell, rc::Rc};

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
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let socket = ipc::socket_path()?;
    let snapshot = ipc::snapshot(&socket)
        .context("read initial shell desktop snapshot")?
        .unwrap_or(Snapshot {
            workspace: 0,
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
    let settings_path = preferences::config_path()
        .inspect_err(|error| eprintln!("floaters-shell: locate settings: {error:#}"))
        .ok();
    // Startup precedes the UI, so reading the file here cannot stall input handling.
    let initial_preferences = settings_path
        .as_deref()
        .map_or_else(Preferences::default, |path| match preferences::load(path) {
            Ok(preferences) => preferences.unwrap_or_default(),
            Err(error) => {
                eprintln!("floaters-shell: ignoring invalid settings: {error:#}");
                Preferences::default()
            }
        });
    let (service, channels) = Service::start(socket, settings_path)?;
    let failure = Rc::new(RefCell::new(None));
    let shell_failure = Rc::clone(&failure);
    // Panels come and go with outputs, so the last window closing must not end the shell.
    Application::with_platform(gpui_linux::current_platform(false))
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            Shell::start(
                cx,
                snapshot,
                channels,
                shell_failure,
                mode,
                initial_preferences,
            );
        });
    drop(service);
    failure.take().map_or(Ok(()), Err)
}
