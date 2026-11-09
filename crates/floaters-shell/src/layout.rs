//! Layout shared by rendering, input and the published minimize targets.
//!
//! Every taskbar rectangle comes from one deterministic function, so the buttons GPUI draws and
//! the geometry the compositor animates toward cannot disagree. All values are logical pixels.
use floaters_ipc::{Snapshot, TaskbarButton, TaskbarLayout, Window};
use gpui::{Pixels, px};

pub(crate) const BAR_HEIGHT: u32 = 44;
pub(crate) const START_WIDTH: u32 = 72;
/// Width of the show-desktop hit area at the right edge of the taskbar.
pub(crate) const DESKTOP_WIDTH: u32 = 90;
pub(crate) const MENU_SIZE: (u32, u32) = (420, 520);
pub(crate) const MENU_MARGIN: u32 = 8;
pub(crate) const ROW_HEIGHT: u32 = 44;
pub(crate) const LIST_TOP: u32 = 108;
/// Keyboard page step, in rows.
pub(crate) const PAGE_ROWS: i32 = 8;

const TASKS_LEFT: u32 = 80;
/// Horizontal space the Start and show-desktop areas take from the task buttons.
const TASKS_RESERVED: u32 = 180;
const MAX_TASK_WIDTH: u32 = 180;
const MIN_TASK_WIDTH: u32 = 16;

/// One task button's horizontal span; every button is [`BAR_HEIGHT`] tall.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct TaskSlot {
    pub(crate) window: u64,
    pub(crate) x: u32,
    pub(crate) width: u32,
}

/// Lays out the current workspace's windows in session-ID order, or nothing when too narrow.
pub(crate) fn task_slots(snapshot: &Snapshot, panel_width: u32) -> Vec<TaskSlot> {
    let mut windows: Vec<&Window> = snapshot
        .windows
        .iter()
        .filter(|window| window.workspace == snapshot.workspace)
        .collect();
    windows.sort_by_key(|window| window.id);
    let available = panel_width.saturating_sub(TASKS_RESERVED);
    let count = u32::try_from(windows.len()).unwrap_or(u32::MAX).max(1);
    let width = (available / count).min(MAX_TASK_WIDTH);
    if width < MIN_TASK_WIDTH {
        return Vec::new();
    }
    windows
        .into_iter()
        .enumerate()
        .filter_map(|(index, window)| {
            Some(TaskSlot {
                window: window.id,
                x: TASKS_LEFT.checked_add(u32::try_from(index).ok()?.checked_mul(width)?)?,
                width,
            })
        })
        .collect()
}

/// The minimize-target geometry for a panel of `panel_width`.
pub(crate) fn taskbar_layout(snapshot: &Snapshot, panel_width: u32) -> TaskbarLayout {
    TaskbarLayout {
        workspace: snapshot.workspace,
        buttons: task_slots(snapshot, panel_width)
            .into_iter()
            .map(|slot| TaskbarButton {
                window: slot.window,
                geometry: [slot.x, 0, slot.width, BAR_HEIGHT],
            })
            .collect(),
    }
}

pub(crate) fn visible_rows(menu_height: u32) -> usize {
    usize::try_from(menu_height.saturating_sub(LIST_TOP + 36) / ROW_HEIGHT)
        .expect("a u32 row count fits usize on supported targets")
}

/// The launcher's selected row and the first row of its visible window.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct ListPosition {
    pub(crate) selected: usize,
    pub(crate) first: usize,
}

impl ListPosition {
    /// Moves the selection, keeping it within `count` rows and on screen.
    pub(crate) fn moved(self, delta: i32, count: usize, visible: usize) -> Self {
        let selected = self
            .selected
            .saturating_add_signed(isize::try_from(delta).expect("selection steps fit isize"))
            .min(count.saturating_sub(1));
        let first = self
            .first
            .min(selected)
            .max(selected.saturating_sub(visible.saturating_sub(1)));
        Self { selected, first }
    }
}

/// Converts layout bounds, at most 16 384 by the compositor's limits, to GPUI pixels.
#[expect(
    clippy::cast_precision_loss,
    reason = "layout values stay far below f32's 2^24 exact integer range"
)]
pub(crate) fn pixels(value: u32) -> Pixels {
    px(value as f32)
}

/// Whole logical pixels of a non-negative viewport length.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "viewport lengths are non-negative and bounded by the output size; `as` saturates"
)]
pub(crate) fn whole_pixels(length: Pixels) -> u32 {
    f32::from(length).round() as u32
}

/// Rounds a GPUI display origin coordinate to the integer the compositor reports.
#[expect(
    clippy::cast_possible_truncation,
    reason = "output origins are small integers carried in f32; `as` saturates"
)]
pub(crate) fn origin_coordinate(position: Pixels) -> i64 {
    f32::from(position).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        serde_json::from_str(
            r#"{"workspace":0,"focused":1,"outputs":[],"windows":[
                {"id":2,"title":"B","app_id":"b","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"},
                {"id":3,"title":"C","app_id":"c","workspace":1,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"},
                {"id":1,"title":"A","app_id":"a","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"}]}"#,
        )
        .expect("test snapshot parses")
    }

    #[test]
    fn task_slots_keep_id_order_and_fit_small_outputs() {
        let snapshot = snapshot();
        let slots = task_slots(&snapshot, 640);
        assert_eq!(
            slots.iter().map(|slot| slot.window).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(slots.iter().all(|slot| slot.x + slot.width <= 540));
        assert_eq!(task_slots(&snapshot, 100), Vec::new());
    }

    #[test]
    fn published_layout_is_the_drawn_layout() {
        let snapshot = snapshot();
        let layout = taskbar_layout(&snapshot, 1280);
        assert_eq!(layout.workspace, 0);
        assert_eq!(
            layout
                .buttons
                .iter()
                .map(|button| (button.window, button.geometry))
                .collect::<Vec<_>>(),
            task_slots(&snapshot, 1280)
                .into_iter()
                .map(|slot| (slot.window, [slot.x, 0, slot.width, BAR_HEIGHT]))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn selection_stays_visible_and_in_range() {
        let rows = visible_rows(MENU_SIZE.1);
        assert_eq!(rows, 8);
        let bottom = ListPosition::default().moved(100, 20, rows);
        assert_eq!(
            bottom,
            ListPosition {
                selected: 19,
                first: 12
            }
        );
        assert_eq!(
            bottom.moved(-3, 20, rows),
            ListPosition {
                selected: 16,
                first: 12
            }
        );
        assert_eq!(
            bottom.moved(-100, 20, rows),
            ListPosition {
                selected: 0,
                first: 0
            }
        );
        assert_eq!(
            ListPosition::default().moved(1, 0, rows),
            ListPosition::default()
        );
    }
}
