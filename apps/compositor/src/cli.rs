//! Parses bounded command-line settings before opening the session or GPU.
use crate::outputs::modes::ModeSelection;
use anyhow::{Result, bail};
use std::{path::PathBuf, time::Duration};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BackendKind {
    #[default]
    Drm,
    Wayland,
    Headless,
}

/// A simulated output: its modes, the first of which it prefers and starts with, and what its
/// simulated EDID advertises.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent features of a simulated display"
)]
pub(crate) struct HeadlessOutputSpec {
    /// Width, height and refresh rate in Hz of each mode, at most [`MAX_HEADLESS_MODES`].
    pub(crate) modes: Vec<(u32, u32, u32)>,
    /// The output advertises variable refresh rate.
    pub(crate) vrr: bool,
    /// The output advertises HDR metadata.
    pub(crate) hdr: bool,
    /// The output shows the pointer on a simulated cursor plane instead of drawing it.
    pub(crate) cursor_plane: bool,
    /// Connector name, such as `eDP-1` for a laptop's own screen, instead of `Headless-N`.
    pub(crate) connector: Option<String>,
    /// The output shows a client buffer that covers it on a simulated primary plane, without
    /// composition.
    pub(crate) direct_scanout: bool,
    /// How long before a fixed refresh a commit must arrive to show on it, as display hardware
    /// needs; a later one waits for the next refresh.
    pub(crate) commit_deadline: Duration,
    /// Make, model and serial of the simulated EDID.
    pub(crate) edid: Option<(String, String, Option<String>)>,
}
impl HeadlessOutputSpec {
    pub(crate) fn single(width: u32, height: u32, refresh_hz: u32) -> Self {
        Self {
            modes: vec![(width, height, refresh_hz)],
            vrr: false,
            hdr: false,
            cursor_plane: false,
            connector: None,
            direct_scanout: false,
            commit_deadline: Duration::ZERO,
            edid: None,
        }
    }
    /// The preferred mode, which the output starts with.
    pub(crate) fn preferred(&self) -> (u32, u32, u32) {
        self.modes.first().copied().unwrap_or((1920, 1080, 60))
    }
}
/// Most modes one simulated output lists.
pub(crate) const MAX_HEADLESS_MODES: usize = 16;
/// Longest simulated time between a commit and the refresh that shows it, in microseconds.
const MAX_COMMIT_DEADLINE_US: u16 = 10_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PointerSettings {
    pub(crate) profile: Option<smithay::reexports::input::AccelProfile>,
    pub(crate) speed: Option<f64>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Command-line switches control independent settings"
)]
pub(crate) struct Options {
    pub(crate) socket: Option<String>,
    pub(crate) device: Option<PathBuf>,
    pub(crate) check: bool,
    pub(crate) backend: BackendKind,
    pub(crate) headless_outputs: Vec<HeadlessOutputSpec>,
    pub(crate) input_socket: Option<PathBuf>,
    pub(crate) test_input: bool,
    pub(crate) mode_selection: ModeSelection,
    pub(crate) composition: floaters_vulkan::Composition,
    pub(crate) pointer: PointerSettings,
    pub(crate) latency_trace: bool,
    pub(crate) frame_trace: bool,
    /// Schedule the event loop in real time where the system allows it.
    pub(crate) realtime: bool,
    /// Draw the performance overlay on the primary output.
    pub(crate) perf_overlay: bool,
    pub(crate) shell: bool,
    pub(crate) xwayland: bool,
    pub(crate) config: Option<PathBuf>,
    pub(crate) safe_mode: bool,
    /// Ask floaters-warden to show a test prompt at startup.
    pub(crate) test_prompt: bool,
    /// Start floaters-warden in headless mode.
    pub(crate) warden: bool,
    /// Follow logind's lock and sleep signals and the lid in headless mode.
    pub(crate) logind: bool,
}
impl Options {
    pub(crate) fn parse() -> Result<Option<Self>> {
        Self::parse_arguments(std::env::args().skip(1))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "CLI flags are parsed in one flat match for readability"
    )]
    fn parse_arguments(mut arguments: impl Iterator<Item = String>) -> Result<Option<Self>> {
        let mut result = Self {
            socket: None,
            device: None,
            check: false,
            backend: BackendKind::Drm,
            headless_outputs: Vec::new(),
            input_socket: None,
            test_input: false,
            mode_selection: ModeSelection::Preferred,
            composition: floaters_vulkan::Composition::default(),
            pointer: PointerSettings::default(),
            latency_trace: false,
            frame_trace: false,
            realtime: true,
            perf_overlay: false,
            shell: false,
            xwayland: true,
            config: None,
            safe_mode: false,
            test_prompt: false,
            warden: false,
            logind: false,
        };
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--help" | "-h" => {
                    println!(
                        "Floaters Wayland compositor\n\nUsage: floaters [--backend drm|wayland|headless] [--socket NAME] [--device PATH] [--max-refresh-rate] [--check]\n\n--backend drm      Use DRM/KMS, GBM, libseat, and libinput on a local VT\n--backend wayland  Run as a Vulkan Wayland client in the current desktop\n--backend headless Run simulated Vulkan outputs on a DRM render node without KMS\n--wayland          Alias for --backend wayland\n--headless-output  Add a simulated output in headless mode (repeatable, up to 16): WxH@HZ, optionally more modes after commas and ;vrr, ;hdr, ;cursor-plane, ;direct-scanout, ;commit-deadline=MICROSECONDS, ;connector=NAME or ;edid=MAKE:MODEL[:SERIAL]\n--input-socket P   Bind an event-driven private simulated-input socket in headless mode\n--socket NAME      Bind a named Wayland socket\n--device PATH      Select a DRM primary or render device for native/headless backends\n--max-refresh-rate Use each native output's highest refresh at its preferred resolution\n--composition Q    Composite native or headless outputs adaptively (default), or only on a compute or graphics queue\n--check            Probe DRM connectors and Vulkan capabilities without modesetting\n--pointer-accel    Select flat or adaptive libinput acceleration\n--pointer-speed    Set libinput speed between -1 and 1\n--config PATH     Read and watch this TOML source\n--safe-mode       Use compiled safe preferences and ignore launch preference overrides\n--latency-trace    Report bounded timing samples every five seconds\n--frame-trace      Log every completed native or headless flip with per-stage timings\n--no-realtime      Keep the event loop out of real-time CPU scheduling\n--perf-overlay     Show frame rate, frame times and GPU engine use in the primary output's top-left corner\n--shell            Start the Floaters taskbar and application launcher; without it, a switcher-only shell draws Alt+Tab\n--no-xwayland      Disable X11 application support\n--test-input       Enable isolated input injection through IPC in Wayland or headless mode\n--test-prompt      Have floaters-warden show a test prompt at startup\n--warden           Start floaters-warden in headless mode\n--logind           Follow logind's Lock, Unlock and sleep signals and the laptop lid in headless mode\n\nCtrl+Alt+Delete or Ctrl+Alt+Escape asks to exit; five presses within two seconds exit at once. Super+L locks the session. Ctrl+Alt+Shift+Backspace reverts previews and resets policy preferences."
                    );
                    return Ok(None);
                }
                "--latency-trace" => result.latency_trace = true,
                "--frame-trace" => result.frame_trace = true,
                "--no-realtime" => result.realtime = false,
                "--perf-overlay" => result.perf_overlay = true,
                "--config" => {
                    result.config = Some(
                        arguments
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--config needs a path"))?
                            .into(),
                    );
                }
                "--safe-mode" => result.safe_mode = true,
                "--shell" => result.shell = true,
                "--no-xwayland" => result.xwayland = false,
                "--pointer-accel" => {
                    result.pointer.profile = Some(match arguments.next().as_deref() {
                        Some("flat") => smithay::reexports::input::AccelProfile::Flat,
                        Some("adaptive") => smithay::reexports::input::AccelProfile::Adaptive,
                        _ => bail!("--pointer-accel needs flat or adaptive"),
                    });
                }
                "--pointer-speed" => {
                    result.pointer.speed = Some(parse_pointer_speed(arguments.next())?);
                }
                "--test-input" => result.test_input = true,
                "--test-prompt" => result.test_prompt = true,
                "--warden" => result.warden = true,
                "--logind" => result.logind = true,
                "--wayland" => result.backend = BackendKind::Wayland,
                "--headless-output" => {
                    if result.headless_outputs.len() >= 16 {
                        bail!("at most 16 --headless-output entries are supported");
                    }
                    result
                        .headless_outputs
                        .push(parse_headless_output(arguments.next().as_deref())?);
                }
                "--input-socket" => {
                    result.input_socket = Some(
                        arguments
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--input-socket needs a path"))?
                            .into(),
                    );
                }
                "--check" => result.check = true,
                "--max-refresh-rate" => result.mode_selection = ModeSelection::MaxRefreshRate,
                "--composition" => {
                    result.composition = parse_composition(arguments.next().as_deref())?;
                }
                "--socket" => {
                    let name = arguments
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--socket needs a name"))?;
                    if name.is_empty()
                        || name.len() > 96
                        || name.contains('/')
                        || name == "."
                        || name == ".."
                    {
                        bail!("socket name must contain 1–96 characters without path separators");
                    }
                    result.socket = Some(name);
                }
                "--device" => {
                    result.device = Some(
                        arguments
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--device needs a path"))?
                            .into(),
                    );
                }
                "--backend" => {
                    let backend = arguments
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--backend needs a value"))?;
                    match backend.as_str() {
                        "drm" => result.backend = BackendKind::Drm,
                        "wayland" => result.backend = BackendKind::Wayland,
                        "headless" => result.backend = BackendKind::Headless,
                        _ => bail!("unknown backend {backend:?}; use drm, wayland, or headless"),
                    }
                }
                _ => bail!("unknown argument {argument:?}; use --help"),
            }
        }
        if result.safe_mode {
            result.pointer = PointerSettings::default();
            result.mode_selection = ModeSelection::Preferred;
        }
        result.validate_backend()?;
        Ok(Some(result))
    }
    fn validate_backend(&self) -> Result<()> {
        if self.backend != BackendKind::Drm && self.check {
            bail!("--check probes DRM capabilities; use the DRM backend for capability checks");
        }
        if self.backend == BackendKind::Wayland && self.device.is_some() {
            bail!("--device applies to the DRM and headless backends");
        }
        if self.backend != BackendKind::Drm && self.mode_selection == ModeSelection::MaxRefreshRate
        {
            bail!("--max-refresh-rate applies to the DRM backend");
        }
        if self.backend == BackendKind::Wayland
            && self.composition != floaters_vulkan::Composition::default()
        {
            bail!("--composition applies to the DRM and headless backends");
        }
        if self.backend == BackendKind::Wayland && self.frame_trace {
            bail!("--frame-trace applies to the DRM and headless backends");
        }
        if self.backend == BackendKind::Wayland && !self.realtime {
            bail!("--no-realtime applies to the DRM and headless backends");
        }
        if self.backend == BackendKind::Wayland && self.perf_overlay {
            bail!("--perf-overlay applies to the DRM and headless backends");
        }
        if self.backend != BackendKind::Drm && self.pointer != PointerSettings::default() {
            bail!("pointer acceleration settings apply to the DRM backend");
        }
        if self.test_input && self.backend == BackendKind::Drm {
            bail!("--test-input requires --backend wayland or --backend headless");
        }
        if self.backend != BackendKind::Headless && !self.headless_outputs.is_empty() {
            bail!("--headless-output requires --backend headless");
        }
        if self.backend != BackendKind::Headless && self.input_socket.is_some() {
            bail!("--input-socket requires --backend headless");
        }
        if self.backend != BackendKind::Headless && self.logind {
            bail!("--logind requires --backend headless; the DRM backend always follows logind");
        }
        Ok(())
    }
}

const HEADLESS_OUTPUT_USAGE: &str = "--headless-output takes WxH@HZ[,WxH@HZ...][;vrr][;hdr][;cursor-plane][;direct-scanout][;commit-deadline=MICROSECONDS][;connector=NAME][;edid=MAKE:MODEL[:SERIAL]]";

fn parse_headless_mode(raw: &str) -> Result<(u32, u32, u32)> {
    let usage = || anyhow::anyhow!("{HEADLESS_OUTPUT_USAGE}, got {raw:?}");
    let (dimensions, refresh) = raw.split_once('@').ok_or_else(usage)?;
    let (width, height) = dimensions.split_once('x').ok_or_else(usage)?;
    let width: u32 = width.parse()?;
    let height: u32 = height.parse()?;
    let refresh_hz: u32 = refresh.parse()?;
    if !(64..=7680).contains(&width)
        || !(64..=4320).contains(&height)
        || !(1..=1000).contains(&refresh_hz)
    {
        bail!("--headless-output dimensions must be 64..=7680 x 64..=4320 and refresh 1..=1000 Hz");
    }
    Ok((width, height, refresh_hz))
}

fn parse_edid_name(name: &str) -> Result<String> {
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        bail!("--headless-output edid names need 1 to 64 bytes without control characters");
    }
    Ok(name.to_owned())
}

fn parse_connector_name(name: &str) -> Result<String> {
    let valid = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    if name.is_empty() || name.len() > 32 || !name.bytes().all(valid) {
        bail!("--headless-output connector names need 1 to 32 letters, digits or dashes");
    }
    Ok(name.to_owned())
}

fn parse_headless_output(value: Option<&str>) -> Result<HeadlessOutputSpec> {
    let raw = value.ok_or_else(|| anyhow::anyhow!("{HEADLESS_OUTPUT_USAGE}"))?;
    let mut parts = raw.split(';');
    let modes = parts
        .next()
        .unwrap_or_default()
        .split(',')
        .map(parse_headless_mode)
        .collect::<Result<Vec<_>>>()?;
    if modes.len() > MAX_HEADLESS_MODES {
        bail!("--headless-output lists at most {MAX_HEADLESS_MODES} modes");
    }
    let mut spec = HeadlessOutputSpec {
        modes,
        vrr: false,
        hdr: false,
        cursor_plane: false,
        connector: None,
        direct_scanout: false,
        commit_deadline: Duration::ZERO,
        edid: None,
    };
    for flag in parts {
        match flag {
            "vrr" => spec.vrr = true,
            "hdr" => spec.hdr = true,
            "cursor-plane" => spec.cursor_plane = true,
            _ if flag.starts_with("connector=") => {
                spec.connector = flag
                    .strip_prefix("connector=")
                    .map(parse_connector_name)
                    .transpose()?;
            }
            "direct-scanout" => spec.direct_scanout = true,
            _ if flag.starts_with("commit-deadline=") => {
                let micros = flag
                    .strip_prefix("commit-deadline=")
                    .and_then(|micros| micros.parse::<u16>().ok())
                    .filter(|micros| *micros <= MAX_COMMIT_DEADLINE_US)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "--headless-output commit-deadline must be 0 to {MAX_COMMIT_DEADLINE_US} microseconds"
                        )
                    })?;
                spec.commit_deadline = Duration::from_micros(micros.into());
            }
            _ => {
                let identity = flag
                    .strip_prefix("edid=")
                    .ok_or_else(|| anyhow::anyhow!("{HEADLESS_OUTPUT_USAGE}, got {raw:?}"))?;
                let mut names = identity.split(':');
                let make = parse_edid_name(names.next().unwrap_or_default())?;
                let product = parse_edid_name(names.next().unwrap_or_default())?;
                let serial = names.next().map(parse_edid_name).transpose()?;
                if names.next().is_some() {
                    bail!("{HEADLESS_OUTPUT_USAGE}, got {raw:?}");
                }
                spec.edid = Some((make, product, serial));
            }
        }
    }
    Ok(spec)
}

fn parse_pointer_speed(value: Option<String>) -> Result<f64> {
    let speed: f64 = value
        .ok_or_else(|| anyhow::anyhow!("--pointer-speed needs a number"))?
        .parse()?;
    if !speed.is_finite() || !(-1.0..=1.0).contains(&speed) {
        bail!("--pointer-speed must be between -1 and 1");
    }
    Ok(speed)
}

fn parse_composition(value: Option<&str>) -> Result<floaters_vulkan::Composition> {
    match value {
        Some("adaptive") => Ok(floaters_vulkan::Composition::Adaptive),
        Some("compute") => Ok(floaters_vulkan::Composition::Compute),
        Some("graphics") => Ok(floaters_vulkan::Composition::Graphics),
        _ => bail!("--composition needs adaptive, compute or graphics"),
    }
}

#[cfg(test)]
mod tests {
    use super::{BackendKind, HeadlessOutputSpec, ModeSelection, Options, parse_headless_output};

    #[test]
    fn max_refresh_rate_is_opt_in_for_native_outputs() {
        let defaults = Options::parse_arguments(std::iter::empty())
            .unwrap()
            .unwrap();
        assert_eq!(defaults.mode_selection, ModeSelection::Preferred);

        let options = Options::parse_arguments(
            ["--max-refresh-rate", "--backend", "drm"]
                .into_iter()
                .map(String::from),
        )
        .unwrap()
        .unwrap();
        assert_eq!(options.mode_selection, ModeSelection::MaxRefreshRate);
        assert_eq!(options.backend, BackendKind::Drm);
    }

    #[test]
    fn headless_backend_parses_multiple_outputs_and_composition() {
        let parse = |arguments: &[&str]| {
            Options::parse_arguments(arguments.iter().copied().map(String::from))
        };
        let options = parse(&[
            "--backend",
            "headless",
            "--headless-output",
            "1920x1080@165",
            "--headless-output",
            "1920x1080@165",
            "--composition",
            "graphics",
            "--frame-trace",
            "--perf-overlay",
            "--input-socket",
            "/tmp/test-in.sock",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(options.backend, BackendKind::Headless);
        assert_eq!(
            options.headless_outputs,
            vec![
                HeadlessOutputSpec::single(1920, 1080, 165),
                HeadlessOutputSpec::single(1920, 1080, 165),
            ]
        );
        assert_eq!(options.composition, floaters_vulkan::Composition::Graphics);
        assert!(options.frame_trace);
        assert!(options.perf_overlay);
        assert!(parse(&["--wayland", "--perf-overlay"]).is_err());
        assert!(parse(&["--headless-output", "1920x1080@165"]).is_err());
        assert!(parse(&["--backend", "headless", "--headless-output", "10x10@165"]).is_err());
        assert!(parse(&["--backend", "headless", "--headless-output", "1920x1080@0"]).is_err());
    }

    #[test]
    fn headless_outputs_take_mode_lists_and_simulated_edid_flags() {
        let spec = parse_headless_output(Some(
            "2560x1440@165,1920x1080@60;vrr;hdr;cursor-plane;direct-scanout;commit-deadline=850;connector=eDP-1;edid=MSI:G2712:SN-1",
        ))
        .unwrap();
        assert_eq!(spec.modes, [(2560, 1440, 165), (1920, 1080, 60)]);
        assert_eq!(spec.preferred(), (2560, 1440, 165));
        assert!(spec.vrr && spec.hdr && spec.cursor_plane && spec.direct_scanout);
        assert_eq!(spec.commit_deadline, std::time::Duration::from_micros(850));
        assert_eq!(spec.connector.as_deref(), Some("eDP-1"));
        assert_eq!(
            spec.edid,
            Some(("MSI".into(), "G2712".into(), Some("SN-1".into())))
        );
        let plain = parse_headless_output(Some("1280x1024@75;edid=Samsung:S27F358")).unwrap();
        assert_eq!(plain.edid, Some(("Samsung".into(), "S27F358".into(), None)));
        assert!(!plain.vrr && !plain.hdr && !plain.cursor_plane && !plain.direct_scanout);
        for bad in [
            "1280x1024@75;bogus",
            "1280x1024@75;commit-deadline=",
            "1280x1024@75;commit-deadline=-1",
            "1280x1024@75;commit-deadline=10001",
            "1280x1024@75;edid=MSI",
            "1280x1024@75;edid=MSI::",
            "1280x1024@75;edid=a:b:c:d",
            "1280x1024@75,",
            "1280x1024@75,64x64@2000",
            &format!("1280x1024@75;edid={}:x", "m".repeat(65)),
            &["1920x1080@60"; 17].join(","),
        ] {
            assert!(parse_headless_output(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn composition_queue_defaults_to_adaptive_and_applies_to_drm_only() {
        let parse = |arguments: &[&str]| {
            Options::parse_arguments(arguments.iter().copied().map(String::from))
        };
        let defaults = parse(&[]).unwrap().unwrap();
        assert_eq!(defaults.composition, floaters_vulkan::Composition::Adaptive);
        let compute = parse(&["--composition", "compute"]).unwrap().unwrap();
        assert_eq!(compute.composition, floaters_vulkan::Composition::Compute);
        let graphics = parse(&["--composition", "graphics"]).unwrap().unwrap();
        assert_eq!(graphics.composition, floaters_vulkan::Composition::Graphics);
        assert!(parse(&["--composition"]).is_err());
        assert!(parse(&["--composition", "vertex"]).is_err());
        assert!(parse(&["--wayland", "--composition", "graphics"]).is_err());
    }

    #[test]
    fn real_time_scheduling_is_opt_out_and_never_applies_to_the_nested_backend() {
        let parse = |arguments: &[&str]| {
            Options::parse_arguments(arguments.iter().copied().map(String::from))
        };
        assert!(parse(&[]).unwrap().unwrap().realtime);
        assert!(!parse(&["--no-realtime"]).unwrap().unwrap().realtime);
        assert!(parse(&["--wayland"]).is_ok());
        assert!(parse(&["--wayland", "--no-realtime"]).is_err());
    }

    #[test]
    fn nested_backend_rejects_max_refresh_rate_in_either_argument_order() {
        for arguments in [
            vec!["--wayland", "--max-refresh-rate"],
            vec!["--max-refresh-rate", "--backend", "wayland"],
        ] {
            let error = Options::parse_arguments(arguments.into_iter().map(String::from))
                .err()
                .expect("native mode selection requires the DRM backend");
            assert_eq!(
                error.to_string(),
                "--max-refresh-rate applies to the DRM backend"
            );
        }
    }
}

#[cfg(test)]
mod pointer_tests {
    use super::*;
    #[test]
    fn pointer_comparison_settings_are_explicit_and_bounded() {
        for invalid in ["NaN", "inf", "-1.1", "1.1", "oops"] {
            assert!(
                Options::parse_arguments(
                    ["--pointer-speed", invalid].into_iter().map(String::from)
                )
                .is_err()
            );
        }
        let options = Options::parse_arguments(
            [
                "--pointer-accel",
                "flat",
                "--pointer-speed",
                "-0.5",
                "--latency-trace",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            options.pointer.profile,
            Some(smithay::reexports::input::AccelProfile::Flat)
        );
        assert_eq!(options.pointer.speed, Some(-0.5));
        assert!(options.latency_trace);
        assert!(
            Options::parse_arguments(
                ["--wayland", "--pointer-accel", "flat"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
    }
}
