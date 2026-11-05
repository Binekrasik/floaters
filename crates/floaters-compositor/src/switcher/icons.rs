//! Desktop-entry aliases and cached PNG/SVG application icons, with a built-in fallback.
use super::layout::ICON_SIZE as SIZE;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    path::{Path, PathBuf},
};

const FILE_LIMIT: u64 = 1_048_576;

#[derive(Default)]
pub(super) struct Icons {
    aliases: Option<HashMap<String, String>>,
    pixels: HashMap<String, Vec<u8>>,
}

impl Icons {
    pub(super) fn get(&mut self, app_id: &str) -> &[u8] {
        let key = app_id.to_lowercase();
        if !self.pixels.contains_key(&key) {
            if self.pixels.len() >= 512 {
                self.pixels.clear();
            }
            let aliases = self.aliases.get_or_insert_with(discover);
            let alias = aliases.get(&key);
            let name = alias.map_or(app_id, String::as_str);
            let path = if alias.is_some() && Path::new(name).is_absolute() {
                Some(PathBuf::from(name))
            } else if !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
            {
                freedesktop_icons::lookup(name)
                    .with_size(u16::try_from(SIZE).expect("fixed icon size"))
                    .with_theme("Adwaita")
                    .find()
            } else {
                None
            };
            let pixels = path.and_then(|path| load(&path)).unwrap_or_else(fallback);
            self.pixels.insert(key.clone(), pixels);
        }
        self.pixels.get(&key).expect("icon inserted")
    }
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

fn load(path: &Path) -> Option<Vec<u8>> {
    let bytes = read_bounded(path, FILE_LIMIT)?;
    if path.extension().is_some_and(|ext| ext == "svg") {
        let options = resvg::usvg::Options {
            image_href_resolver: resvg::usvg::ImageHrefResolver {
                resolve_data: Box::new(|_, _, _| None),
                resolve_string: Box::new(|_, _| None),
            },
            ..Default::default()
        };
        let tree = resvg::usvg::Tree::from_data(&bytes, &options).ok()?;
        let mut pixmap = resvg::tiny_skia::Pixmap::new(SIZE, SIZE)?;
        let size = f32::from(u16::try_from(SIZE).expect("fixed icon size"));
        let scale = (size / tree.size().width()).min(size / tree.size().height());
        let transform = resvg::tiny_skia::Transform::from_scale(scale, scale).post_translate(
            (size - tree.size().width() * scale) / 2.0,
            (size - tree.size().height() * scale) / 2.0,
        );
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        Some(pixmap.take())
    } else {
        png_pixels(&bytes)
    }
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
            for channel in 0..3 {
                pixels[target + channel] =
                    u8::try_from(u16::from(rgba[channel]) * u16::from(rgba[3]) / 255).ok()?;
            }
            pixels[target + 3] = rgba[3];
        }
    }
    Some(pixels)
}

fn fallback() -> Vec<u8> {
    let size = usize::try_from(SIZE).expect("fixed icon size");
    let mut pixels = vec![0; size * size * 4];
    for y in 3..21 {
        for x in 2..22 {
            let color = if y < 8 {
                [45, 140, 215, 255]
            } else {
                [230, 230, 230, 255]
            };
            pixels[(y * size + x) * 4..(y * size + x + 1) * 4].copy_from_slice(&color);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switcher_icon_aliases_use_desktop_ids_and_x11_classes() {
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
    fn switcher_png_icons_preserve_aspect_and_premultiply_alpha() {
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
        assert_eq!(&pixels[6 * size * 4..6 * size * 4 + 4], &[100, 50, 25, 128]);
        assert_eq!(
            &pixels[(6 * size + size - 1) * 4..(6 * size + size) * 4],
            &[0, 0, 255, 255]
        );
        assert!(png_pixels(b"invalid image").is_none());
    }
}
