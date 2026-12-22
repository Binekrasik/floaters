//! Bounded Xcursor theme decoding on the protocol thread.
use smithay::input::pointer::CursorIcon;
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};
use xcursor::{CursorTheme, parser::Image};

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DECODED_BYTES: u32 = 32 * 1024 * 1024;

pub(super) struct Theme {
    theme: CursorTheme,
    size: u32,
}

impl Theme {
    pub(super) fn new(settings: &super::Settings) -> Self {
        tracing::info!(theme = %settings.name, size = settings.size, "loading cursor theme");
        Self {
            theme: CursorTheme::load(&settings.name),
            size: settings.size,
        }
    }

    pub(super) fn load(&self, icon: CursorIcon) -> Option<Vec<Image>> {
        let mut candidates = std::iter::once(icon.name())
            .chain(icon.alt_names().iter().copied())
            .filter_map(|name| self.theme.load_icon_with_depth(name))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(_, depth)| *depth);
        candidates
            .into_iter()
            .find_map(|(path, _)| match read_bounded(&path, MAX_FILE_BYTES) {
                Ok(bytes) => {
                    if let Some(images) = decode(&bytes, self.size) {
                        Some(images)
                    } else {
                        tracing::warn!(?path, "invalid or oversized Xcursor image");
                        None
                    }
                }
                Err(error) => {
                    tracing::warn!(?path, ?error, "read cursor image");
                    None
                }
            })
    }
}

pub(super) fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).expect("file length fits u64") > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cursor file exceeds size limit",
        ));
    }
    Ok(bytes)
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn decode(bytes: &[u8], size: u32) -> Option<Vec<Image>> {
    if bytes.get(..4)? != b"Xcur" {
        return None;
    }
    let header = usize::try_from(word(bytes, 4)?).ok()?;
    let count = usize::try_from(word(bytes, 12)?).ok()?;
    if header < 16 || count == 0 || count > 1024 {
        return None;
    }
    let table = bytes.get(header..header.checked_add(count.checked_mul(12)?)?)?;
    let mut decoded_bytes = 0u32;
    // Bound allocations before entering the upstream decoder, which allocates from file dimensions.
    for entry in table.as_chunks::<12>().0 {
        if word(entry, 0)? != 0xfffd_0002 {
            continue;
        }
        let offset = usize::try_from(word(entry, 8)?).ok()?;
        let image = bytes.get(offset..)?;
        let width = word(image, 16)?;
        let height = word(image, 20)?;
        if !(1..=256).contains(&width)
            || !(1..=256).contains(&height)
            || word(image, 24)? >= width
            || word(image, 28)? >= height
        {
            return None;
        }
        let length = width.checked_mul(height)?.checked_mul(4)?;
        image.get(36..36usize.checked_add(usize::try_from(length).ok()?)?)?;
        decoded_bytes = decoded_bytes.checked_add(length.checked_mul(2)?)?;
        if decoded_bytes > MAX_DECODED_BYTES {
            return None;
        }
    }
    let mut images = xcursor::parser::parse_xcursor(bytes)?;
    // Between two equally near sizes the larger one keeps the cursor from shrinking.
    let nearest = images
        .iter()
        .min_by_key(|image| (image.size.abs_diff(size), std::cmp::Reverse(image.size)))?
        .size;
    images.retain(|image| image.size == nearest);
    Some(images)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(images: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut bytes = b"Xcur".to_vec();
        bytes.extend(
            [16, 0x10000, u32::try_from(images.len()).unwrap()]
                .into_iter()
                .flat_map(u32::to_le_bytes),
        );
        let mut offset = 16 + images.len() * 12;
        for &(size, _, _) in images {
            bytes.extend(
                [0xfffd_0002, size, u32::try_from(offset).unwrap()]
                    .into_iter()
                    .flat_map(u32::to_le_bytes),
            );
            offset += 40;
        }
        for &(size, delay, pixel) in images {
            bytes.extend(
                [36, 0xfffd_0002, size, 1, 1, 1, 0, 0, delay, pixel]
                    .into_iter()
                    .flat_map(u32::to_le_bytes),
            );
        }
        bytes
    }

    #[test]
    fn selects_nearest_size_and_preserves_animation_and_bgra_pixels() {
        let images = decode(
            &file(&[
                (16, 0, 0),
                (24, 30, 0xff12_3456),
                (24, 70, 0xffab_cdef),
                (48, 0, 0),
            ]),
            28,
        )
        .unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].delay, 30);
        assert_eq!(images[1].delay, 70);
        assert_eq!(images[0].pixels_rgba, 0xff12_3456u32.to_le_bytes());
    }

    #[test]
    fn rejects_truncated_tables_large_dimensions_and_invalid_hotspots() {
        let valid = file(&[(24, 0, 0)]);
        for length in 0..valid.len() {
            assert!(decode(&valid[..length], 24).is_none());
        }
        for (offset, value) in [(12, u32::MAX), (24, u32::MAX), (44, 32767), (52, 1)] {
            let mut invalid = valid.clone();
            invalid[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(decode(&invalid, 24).is_none());
        }
    }
}
