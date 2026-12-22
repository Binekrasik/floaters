//! Takes the display from the kmscon console for the native backend and hands it back on exit.
//!
//! kmscon draws its terminal through DRM and holds DRM master on the VT it serves, so a
//! compositor started from its shell cannot modeset. kmscon releases the display when its
//! terminal receives `ESC ] setBackground BEL` and takes it back on `ESC ] setForeground BEL`.
//! It handles both while parsing terminal output and ignores repeats, so a launch through
//! `kmscon-launch-gui`, which sends the same sequences, still works.
//!
//! Detection: some ancestor process is named `kmscon`. A shell inside tmux on kmscon is not
//! detected, because the tmux server does not descend from the shell that started the client.
//! Errors: everything here is best effort and only logged. When kmscon keeps the display, the
//! DRM device setup reports the failure.
use std::{fs, fs::File, io::Write, thread, time::Duration};

const RELEASE: &[u8] = b"\x1b]setBackground\x07";
const RESTORE: &[u8] = b"\x1b]setForeground\x07";
/// The wait `kmscon-launch-gui` uses between asking for the display and opening it.
const RELEASE_GRACE: Duration = Duration::from_millis(200);
const VT_POLL: Duration = Duration::from_millis(250);
const ACTIVE_VT: &str = "/sys/class/tty/tty0/active";
/// Process trees are shallow; the cap only guards against a malformed `/proc` read looping.
const MAX_ANCESTORS: usize = 64;

/// The display released by kmscon. Dropping it gives the display back.
///
/// Declare it before anything that holds the DRM device, so the device closes first.
pub(crate) struct ConsoleHandoff {
    terminal: File,
    /// The VT active at release, such as `tty3`. `None` when sysfs could not be read.
    vt: Option<String>,
}

impl ConsoleHandoff {
    /// Asks kmscon to release the display, then waits for it to do so.
    ///
    /// Returns `None` without side effects when Floaters does not run under kmscon. Blocks for
    /// [`RELEASE_GRACE`] after sending the request.
    pub(crate) fn release() -> Option<Self> {
        if !has_ancestor_named(
            std::os::unix::process::parent_id(),
            "kmscon",
            read_process_status,
        ) {
            return None;
        }
        let mut terminal = match File::options().write(true).open("/dev/tty") {
            Ok(terminal) => terminal,
            Err(error) => {
                tracing::warn!(%error, "running under kmscon without a controlling terminal; it keeps the display");
                return None;
            }
        };
        if let Err(error) = terminal.write_all(RELEASE) {
            tracing::warn!(%error, "ask kmscon to release the display");
            return None;
        }
        let vt = read_active_vt();
        tracing::info!(vt = vt.as_deref(), "kmscon released the display");
        thread::sleep(RELEASE_GRACE);
        Some(Self { terminal, vt })
    }
}

impl Drop for ConsoleHandoff {
    fn drop(&mut self) {
        // Told to resume while its VT is in the background, kmscon tries to restore that VT,
        // so wait until the user is back on it, as kmscon-launch-gui does.
        if let Some(vt) = &self.vt {
            let mut announced = false;
            while let Some(active) = read_active_vt()
                && &active != vt
            {
                if !announced {
                    tracing::info!(%vt, "waiting for the terminal to become active to restore kmscon");
                    announced = true;
                }
                thread::sleep(VT_POLL);
            }
        }
        if let Err(error) = self.terminal.write_all(RESTORE) {
            tracing::warn!(%error, "ask kmscon to take back the display");
        }
    }
}

fn read_active_vt() -> Option<String> {
    fs::read_to_string(ACTIVE_VT)
        .ok()
        .map(|active| active.trim().to_owned())
        .filter(|active| !active.is_empty())
}

fn read_process_status(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/status")).ok()
}

/// Walks parent links from `pid` to init, looking for a process whose name is `name`.
fn has_ancestor_named(
    mut pid: u32,
    name: &str,
    mut read_status: impl FnMut(u32) -> Option<String>,
) -> bool {
    for _ in 0..MAX_ANCESTORS {
        if pid <= 1 {
            return false;
        }
        let Some(status) = read_status(pid) else {
            return false;
        };
        let Some((process, parent)) = parse_status(&status) else {
            return false;
        };
        if process == name {
            return true;
        }
        pid = parent;
    }
    false
}

/// Extracts the `Name` and `PPid` fields from a `/proc/<pid>/status` text.
fn parse_status(status: &str) -> Option<(&str, u32)> {
    let mut name = None;
    let mut parent = None;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("Name:") {
            name = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("PPid:") {
            parent = value.trim().parse().ok();
        }
    }
    Some((name?, parent?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(name: &str, parent: u32) -> String {
        format!("Name:\t{name}\nUmask:\t0022\nState:\tS (sleeping)\nPid:\t9\nPPid:\t{parent}\n")
    }

    #[test]
    fn parses_name_and_parent() {
        assert_eq!(parse_status(&status("bash", 4086)), Some(("bash", 4086)));
        assert_eq!(parse_status("Name:\tbash\n"), None);
    }

    #[test]
    fn finds_kmscon_above_login_and_shell() {
        let tree = |pid| match pid {
            30 => Some(status("bash", 20)),
            20 => Some(status("login", 10)),
            10 => Some(status("kmscon", 1)),
            _ => None,
        };
        assert!(has_ancestor_named(30, "kmscon", tree));
    }

    #[test]
    fn stops_at_init_and_unreadable_or_cyclic_entries() {
        let to_init = |pid| (pid == 30).then(|| status("bash", 1));
        assert!(!has_ancestor_named(30, "kmscon", to_init));
        assert!(!has_ancestor_named(30, "kmscon", |_| None));
        let cycle = |pid| Some(status("bash", if pid == 30 { 31 } else { 30 }));
        assert!(!has_ancestor_named(30, "kmscon", cycle));
    }
}
