//! Native Wayland compositor executable.
mod actions;
mod animations;
mod backend;
mod cli;
mod companion;
mod config;
mod cursor;
mod decorations;
mod headless;
mod input;
mod ipc;
mod keyboard_layouts;
mod kmscon;
mod latency;
mod layer_motion;
mod layers;
mod nested;
mod output_modes;
mod overlay;
mod pointer_constraints;
mod preview;
mod protocol;
mod responsiveness;
mod runtime;
mod scene;
mod scheduling;
mod secure;
mod shell_surface;
mod stylus;
mod switcher;
mod text;
mod toplevel_drag;
mod touch;
mod warden;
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
        .init();
    let Some(options) = cli::Options::parse()? else {
        return Ok(());
    };
    let _supervisor = if options.check {
        None
    } else {
        Some(config::supervisor::Supervisor::start()?)
    };
    runtime::run(&options)
}
