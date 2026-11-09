//! A layer-shell taskbar, searchable launcher and Alt+Tab overlay built on GPUI.
//!
//! GPUI owns the event loop, windows, input and rendering. Blocking work runs on the worker
//! threads in [`service`]: a snapshot subscription keeps the taskbar current, and against a
//! compositor without one the shell polls snapshots every 250 ms. Application discovery runs on
//! GPUI's background executor. GIO launches apps, which outlive shell shutdown.
mod catalog;
mod ipc;
mod launcher;
mod layout;
mod service;
mod shell;
mod switcher;
mod taskbar;

use anyhow::{Context as _, Result};
use floaters_ipc::Snapshot;
use gpui::{Application, QuitMode};
use service::Service;
use shell::{Mode, Shell};
use std::{cell::RefCell, rc::Rc};

fn main() -> Result<()> {
    if std::env::args()
        .skip(1)
        .any(|argument| argument == "--help" || argument == "-h")
    {
        println!(
            "Floaters taskbar, application launcher and Alt+Tab overlay\n\nUsage: WAYLAND_DISPLAY=wayland-floaters floaters-shell [--switcher-only]\n\nClick Start to search installed apps. Enter opens, Escape closes.\nClick a task to activate or minimize it; right-click requests close.\n--switcher-only draws only the Alt+Tab overlay."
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
        });
    let (service, channels) = Service::start(socket)?;
    let failure = Rc::new(RefCell::new(None));
    let shell_failure = Rc::clone(&failure);
    // Panels come and go with outputs, so the last window closing must not end the shell.
    Application::with_platform(gpui_linux::current_platform(false))
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            Shell::start(cx, snapshot, channels, shell_failure, mode);
        });
    drop(service);
    failure.take().map_or(Ok(()), Err)
}
