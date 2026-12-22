//! Cursor defaults resolved once at startup and passed to the session's child processes.
use floaters_desktop::dirs;
use std::{env, ffi::OsString};

pub(crate) struct Settings {
    pub(crate) name: String,
    pub(crate) size: u32,
    search_path: Option<OsString>,
}

impl Settings {
    /// The same theme at `size` pixels.
    pub(super) fn with_size(&self, size: u32) -> Self {
        Self {
            name: self.name.clone(),
            size,
            search_path: self.search_path.clone(),
        }
    }
    pub(super) fn builtin() -> Self {
        Self {
            name: "default".into(),
            size: 24,
            search_path: None,
        }
    }
    pub(super) fn desktop() -> Self {
        let settings = dirs::config_home()
            .into_iter()
            .flat_map(|config| {
                [
                    config.join("gtk-4.0/settings.ini"),
                    config.join("gtk-3.0/settings.ini"),
                ]
            })
            .filter_map(|path| super::theme::read_bounded(&path, 64 * 1024).ok())
            .filter_map(|bytes| String::from_utf8(bytes).ok())
            .collect::<Vec<_>>();
        let name = env::var("XCURSOR_THEME")
            .ok()
            .filter(|name| valid_name(name))
            .or_else(|| {
                settings.iter().find_map(|text| {
                    setting(text, "gtk-cursor-theme-name").filter(|name| valid_name(name))
                })
            })
            .unwrap_or_else(|| "default".into());
        let size = env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|size| cursor_size(&size))
            .or_else(|| {
                settings.iter().find_map(|text| {
                    setting(text, "gtk-cursor-theme-size").and_then(|size| cursor_size(&size))
                })
            })
            .unwrap_or(24);
        Self {
            name,
            size,
            search_path: search_path(),
        }
    }

    pub(crate) fn environment(&self) -> impl Iterator<Item = (&'static str, OsString)> {
        [
            ("XCURSOR_THEME", Some(OsString::from(&self.name))),
            ("XCURSOR_SIZE", Some(OsString::from(self.size.to_string()))),
            ("XCURSOR_PATH", self.search_path.clone()),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name, value)))
    }
}

fn search_path() -> Option<OsString> {
    if let Some(path) = env::var_os("XCURSOR_PATH").filter(|path| !path.is_empty()) {
        return Some(path);
    }
    let home = dirs::home();
    let mut paths = Vec::new();
    if let Some(data) = dirs::data_home() {
        paths.push(data.join("icons"));
    }
    if let Some(home) = &home {
        paths.push(home.join(".icons"));
    }
    paths.extend(
        dirs::system_data_dirs()
            .into_iter()
            .map(|path| path.join("icons")),
    );
    paths.push("/usr/share/pixmaps".into());
    if let Some(home) = home {
        paths.push(home.join(".cursors"));
    }
    paths.push("/usr/share/cursors/xorg-x11".into());
    match env::join_paths(paths) {
        Ok(path) => Some(path),
        Err(error) => {
            tracing::warn!(?error, "cursor search path cannot be exported");
            None
        }
    }
}

fn cursor_size(value: &str) -> Option<u32> {
    value.parse().ok().filter(|size| (16..=96).contains(size))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

fn setting(text: &str, key: &str) -> Option<String> {
    let mut settings = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            settings = line == "[Settings]";
        } else if settings
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
        {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.into());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_names_fit_xsettings_and_cannot_inject_x_resources() {
        assert!(valid_name("macOS"));
        for name in [
            "",
            "theme\nXcursor.size: 99",
            "theme\r",
            "theme\0",
            &"a".repeat(1025),
        ] {
            assert!(!valid_name(name));
        }
    }

    #[test]
    fn reads_gtk_preferences_only_from_settings_section() {
        let text = "[Other]\ngtk-cursor-theme-name=wrong\n[Settings]\ngtk-cursor-theme-name = 'macOS'\ngtk-cursor-theme-size=24\n";
        assert_eq!(
            setting(text, "gtk-cursor-theme-name").as_deref(),
            Some("macOS")
        );
        assert_eq!(
            cursor_size(&setting(text, "gtk-cursor-theme-size").unwrap()),
            Some(24)
        );
        assert_eq!(cursor_size("0"), None);
        assert_eq!(cursor_size("999999"), None);
    }
}
