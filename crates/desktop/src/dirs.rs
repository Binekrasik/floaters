//! Base directories from the XDG Base Directory specification.
//!
//! An empty or relative variable counts as unset, as the specification asks. Lookups read the
//! environment each time and never touch the file system.
use std::{ffi::OsString, path::PathBuf};

/// The user's home directory, from `HOME`.
pub fn home() -> Option<PathBuf> {
    absolute(variable("HOME"))
}

/// `$XDG_CONFIG_HOME`, else `~/.config`.
pub fn config_home() -> Option<PathBuf> {
    base("XDG_CONFIG_HOME", ".config", variable)
}

/// `$XDG_DATA_HOME`, else `~/.local/share`.
pub fn data_home() -> Option<PathBuf> {
    base("XDG_DATA_HOME", ".local/share", variable)
}

/// `$XDG_STATE_HOME`, else `~/.local/state`.
pub fn state_home() -> Option<PathBuf> {
    base("XDG_STATE_HOME", ".local/state", variable)
}

/// The directories in `$XDG_DATA_DIRS`, else `/usr/local/share` and `/usr/share`.
pub fn system_data_dirs() -> Vec<PathBuf> {
    split(variable("XDG_DATA_DIRS"))
}

/// Every data directory, most important first: [`data_home`], then [`system_data_dirs`].
pub fn data_dirs() -> Vec<PathBuf> {
    data_home().into_iter().chain(system_data_dirs()).collect()
}

/// `$XDG_CONFIG_HOME/floaters/shell.toml`, else under `~/.config`: the shell's settings, which
/// other Floaters programs read for their appearance.
pub fn shell_settings() -> Option<PathBuf> {
    Some(config_home()?.join("floaters/shell.toml"))
}

fn variable(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

fn base(
    name: &str,
    fallback: &str,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    absolute(variable(name)).or_else(|| Some(absolute(variable("HOME"))?.join(fallback)))
}

fn split(value: Option<OsString>) -> Vec<PathBuf> {
    let value = value
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::env::split_paths(&value)
        .filter(|path| path.is_absolute())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        base("XDG_CONFIG_HOME", ".config", |name| {
            match name {
                "XDG_CONFIG_HOME" => xdg,
                "HOME" => home,
                _ => None,
            }
            .map(OsString::from)
        })
    }

    #[test]
    fn unusable_variables_fall_back_to_the_home_directory() {
        let fallback = Some(PathBuf::from("/home/me/.config"));
        assert_eq!(config(Some("/conf"), None), Some("/conf".into()));
        assert_eq!(config(None, Some("/home/me")), fallback);
        assert_eq!(config(Some(""), Some("/home/me")), fallback);
        assert_eq!(config(Some("conf"), Some("/home/me")), fallback);
        assert_eq!(config(None, Some("")), None);
        assert_eq!(config(None, None), None);
    }

    #[test]
    fn data_directories_skip_unusable_entries_and_have_a_default() {
        let default: Vec<PathBuf> = vec!["/usr/local/share".into(), "/usr/share".into()];
        assert_eq!(split(None), default);
        assert_eq!(split(Some("".into())), default);
        assert_eq!(
            split(Some("/a::b:/c".into())),
            [PathBuf::from("/a"), PathBuf::from("/c")]
        );
    }
}
