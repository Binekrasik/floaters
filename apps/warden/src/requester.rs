//! Turns what a source knows about the requester into a name and icon.
//!
//! The dialog only claims what the source can vouch for: a process ID from polkitd, an app ID
//! verified by xdg-desktop-portal, or nothing.
use crate::prompt::{Basis, Requester};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// The process `pid`, as polkitd or a socket peer credential reported it.
///
/// A process inside Flatpak is named after its app's desktop entry. Any other process is named
/// after its executable, which the process controls, so the dialog shows it as a program name
/// rather than as an application it claims to be.
pub fn from_pid(pid: u32) -> Requester {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    if let Some(app_id) = flatpak_app_id(&proc) {
        let mut requester = from_app_id(&app_id);
        requester.sandbox_id = Some(app_id);
        requester.basis = Basis::Process;
        return requester;
    }
    let name = fs::read_link(proc.join("exe"))
        .ok()
        .and_then(|exe| {
            exe.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .or_else(|| {
            fs::read_to_string(proc.join("comm"))
                .ok()
                .map(|comm| comm.trim_end().to_owned())
        })
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => Requester {
            name,
            icon: None,
            sandbox_id: None,
            basis: Basis::Process,
        },
        None => Requester::unknown(),
    }
}

/// The application `app_id`, as xdg-desktop-portal verified it. An empty ID is a host process
/// the portal could not identify.
pub fn from_app_id(app_id: &str) -> Requester {
    if app_id.is_empty() || !valid_app_id(app_id) {
        return Requester::unknown();
    }
    let entry = find_desktop_entry(app_id).and_then(|path| fs::read_to_string(path).ok());
    let (name, icon) = entry
        .as_deref()
        .map(parse_desktop_entry)
        .unwrap_or_default();
    Requester {
        name: name.unwrap_or_else(|| app_id.to_owned()),
        icon,
        sandbox_id: None,
        basis: Basis::AppId,
    }
}

/// Reads `[Application] name=` from a Flatpak process's `.flatpak-info`, which bubblewrap mounts
/// read-only at the root of the sandbox.
fn flatpak_app_id(proc: &Path) -> Option<String> {
    let info = fs::read_to_string(proc.join("root/.flatpak-info")).ok()?;
    let mut in_application = false;
    for line in info.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_application = line == "[Application]";
        } else if in_application && let Some(name) = line.strip_prefix("name=") {
            return valid_app_id(name).then(|| name.to_owned());
        }
    }
    None
}

/// Whether `app_id` is a plausible reverse-DNS application ID, so it can't escape the
/// applications directory when it becomes a file name.
fn valid_app_id(app_id: &str) -> bool {
    app_id.len() <= 255
        && !app_id.starts_with('.')
        && app_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn find_desktop_entry(app_id: &str) -> Option<PathBuf> {
    let file = format!("{app_id}.desktop");
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| String::from("/usr/local/share:/usr/share"));
    home.into_iter()
        .chain(
            dirs.split(':')
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        )
        .map(|dir| dir.join("applications").join(&file))
        .find(|path| path.is_file())
}

/// `Name` and `Icon` from a desktop entry's `[Desktop Entry]` group, untranslated.
fn parse_desktop_entry(entry: &str) -> (Option<String>, Option<String>) {
    let (mut name, mut icon) = (None, None);
    let mut in_entry = false;
    for line in entry.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(value) = line.strip_prefix("Name=") {
            name.get_or_insert_with(|| value.to_owned());
        } else if let Some(value) = line.strip_prefix("Icon=") {
            icon.get_or_insert_with(|| value.to_owned());
        }
    }
    (
        name.filter(|n| !n.is_empty()),
        icon.filter(|i| !i.is_empty()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entries_give_the_untranslated_name_and_icon() {
        let entry = "[Desktop Entry]\nName[cs]=Kalkulačka\nName=Calculator\nIcon=calc\n\
                     [Desktop Action new]\nName=New\nIcon=other\n";
        assert_eq!(
            parse_desktop_entry(entry),
            (Some("Calculator".to_owned()), Some("calc".to_owned()))
        );
    }

    #[test]
    fn app_ids_cannot_name_other_paths() {
        assert!(valid_app_id("org.gnome.Calculator"));
        assert!(!valid_app_id("../../etc/passwd"));
        assert!(!valid_app_id("a/b"));
        assert!(!valid_app_id(".hidden"));
        assert_eq!(from_app_id("../x").basis, Basis::Unknown);
    }

    #[test]
    fn the_current_process_is_named_after_its_executable() {
        let requester = from_pid(std::process::id());
        assert_eq!(requester.basis, Basis::Process);
        assert_ne!(requester.name, "");
    }
}
