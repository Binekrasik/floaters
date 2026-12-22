//! The compositor's open-file limit.
//!
//! Every client connection, buffer and sync point holds a descriptor in the compositor, and a busy
//! desktop with games, browsers and video calls can pass the common soft limit of 1024. Past it,
//! libwayland disconnects whichever client sends the next descriptor, and that client's windows
//! vanish while its process keeps running. The compositor raises its soft limit to the hard limit
//! and gives the programs it starts the original back, because some programs still use
//! `select()`, which fails on descriptors above 1023.
//!
//! [`Pressure`] tells when the compositor comes within [`RESERVE`] descriptors of its limit, the
//! point where clients start losing their connections.
use rustix::process::{Pid, Resource, Rlimit, getrlimit, prlimit, setrlimit};
use std::sync::OnceLock;

/// Descriptors kept free below the limit; using any of them counts as reaching the limit.
pub(crate) const RESERVE: u64 = 32;

/// How close the compositor's open descriptors are to its soft limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pressure {
    /// At most nine tenths of the limit are in use.
    Low,
    /// More than nine tenths, but [`RESERVE`] are still free.
    Rising,
    /// Within [`RESERVE`] of the limit, or the count itself failed for want of a descriptor.
    Exhausted,
}

impl Pressure {
    /// The pressure of `open` descriptors under a soft `limit`, where `None` is unlimited.
    pub(crate) fn of(open: u64, limit: Option<u64>) -> Self {
        let Some(limit) = limit else {
            return Self::Low;
        };
        if open.saturating_add(RESERVE) >= limit {
            Self::Exhausted
        } else if open.saturating_mul(10) > limit.saturating_mul(9) {
            Self::Rising
        } else {
            Self::Low
        }
    }

    /// The compositor's current pressure, counting `/proc/self/fd`.
    pub(crate) fn now() -> Self {
        let limit = getrlimit(Resource::Nofile).current;
        match std::fs::read_dir("/proc/self/fd") {
            // The directory's own descriptor is among the entries.
            Ok(entries) => Self::of(
                u64::try_from(entries.count())
                    .unwrap_or(u64::MAX)
                    .saturating_sub(1),
                limit,
            ),
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::MFILE.raw_os_error()) => {
                Self::Exhausted
            }
            Err(error) => {
                tracing::debug!(%error, "count open descriptors");
                Self::Low
            }
        }
    }
}

/// The limit the compositor started with, set once it has raised its own.
static ORIGINAL: OnceLock<Rlimit> = OnceLock::new();

/// Raises the compositor's soft open-file limit to its hard limit.
pub(crate) fn raise() {
    let original = getrlimit(Resource::Nofile);
    let Some(raised) = raised(original) else {
        return;
    };
    match setrlimit(Resource::Nofile, raised) {
        Ok(()) => {
            let _ = ORIGINAL.set(original);
            tracing::debug!(from = ?original.current, to = ?raised.current, "raised the open-file limit");
        }
        Err(error) => tracing::warn!(%error, "raise the open-file limit"),
    }
}

/// Gives the child `pid` the open-file limit the compositor started with.
pub(crate) fn restore_for(pid: u32) {
    let Some(original) = ORIGINAL.get().copied() else {
        return;
    };
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    if let Err(error) = prlimit(Some(pid), Resource::Nofile, original) {
        tracing::warn!(%error, "restore a child's open-file limit");
    }
}

/// `limit` with its soft limit at the hard limit, or `None` when it already is.
fn raised(limit: Rlimit) -> Option<Rlimit> {
    (limit.current != limit.maximum).then_some(Rlimit {
        current: limit.maximum,
        maximum: limit.maximum,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_rises_to_the_hard_limit() {
        let limit = |current, maximum| Rlimit { current, maximum };
        assert_eq!(
            raised(limit(Some(1024), Some(524_288))),
            Some(limit(Some(524_288), Some(524_288)))
        );
        assert_eq!(raised(limit(Some(1024), None)), Some(limit(None, None)));
        assert_eq!(raised(limit(Some(4096), Some(4096))), None);
    }

    #[test]
    fn pressure_rises_past_nine_tenths_and_exhausts_within_the_reserve() {
        assert_eq!(Pressure::of(900, Some(1000)), Pressure::Low);
        assert_eq!(Pressure::of(901, Some(1000)), Pressure::Rising);
        assert_eq!(Pressure::of(967, Some(1000)), Pressure::Rising);
        assert_eq!(Pressure::of(968, Some(1000)), Pressure::Exhausted);
        assert_eq!(Pressure::of(5000, Some(1000)), Pressure::Exhausted);
        assert_eq!(Pressure::of(u64::MAX, None), Pressure::Low);
    }
}
