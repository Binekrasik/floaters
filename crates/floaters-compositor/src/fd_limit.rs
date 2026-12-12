//! The compositor's open-file limit.
//!
//! Every client connection, buffer and sync point holds a descriptor in the compositor, and a busy
//! desktop with games, browsers and video calls can pass the common soft limit of 1024. Past it,
//! libwayland disconnects whichever client sends the next descriptor, and that client's windows
//! vanish while its process keeps running. The compositor raises its soft limit to the hard limit
//! and gives the programs it starts the original back, because some programs still use
//! `select()`, which fails on descriptors above 1023.
use rustix::process::{Pid, Resource, Rlimit, getrlimit, prlimit, setrlimit};
use std::sync::OnceLock;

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
}
