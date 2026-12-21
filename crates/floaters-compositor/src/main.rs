//! Native Wayland compositor executable.
mod actions;
mod activation;
mod animations;
mod backend;
mod capture;
mod cli;
mod commit_timing;
mod companion;
mod config;
mod confirm;
mod cursor;
mod decorations;
mod fd_limit;
mod fifo;
mod headless;
mod initial_state;
mod input;
mod ipc;
mod keyboard_layouts;
mod kmscon;
mod latency;
mod layer_motion;
mod layers;
mod lifecycle;
mod lock;
mod locker;
mod logind;
mod nested;
mod output_modes;
mod outputs;
mod overlay;
mod parents;
mod pointer_constraints;
mod preview;
mod protocol;
mod responsiveness;
mod runtime;
mod scene;
mod scheduling;
mod screenshot;
mod secure;
mod shell_surface;
mod show_desktop;
mod stylus;
mod surface_scale;
mod switcher;
mod tearing;
mod text;
mod tiling;
mod title_bar;
mod toplevel_drag;
mod toplevel_icon;
mod touch;
mod warden;
mod window;
mod xdg_output;
mod xwayland;

fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--internal-config-supervisor") {
        let parent = std::env::args()
            .nth(2)
            .ok_or_else(|| anyhow::anyhow!("supervisor needs its parent pid"))?
            .parse()?;
        return config::supervisor::child(parent).map_err(Into::into);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    fd_limit::raise();
    let Some(options) = cli::Options::parse()? else {
        return Ok(());
    };
    if options.backend == cli::BackendKind::Drm && !options.check {
        mark_wayland_session();
    }
    let _supervisor = if options.check {
        None
    } else {
        Some(config::supervisor::Supervisor::start()?)
    };
    runtime::run(&options)
}

/// Sets `XDG_SESSION_TYPE=wayland`, which libseat's logind backend passes to `Session.SetType` when
/// it takes control of the seat. A session started from a VT then counts as graphical: logind
/// prefers it over tty sessions as the user's display session, which polkit uses for processes
/// in no session, and oo7-daemon uses graphical prompts for its applications. logind restores the
/// original type when the compositor releases the session.
#[expect(
    unsafe_code,
    reason = "std::env::set_var is unsafe because of concurrent readers"
)]
fn mark_wayland_session() {
    // SAFETY: `main` calls this before the configuration supervisor, the event loop or any other
    // thread starts, so no other thread can read or write the environment concurrently.
    unsafe { std::env::set_var("XDG_SESSION_TYPE", "wayland") };
}
