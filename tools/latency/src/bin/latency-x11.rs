//! Fullscreen X11 input-registration probe for measuring the Floaters -> Xwayland -> X11 hop.
use anyhow::{Context, Result, bail};
use floaters_latency::{emit, monotonic_ns};
use serde_json::json;
use smithay::reexports::x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Key,
    Motion,
}

struct Arguments {
    mode: Mode,
    expect: usize,
    width: u16,
    height: u16,
}

impl Arguments {
    fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self> {
        let mut mode = None;
        let mut expect = 150usize;
        let mut width = 1920u16;
        let mut height = 1080u16;
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--mode" => {
                    mode = Some(match arguments.next().as_deref() {
                        Some("key") => Mode::Key,
                        Some("motion") => Mode::Motion,
                        _ => bail!("--mode needs key or motion"),
                    });
                }
                "--expect" => {
                    expect = arguments
                        .next()
                        .context("--expect needs a sample count")?
                        .parse()
                        .context("parse --expect")?;
                }
                "--width" => {
                    width = arguments
                        .next()
                        .context("--width needs pixels")?
                        .parse()
                        .context("parse --width")?;
                }
                "--height" => {
                    height = arguments
                        .next()
                        .context("--height needs pixels")?
                        .parse()
                        .context("parse --height")?;
                }
                _ => bail!(
                    "usage: latency-x11 --mode key|motion [--expect N] [--width W] [--height H]"
                ),
            }
        }
        Ok(Self {
            mode: mode.context("--mode is required")?,
            expect,
            width,
            height,
        })
    }
}

fn main() -> Result<()> {
    let args = Arguments::parse(std::env::args().skip(1))?;
    let (conn, screen_num) = RustConnection::connect(None).context("connect to X11 DISPLAY")?;
    let screen = &conn.setup().roots[screen_num];
    let window = conn.generate_id()?;
    let values = CreateWindowAux::new()
        .background_pixel(screen.black_pixel)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::ENTER_WINDOW,
        );
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        0,
        0,
        args.width,
        args.height,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &values,
    )?;
    let net_wm_state = conn.intern_atom(false, b"_NET_WM_STATE")?.reply()?.atom;
    let net_wm_fullscreen = conn
        .intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")?
        .reply()?
        .atom;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        net_wm_state,
        AtomEnum::ATOM,
        &[net_wm_fullscreen],
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"Floaters X11 input probe",
    )?;
    conn.map_window(window)?;
    conn.flush()?;

    let mut ready = false;
    let mut done = false;
    let mut samples = Vec::with_capacity(args.expect);
    loop {
        let event = conn.wait_for_event().context("wait X11 event")?;
        let received_ns = monotonic_ns();
        match event {
            Event::Expose(_) | Event::MapNotify(_) if !ready => {
                ready = true;
                emit(&json!({"event": "ready"}))?;
            }
            Event::KeyPress(_) | Event::KeyRelease(_)
                if ready && !done && args.mode == Mode::Key =>
            {
                samples.push(received_ns);
                if samples.len() >= args.expect {
                    emit(&json!({
                        "event": "samples",
                        "count": samples.len(),
                        "timestamps_ns": samples,
                    }))?;
                    done = true;
                }
            }
            Event::MotionNotify(motion) if ready && args.mode == Mode::Motion => {
                emit(&json!({
                    "event": "motion",
                    "received_ns": received_ns,
                    "x": motion.event_x,
                    "y": motion.event_y,
                }))?;
            }
            Event::DestroyNotify(_) => break,
            _ => {}
        }
    }
    Ok(())
}
