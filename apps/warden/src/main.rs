//! `floaters-warden`: the authentication and permission dialogs of a Floaters session.
//!
//! ```text
//! floaters-warden [--sources all|polkit,keyring,access,askpass] [--test-prompt]
//! ```
//!
//! The compositor starts it with a `WAYLAND_SOCKET`. `--sources` picks the sources to register;
//! nested sessions use `access,askpass` so the host's polkit agent and keyring prompter keep
//! their registrations. `--test-prompt` shows a two-step prompt at startup, for trying the dialog
//! and for visual tests.
use anyhow::{Context as _, Result, bail};
use async_executor::Executor;
use floaters_warden::{prompt::hub::Hub, screencast::ScreencastHub, secret, sources};
use std::sync::Arc;

struct Options {
    sources: sources::Sources,
    test_prompt: bool,
}

fn parse(arguments: impl Iterator<Item = String>) -> Result<Options> {
    let mut options = Options {
        sources: sources::Sources::ALL,
        test_prompt: false,
    };
    let mut arguments = arguments.peekable();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--sources" => {
                let list = arguments.next().context("--sources needs a list")?;
                options.sources = list.parse()?;
            }
            "--test-prompt" => options.test_prompt = true,
            "--help" | "-h" => {
                println!(
                    "floaters-warden [--sources all|polkit,keyring,access,screencast,askpass] [--test-prompt]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(options)
}

fn main() -> Result<()> {
    // Before anything could hold a secret.
    if let Err(error) = secret::harden_process() {
        eprintln!("floaters-warden: prctl(PR_SET_DUMPABLE, 0) failed: {error}");
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let options = parse(std::env::args().skip(1))?;
    let hub = Hub::new();
    let screencast = ScreencastHub::new();
    let executor = Arc::new(Executor::new());
    {
        let hub = hub.clone();
        let screencast = screencast.clone();
        let executor = Arc::clone(&executor);
        std::thread::Builder::new()
            .name(String::from("warden-sources"))
            .spawn(move || {
                let sources = sources::run(
                    hub.clone(),
                    screencast,
                    Arc::clone(&executor),
                    options.sources,
                );
                if options.test_prompt {
                    executor.spawn(sources::test_prompt(hub)).detach();
                }
                async_io::block_on(executor.run(sources));
            })
            .context("start the source thread")?;
    }
    match floaters_warden::ui::run(&hub, &screencast) {
        Ok(never) => match never {},
        Err(error) => Err(error.context("the compositor connection ended")),
    }
}
