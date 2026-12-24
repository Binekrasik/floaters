//! Diagnostic clients for input-to-response presentation and output pixel observation.
//!
//! Each process owns one Wayland connection. All timestamps ending in `_ns` use Linux
//! `CLOCK_MONOTONIC`. Server capture timestamps have a separate, unspecified clock origin.
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::Write};

pub mod buffers;

/// Fixed response colors in XRGB8888, indexed by the pointer's half of the probe window.
pub const COLORS: [u32; 2] = [0x00e8_3048, 0x0028_b8e8];

/// Returns `CLOCK_MONOTONIC` nanoseconds shared with the Python injector on this host.
///
/// # Panics
/// Panics if the system clock is negative or cannot fit in `u64` nanoseconds.
pub fn monotonic_ns() -> u64 {
    let at = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let seconds = u64::try_from(at.tv_sec).expect("CLOCK_MONOTONIC seconds are nonnegative");
    let nanos = u64::try_from(at.tv_nsec).expect("CLOCK_MONOTONIC nanoseconds are nonnegative");
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|seconds| seconds.checked_add(nanos))
        .expect("CLOCK_MONOTONIC fits u64 nanoseconds")
}

/// Joins the split `wp_presentation_feedback.presented` timestamp, or `None` if it overflows.
pub fn presented_ns(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> Option<u64> {
    ((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo))
        .checked_mul(1_000_000_000)?
        .checked_add(u64::from(tv_nsec))
}

/// Writes and flushes one JSON event. Output errors stop the diagnostic process.
///
/// # Errors
/// Returns serialization or standard-output failures.
pub fn emit(event: &serde_json::Value) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, event)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

/// Creates a private, fixed-size shared-memory file, capped at 64 MiB.
///
/// # Errors
/// Returns errors for unsupported sizes, allocation or file operations.
pub fn shared_file(bytes: usize) -> Result<File> {
    ensure!(
        (4..=64 * 1024 * 1024).contains(&bytes),
        "SHM size exceeds diagnostic limit"
    );
    let fd = rustix::fs::memfd_create(c"floaters-latency", rustix::fs::MemfdFlags::CLOEXEC)
        .context("create diagnostic SHM")?;
    let file = File::from(fd);
    file.set_len(u64::try_from(bytes)?)?;
    Ok(file)
}
