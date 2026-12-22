//! Application icons for Floaters: desktop-entry aliases, icon theme lookup and decoding into
//! `ThornyUI` images, with a built-in fallback.
//!
//! Loading reads files and rasterizes, so callers run it off their event loop. Files are bounded
//! in size and SVG references to other files are ignored.
use crate::{
    dirs,
    entries::{self, Fields},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
pub use thornyui::Image;
use thornyui::images::{fallback_icon, load_icon};

/// Separator between ordered fallback icon candidates in one icon spec.
pub const CANDIDATE_SEP: char = '\0';

/// The cache key for `spec`; theme names and app IDs ignore case while absolute paths keep case.
pub fn key(spec: &str) -> String {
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

/// Finds and decodes the first matching icon in `name` (an app ID, theme icon name, absolute path,
/// or `\0`-separated fallback list) at `physical_size`, or the fallback. Blocks on file I/O.
pub fn load(name: &str, physical_size: u32) -> Arc<Image> {
    name.split(CANDIDATE_SEP)
        .find_map(|candidate| {
            icon_path(candidate, physical_size).and_then(|path| load_icon(&path, physical_size))
        })
        .map_or_else(fallback_icon, Arc::new)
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
    let mut aliases = HashMap::new();
    for entry in entries::scan(&dirs::data_dirs()).entries {
        if let Some(text) = entries::read(&entry.path) {
            add_entry(&mut aliases, &entry.id, &Fields::parse(&text));
        }
    }
    aliases
}

fn add_entry(aliases: &mut HashMap<String, String>, id: &str, fields: &Fields<'_>) {
    if fields.is_true("Hidden") {
        return;
    }
    if let Some(icon) = fields.get("Icon") {
        for alias in [Some(id), fields.get("StartupWMClass")]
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
            "org.example.App",
            &Fields::parse(
                "[Desktop Entry]\nIcon=example-icon\nStartupWMClass=ExampleApp\n[Desktop Action New]\nIcon=other-icon\n",
            ),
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
            "hidden",
            &Fields::parse("[Desktop Entry]\nHidden=true\nIcon=hidden\n"),
        );
        assert!(!aliases.contains_key("hidden"));
    }
}
