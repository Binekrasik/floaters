//! Native Wayland compositor executable.
mod actions;
mod animations;
mod backend;
mod cli;
mod companion;
mod cursor;
mod decorations;
mod input;
mod ipc;
mod latency;
mod layers;
mod nested;
mod output_modes;
mod pointer_constraints;
mod protocol;
mod responsiveness;
mod runtime;
mod scene;
mod scheduling;
mod text;
mod toplevel_drag;
mod window;
mod xwayland;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let Some(options) = cli::Options::parse()? else {
        return Ok(());
    };
    runtime::run(&options)
}
