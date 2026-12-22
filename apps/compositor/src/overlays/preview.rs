//! Live window images over the shell's picker surface.
//!
//! The shell owns the picker's panel, input and selection. Each picker surface declares its own
//! window previews with the buffer that frames them, so a closing picker keeps its images while it
//! fades and never shows those of its replacement. Only the element IDs live here.
use crate::{
    overlays::switcher::thumbnail::ThumbnailIds,
    protocols::{
        layers::{Layer, PICKER_NAMESPACE},
        shell_surface,
    },
};
use floaters_core::Rect;
use smithay::utils::{Logical, Point};

#[derive(Default)]
pub(crate) struct Previews {
    /// Stable element IDs of the images drawn in the last frame.
    pub(crate) ids: ThumbnailIds,
}

/// The committed slots of `layer` when it is a picker, with their output-relative rectangles and
/// opacities from 0 to 1.
///
/// Empty and out-of-bounds slots draw nothing; `location` is the surface origin as drawn.
pub(crate) fn picker_slots(layer: &Layer, location: Point<i32, Logical>) -> Vec<(u64, Rect, f32)> {
    if layer.surface.namespace() != PICKER_NAMESPACE {
        return Vec::new();
    }
    let size = layer.surface.bbox().size;
    shell_surface::previews(layer.surface.wl_surface())
        .into_iter()
        .filter(|slot| slot_inside(slot, size.w, size.h))
        .filter_map(|slot| {
            let rect = Rect::new(
                location.x.checked_add(i32::try_from(slot.x).ok()?)?,
                location.y.checked_add(i32::try_from(slot.y).ok()?)?,
                slot.width,
                slot.height,
            )
            .ok()?;
            Some((slot.window, rect, f32::from(slot.opacity) / 255.0))
        })
        .collect()
}

/// The slot is non-empty and lies inside a surface of `width` by `height` logical pixels.
fn slot_inside(slot: &shell_surface::PreviewSlot, width: i32, height: i32) -> bool {
    slot.width > 0
        && slot.height > 0
        && slot
            .x
            .checked_add(slot.width)
            .is_some_and(|right| i64::from(right) <= i64::from(width))
        && slot
            .y
            .checked_add(slot.height)
            .is_some_and(|bottom| i64::from(bottom) <= i64::from(height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::shell_surface::PreviewSlot;

    fn slot(x: u32, y: u32, width: u32, height: u32) -> PreviewSlot {
        PreviewSlot {
            window: 1,
            x,
            y,
            width,
            height,
            opacity: u8::MAX,
        }
    }

    #[test]
    fn preview_slots_stay_inside_their_surface() {
        assert!(slot_inside(&slot(0, 0, 274, 150), 300, 220));
        assert!(slot_inside(&slot(26, 70, 274, 150), 300, 220));
        for rejected in [
            slot(0, 0, 0, 150),
            slot(0, 0, 274, 0),
            slot(27, 0, 274, 150),
            slot(0, 71, 274, 150),
            slot(u32::MAX, 0, 2, 2),
            slot(0, u32::MAX, 2, 2),
        ] {
            assert!(!slot_inside(&rejected, 300, 220), "{rejected:?}");
        }
    }
}
