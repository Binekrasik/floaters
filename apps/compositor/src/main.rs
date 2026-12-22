//! Native Wayland compositor executable.
mod animation;
mod backend;
mod capture;
mod cli;
mod config;
mod cursor;
mod frame;
mod input;
mod ipc;
mod outputs;
mod overlays;
mod protocols;
mod runtime;
mod scene;
mod session;
mod state;
mod window;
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
    runtime::fd_limit::raise();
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
