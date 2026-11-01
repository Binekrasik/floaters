//! Checked ARGB row copies clear the complete cursor-plane allocation, including padding.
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
    use super::copy_cursor_pixels;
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
