//! Desktop-entry aliases and application icons as GPUI images, with a built-in fallback.
//!
//! Loading reads files and rasterizes, so it runs on GPUI's background executor. Files are bounded
//! in size and SVG references to other files are ignored.
use super::{ICON_SIZE as SIZE, bgra_image, premultiplied_rgba_image};
use gpui::RenderImage;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

const FILE_LIMIT: u64 = 1_048_576;

/// The cache key for `app_id`; lookups ignore case like the desktop-entry aliases.
pub(crate) fn key(app_id: &str) -> String {
    app_id.to_lowercase()
}

/// Finds and decodes the icon for `app_id`, or the fallback. Blocks on file I/O.
pub(crate) fn load(app_id: &str) -> Arc<RenderImage> {
    icon_path(app_id)
        .and_then(|path| load_file(&path))
        .map_or_else(fallback, Arc::new)
}

fn icon_path(app_id: &str) -> Option<PathBuf> {
    let alias = aliases().get(&key(app_id));
    let name = alias.map_or(app_id, String::as_str);
    if alias.is_some() && Path::new(name).is_absolute() {
        Some(PathBuf::from(name))
    } else if !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".." {
        freedesktop_icons::lookup(name)
            .with_size(u16::try_from(SIZE).expect("fixed icon size"))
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

fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (u64::try_from(bytes.len()).ok()? <= limit).then_some(bytes)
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

fn load_file(path: &Path) -> Option<RenderImage> {
    let bytes = read_bounded(path, FILE_LIMIT)?;
    if path.extension().is_some_and(|ext| ext == "svg") {
        svg_pixels(&bytes)
    } else {
        png_pixels(&bytes).map(|pixels| bgra_image(pixels, SIZE, SIZE))
    }
}

fn svg_pixels(bytes: &[u8]) -> Option<RenderImage> {
    let options = resvg::usvg::Options {
        image_href_resolver: resvg::usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_data(bytes, &options).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(SIZE, SIZE)?;
    let size = f32::from(u16::try_from(SIZE).expect("fixed icon size"));
    let scale = (size / tree.size().width()).min(size / tree.size().height());
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale).post_translate(
        (size - tree.size().width() * scale) / 2.0,
        (size - tree.size().height() * scale) / 2.0,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(premultiplied_rgba_image(pixmap.take(), SIZE, SIZE))
}

fn png_pixels(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(bytes),
        png::Limits {
            bytes: 8 * 1024 * 1024,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    if width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }
    let mut raster = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut raster).ok()?;
    let channels = info.color_type.samples();
    let mut pixels = vec![0; usize::try_from(SIZE * SIZE * 4).expect("fixed icon size")];
    let target_w = (SIZE * width / width.max(height)).max(1);
    let target_h = (SIZE * height / width.max(height)).max(1);
    for y in 0..target_h {
        for x in 0..target_w {
            let source = usize::try_from((y * height / target_h) * width + x * width / target_w)
                .ok()?
                * channels;
            let color = raster.get(source..source + channels)?;
            let rgba = match info.color_type {
                png::ColorType::Rgba => [color[0], color[1], color[2], color[3]],
                png::ColorType::Rgb => [color[0], color[1], color[2], 255],
                png::ColorType::GrayscaleAlpha => [color[0], color[0], color[0], color[1]],
                png::ColorType::Grayscale => [color[0], color[0], color[0], 255],
                png::ColorType::Indexed => return None,
            };
            let target = usize::try_from(
                ((y + (SIZE - target_h) / 2) * SIZE + x + (SIZE - target_w) / 2) * 4,
            )
            .ok()?;
            pixels[target..target + 4].copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
        }
    }
    Some(pixels)
}

/// The generic window icon, drawn until an application icon is available.
pub(crate) fn fallback() -> Arc<RenderImage> {
    let size = usize::try_from(SIZE).expect("fixed icon size");
    let mut pixels = vec![0; size * size * 4];
    for y in 3..21 {
        for x in 2..22 {
            let rgba = if y < 8 {
                [45, 140, 215, 255]
            } else {
                [230, 230, 230, 255]
            };
            pixels[(y * size + x) * 4..(y * size + x + 1) * 4]
                .copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
        }
    }
    Arc::new(bgra_image(pixels, SIZE, SIZE))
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

    #[test]
    fn png_icons_preserve_aspect_and_stay_straight_alpha_bgra() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[200, 100, 50, 128, 0, 0, 255, 255])
                .unwrap();
        }
        let pixels = png_pixels(&bytes).unwrap();
        assert_eq!(&pixels[..4], &[0; 4]);
        let size = usize::try_from(SIZE).unwrap();
        assert_eq!(
            &pixels[6 * size * 4..6 * size * 4 + 4],
            &[50, 100, 200, 128]
        );
        assert_eq!(
            &pixels[(6 * size + size - 1) * 4..(6 * size + size) * 4],
            &[255, 0, 0, 255]
        );
        assert!(png_pixels(b"invalid image").is_none());
    }

    #[test]
    fn the_fallback_icon_is_the_expected_size() {
        let image = fallback();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (26, 26));
    }
}
