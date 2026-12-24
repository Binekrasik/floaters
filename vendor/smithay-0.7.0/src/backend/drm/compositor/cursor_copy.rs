//! Checked ARGB copies clear the complete cursor-plane allocation, including padding.

/// Where the pixels of an image land in a buffer that shows it rotated or flipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PixelMap {
    /// The buffer column and row of the image's top left pixel.
    pub(crate) origin: (i32, i32),
    /// The step in the buffer from each pixel to its right neighbour in the image.
    pub(crate) right: (i32, i32),
    /// The step in the buffer from each pixel to the one below it in the image.
    pub(crate) down: (i32, i32),
}

/// Copies an image of `size` pixels to where `map` places them. Returns false, with `dst` in
/// an unspecified state, when a pixel lies outside either buffer.
pub(crate) fn copy_mapped_cursor_pixels(
    src: &[u8],
    src_stride: i32,
    size: (i32, i32),
    dst: &mut [u8],
    dst_stride: u32,
    map: PixelMap,
) -> bool {
    let (Ok(src_stride), Ok(dst_stride)) = (usize::try_from(src_stride), usize::try_from(dst_stride)) else {
        return false;
    };
    let offset = |x: i32, y: i32, stride: usize| {
        let row = usize::try_from(x).ok()?.checked_mul(4).filter(|start| start + 4 <= stride)?;
        usize::try_from(y).ok()?.checked_mul(stride)?.checked_add(row)
    };
    dst.fill(0);
    for y in 0..size.1 {
        for x in 0..size.0 {
            let place = |origin: i32, right: i32, down: i32| {
                origin.checked_add(x.checked_mul(right)?)?.checked_add(y.checked_mul(down)?)
            };
            let from = offset(x, y, src_stride);
            let to = place(map.origin.0, map.right.0, map.down.0)
                .zip(place(map.origin.1, map.right.1, map.down.1))
                .and_then(|(x, y)| offset(x, y, dst_stride));
            let (Some(from), Some(to)) = (from, to) else {
                return false;
            };
            let (Some(from), Some(to)) = (
                src.get(from..).and_then(|rest| rest.get(..4)),
                dst.get_mut(to..).and_then(|rest| rest.get_mut(..4)),
            ) else {
                return false;
            };
            to.copy_from_slice(from);
        }
    }
    size.0 > 0 && size.1 > 0
}

pub(crate) fn copy_cursor_pixels(
    src: &[u8],
    src_stride: i32,
    src_height: i32,
    dst: &mut [u8],
    dst_stride: u32,
    width: i32,
) -> bool {
    let (Ok(src_stride), Ok(height), Ok(dst_stride), Ok(width)) = (
        usize::try_from(src_stride),
        usize::try_from(src_height),
        usize::try_from(dst_stride),
        usize::try_from(width),
    ) else {
        return false;
    };
    let Some(row_bytes) = width.checked_mul(4) else {
        return false;
    };
    if row_bytes == 0 || row_bytes > src_stride || row_bytes > dst_stride || height == 0 {
        return false;
    }
    if height > dst.len() / dst_stride {
        return false;
    }
    let Some(src_end) = (height - 1)
        .checked_mul(src_stride)
        .and_then(|offset| offset.checked_add(row_bytes))
    else {
        return false;
    };
    if src_end > src.len() {
        return false;
    }
    dst.fill(0);
    for row in 0..height {
        let Some(src_start) = row.checked_mul(src_stride) else {
            return false;
        };
        let Some(dst_start) = row.checked_mul(dst_stride) else {
            return false;
        };
        let Some(src_end) = src_start.checked_add(row_bytes) else {
            return false;
        };
        let Some(dst_end) = dst_start.checked_add(row_bytes) else {
            return false;
        };
        let (Some(src), Some(dst)) = (src.get(src_start..src_end), dst.get_mut(dst_start..dst_end)) else {
            return false;
        };
        dst.copy_from_slice(src);
    }
    true
}

#[cfg(test)]
mod cursor_copy_tests {
    use super::{copy_cursor_pixels, copy_mapped_cursor_pixels, PixelMap};
    #[test]
    fn mapped_pixels_are_bounded() {
        // Two by one pixels with a padded row, turned to stand in the second column.
        let src = [1, 1, 1, 1, 2, 2, 2, 2, 99, 99, 99, 99];
        let quarter = PixelMap { origin: (1, 1), right: (0, -1), down: (1, 0) };
        let mut dst = [255; 20];
        assert!(copy_mapped_cursor_pixels(&src, 12, (2, 1), &mut dst, 10, quarter));
        assert_eq!(dst, [0, 0, 0, 0, 2, 2, 2, 2, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0]);
        for (stride, size, map) in [
            (12, (4, 1), quarter),
            (12, (2, 2), quarter),
            (12, (2, 1), PixelMap { origin: (2, 1), ..quarter }),
            (12, (2, 1), PixelMap { origin: (1, 0), ..quarter }),
            (12, (2, 1), PixelMap { right: (i32::MAX, 0), ..quarter }),
            (-1, (2, 1), quarter),
            (12, (0, 0), quarter),
        ] {
            assert!(
                !copy_mapped_cursor_pixels(&src, stride, size, &mut dst, 10, map),
                "{stride} {size:?} {map:?}"
            );
        }
    }
    #[test]
    fn padded_source_rows_and_destination_padding_are_bounded() {
        let src = [1, 2, 3, 4, 99, 99, 99, 99, 5, 6, 7, 8, 99, 99, 99, 99];
        let mut dst = [255; 24];
        assert!(copy_cursor_pixels(&src, 8, 2, &mut dst, 8, 1));
        assert_eq!(
            dst,
            [1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(!copy_cursor_pixels(
            &src,
            i32::MAX,
            i32::MAX,
            &mut dst,
            8,
            i32::MAX
        ));
        assert!(!copy_cursor_pixels(&src, 2, 1, &mut dst, 8, 1));
    }
}
