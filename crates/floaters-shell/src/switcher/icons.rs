//! Desktop-entry aliases and application icons as `ThornyUI` images, with a built-in fallback.
//!
//! Loading reads files and rasterizes, so it runs on a background worker thread. Files are bounded
//! in size and SVG references to other files are ignored.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use thornyui::{
    Image,
    images::{fallback_icon as fallback, load_icon, read_bounded},
};

/// Separator between ordered fallback icon candidates in one icon spec.
const CANDIDATE_SEP: char = '\0';

/// The cache key for `spec`; theme names and app IDs ignore case while absolute paths keep case.
pub(crate) fn key(spec: &str) -> String {
    if !spec.contains(CANDIDATE_SEP) {
        return if Path::new(spec).is_absolute() {
            spec.to_owned()
        } else {
            spec.to_lowercase()
        };
    }
    let mut out = String::with_capacity(spec.len());
    for (index, part) in spec.split(CANDIDATE_SEP).enumerate() {
        if index > 0 {
            out.push(CANDIDATE_SEP);
        }
        if Path::new(part).is_absolute() {
            out.push_str(part);
        } else {
            out.push_str(&part.to_lowercase());
        }
    }
    out
}

/// Builds the icon lookup spec for `window`, preferring `xdg_toplevel_icon_v1` (`icon_name`, then
/// compositor-cached `icon_path`) before falling back to `desktop_icon` or `window.app_id`.
pub(crate) fn window_icon(window: &floaters_ipc::Window, desktop_icon: Option<&str>) -> String {
    let fallback = desktop_icon
        .filter(|icon| !icon.is_empty())
        .unwrap_or(&window.app_id);
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    for candidate in [
        window.icon_name.as_deref(),
        window.icon_path.as_deref(),
        Some(fallback),
    ]
    .into_iter()
    .flatten()
    {
        if !candidate.is_empty() && !parts.contains(&candidate) {
            parts.push(candidate);
        }
    }
    parts.join(&CANDIDATE_SEP.to_string())
}

/// Finds and decodes the first matching icon in `name` (an app ID, theme icon name, absolute path,
/// or `\0`-separated fallback list) at `physical_size`, or the fallback. Blocks on file I/O.
pub(crate) fn load(name: &str, physical_size: u32) -> Arc<Image> {
    name.split(CANDIDATE_SEP)
        .find_map(|candidate| {
            icon_path(candidate, physical_size).and_then(|path| load_icon(&path, physical_size))
        })
        .map_or_else(fallback, Arc::new)
}

/// Icon theme sizes tried, smallest first, when the theme's closest match is smaller than needed.
const THEME_SIZES: [u16; 9] = [16, 22, 24, 32, 48, 64, 128, 256, 512];

fn icon_path(name: &str, physical_size: u32) -> Option<PathBuf> {
    let key = key(name);
    let alias = aliases()
        .get(&key)
        .cloned()
        .or_else(|| steam_game_icon(&key));
    let name = alias.as_deref().unwrap_or(name);
    if Path::new(name).is_absolute() {
        Some(PathBuf::from(name))
    } else if !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".." {
        theme_icon(name, physical_size)
    } else {
        None
    }
}

/// The icon Steam installs for a game, for the X11 class Proton gives the game's windows.
fn steam_game_icon(class: &str) -> Option<String> {
    class
        .strip_prefix("steam_app_")
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|id| format!("steam_icon_{id}"))
}

/// The theme file for `name` with the fewest pixels that still covers `physical_size`, so the
/// icon is only ever shrunk, or the largest one when none does.
fn theme_icon(name: &str, physical_size: u32) -> Option<PathBuf> {
    let wanted = u16::try_from(physical_size).unwrap_or(u16::MAX);
    let mut largest: Option<(u32, PathBuf)> = None;
    for size in std::iter::once(wanted).chain(THEME_SIZES.into_iter().filter(|size| *size > wanted))
    {
        // The lookup falls back to the closest size, so a miss means no size exists.
        let path = freedesktop_icons::lookup(name)
            .with_size(size)
            .with_theme("Adwaita")
            .find()?;
        let Some(side) = png_side(&path) else {
            return Some(path);
        };
        if side >= physical_size {
            return Some(path);
        }
        if largest.as_ref().is_none_or(|(largest, _)| side > *largest) {
            largest = Some((side, path));
        }
    }
    largest.map(|(_, path)| path)
}

/// The longer side of a PNG file from its header, or `None` for other formats such as SVG.
fn png_side(path: &Path) -> Option<u32> {
    use std::io::Read;
    if path.extension().is_none_or(|extension| extension != "png") {
        return None;
    }
    let mut header = [0; 24];
    std::fs::File::open(path)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    if &header[..8] != b"\x89PNG\r\n\x1a\n" || &header[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(header[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(header[20..24].try_into().ok()?);
    Some(width.max(height))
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
    fn proton_game_classes_name_steam_game_icons() {
        assert_eq!(
            steam_game_icon("steam_app_730").as_deref(),
            Some("steam_icon_730")
        );
        assert_eq!(steam_game_icon("steam_app_"), None);
        assert_eq!(steam_game_icon("steam_app_7x"), None);
        assert_eq!(steam_game_icon("steam"), None);
    }

    #[test]
    fn png_headers_give_the_icon_side() {
        let root = std::env::temp_dir().join(format!("floaters-icon-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create test directory");
        let png = root.join("wide.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(48_u32.to_be_bytes());
        bytes.extend(32_u32.to_be_bytes());
        std::fs::write(&png, bytes).expect("write test header");
        let svg = root.join("scalable.svg");
        std::fs::write(&svg, "<svg/>").expect("write test svg");
        assert_eq!(png_side(&png), Some(48));
        assert_eq!(png_side(&svg), None);
        std::fs::remove_dir_all(root).expect("remove test directory");
    }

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

    #[test]
    fn window_icon_orders_candidates_and_falls_back_to_cached_png_path() {
        const GREEN_1X1_PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 112, 56,
            96, 240, 31, 0, 4, 164, 2, 48, 98, 170, 35, 12, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let root = std::env::temp_dir().join(format!("floaters-icon-path-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create test directory");
        let png = root.join("MixedCaseIcon.png");
        std::fs::write(&png, GREEN_1X1_PNG).expect("save test png");

        let path_str = png.to_string_lossy().into_owned();
        let window = floaters_ipc::Window {
            id: 42,
            title: "Minecraft* 26.4".to_owned(),
            app_id: "com.mojang.minecraft".to_owned(),
            workspace: 0,
            output: 1,
            geometry: [0, 0, 1280, 720],
            minimized: false,
            placement: "floating".to_owned(),
            always_on_top: false,
            icon_name: Some("nonexistent-theme-icon-name".to_owned()),
            icon_path: Some(path_str.clone()),
        };
        let spec = window_icon(&window, None);
        assert_eq!(
            spec,
            format!("nonexistent-theme-icon-name\0{path_str}\0com.mojang.minecraft")
        );
        // Key must preserve absolute path casing while lowercasing theme names/app IDs.
        assert_eq!(
            key(&spec),
            format!("nonexistent-theme-icon-name\0{path_str}\0com.mojang.minecraft")
        );
        let loaded = load(&spec, 28);
        let fallback_img = fallback();
        assert_ne!(
            loaded.pixels(),
            fallback_img.pixels(),
            "missing theme icon name must fall through to the cached toplevel PNG"
        );
        std::fs::remove_dir_all(root).expect("remove test directory");
    }
}
