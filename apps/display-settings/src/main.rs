//! `floaters-display-settings`: the display settings window of a Floaters session.
//!
//! ```text
//! floaters-display-settings [--fixture PATH]
//! ```
//!
//! It talks to the compositor at `FLOATERS_SOCKET`, else `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY.floaters-ipc`.
//! `--fixture PATH` reads a canned `config.outputs` reply from a JSON file instead, so the window
//! works without a compositor; Apply then takes effect at once.
use anyhow::{Context as _, Result, bail};
use floaters_display::{
    app::{DisplaySettings, Source, window},
    model::Topology,
};
use floaters_ui::appearance::Appearance;
use std::{collections::BTreeMap, io::Read, path::Path};

const USAGE: &str = "floaters-display-settings [--fixture PATH]";
/// The largest fixture read, matching the compositor's response limit.
const MAX_FIXTURE: u64 = 1_048_576;

fn fixture(path: &Path) -> Result<Topology> {
    let mut text = String::new();
    std::fs::File::open(path)
        .with_context(|| format!("open {}", path.display()))?
        .take(MAX_FIXTURE + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("read {}", path.display()))?;
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_FIXTURE {
        bail!("{} exceeds 1 MiB", path.display());
    }
    let outputs = serde_json::from_str(&text)
        .with_context(|| format!("parse {} as a config.outputs reply", path.display()))?;
    Ok(Topology {
        outputs,
        stored_rules: Vec::new(),
        session_sizes: BTreeMap::new(),
    })
}

fn source(mut arguments: impl Iterator<Item = String>) -> Result<Source> {
    let mut source = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--fixture" => {
                let path = arguments.next().context("--fixture needs a path")?;
                source = Some(Source::Fixture(Box::new(fixture(Path::new(&path))?)));
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}\nusage: {USAGE}"),
        }
    }
    match source {
        Some(source) => Ok(source),
        None => floaters_ipc::default_socket_path()
            .map(Source::Compositor)
            .context("set FLOATERS_SOCKET, or XDG_RUNTIME_DIR and WAYLAND_DISPLAY"),
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let source = source(std::env::args().skip(1))?;
    let app = DisplaySettings::new(source, Appearance::load());
    thornyui_app::run(app, window()).context("the window failed")
}
