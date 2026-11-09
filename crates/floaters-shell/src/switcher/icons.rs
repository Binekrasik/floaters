//! Desktop-entry aliases and application icons as GPUI images, with a built-in fallback.
//!
//! Loading reads files and rasterizes, so it runs on GPUI's background executor. Files are bounded
//! in size and SVG references to other files are ignored.
use floaters_ui::images::{fallback_icon as fallback, load_icon, read_bounded};
use gpui::RenderImage;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

/// The cache key for `app_id`; lookups ignore case like the desktop-entry aliases.
pub(crate) fn key(app_id: &str) -> String {
    app_id.to_lowercase()
}

/// Finds and decodes the icon named `name`, a window app ID or desktop icon name, at
/// `physical_size`, or the fallback. Blocks on file I/O.
pub(crate) fn load(name: &str, physical_size: u32) -> Arc<RenderImage> {
    icon_path(name, physical_size)
        .and_then(|path| load_icon(&path, physical_size))
        .map_or_else(fallback, Arc::new)
}

fn icon_path(name: &str, physical_size: u32) -> Option<PathBuf> {
    let alias = aliases().get(&key(name));
    let name = alias.map_or(name, String::as_str);
    if Path::new(name).is_absolute() {
        Some(PathBuf::from(name))
    } else if !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".." {
        freedesktop_icons::lookup(name)
            .with_size(u16::try_from(physical_size).unwrap_or(48))
            .with_theme("Adwaita")
            .find()
    } else {
        None
    }
}

fn aliases() -> &'static HashMap<String, String> {
    static ALIASES: OnceLock<HashMap<String, String>> = OnceLock::new();
    ALIASES.get_or_init(discover)
}

fn discover() -> HashMap<String, String> {
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("XDG_DATA_HOME").filter(|path| !path.is_empty()) {
        roots.push(PathBuf::from(home));
    } else if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".local/share"));
    }
    roots.extend(std::env::split_paths(
        &std::env::var_os("XDG_DATA_DIRS")
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into()),
    ));
    let mut aliases = HashMap::new();
    let mut seen = HashSet::new();
    let mut budget = 8192usize;
    for root in roots.iter().take(32).filter(|root| root.is_absolute()) {
        let root = root.join("applications");
        let mut directories = VecDeque::from([root.clone()]);
        let mut directory_budget = 128usize;
        while let Some(directory) = directories.pop_front() {
            if budget == 0 || directory_budget == 0 {
                break;
            }
            directory_budget -= 1;
            let Ok(entries) = std::fs::read_dir(directory) else {
                continue;
            };
            let mut entries: Vec<_> = entries.take(budget).filter_map(Result::ok).collect();
            budget = budget.saturating_sub(entries.len());
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for entry in entries {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    if directories.len() < 128 {
                        directories.push_back(path);
                    }
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "desktop") {
                    continue;
                }
                let Ok(relative) = path.strip_prefix(&root) else {
                    continue;
                };
                let id = relative.to_string_lossy().replace('/', "-");
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(bytes) = read_bounded(&path, 65_536) else {
                    continue;
                };
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                add_entry(&mut aliases, &id, text);
            }
        }
    }
    aliases
}

fn add_entry(aliases: &mut HashMap<String, String>, id: &str, text: &str) {
    let mut active = false;
    let mut icon = None;
    let mut class = None;
    let mut hidden = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            active = line == "[Desktop Entry]";
        } else if active && let Some((key, value)) = line.split_once('=') {
            match key {
                "Icon" => icon = Some(value),
                "StartupWMClass" => class = Some(value),
                "Hidden" => hidden = value == "true",
                _ => {}
            }
        }
    }
    if hidden {
        return;
    }
    if let Some(icon) = icon.filter(|icon| !icon.is_empty()) {
        for alias in [Some(id.strip_suffix(".desktop").unwrap_or(id)), class]
            .into_iter()
            .flatten()
        {
            aliases
                .entry(alias.to_lowercase())
                .or_insert_with(|| icon.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_aliases_use_desktop_ids_and_x11_classes() {
        let mut aliases = HashMap::new();
        add_entry(
            &mut aliases,
            "org.example.App.desktop",
            "[Desktop Entry]\nIcon=example-icon\nStartupWMClass=ExampleApp\n[Desktop Action New]\nIcon=other-icon\n",
        );
        assert_eq!(
            aliases.get("org.example.app").map(String::as_str),
            Some("example-icon")
        );
        assert_eq!(
            aliases.get("exampleapp").map(String::as_str),
            Some("example-icon")
        );
        add_entry(
            &mut aliases,
            "hidden.desktop",
            "[Desktop Entry]\nHidden=true\nIcon=hidden\n",
        );
        assert!(!aliases.contains_key("hidden"));
    }
}
