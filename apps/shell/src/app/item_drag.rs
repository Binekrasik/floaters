//! Items that applications drag over the shell's surfaces.
//!
//! The shell takes no such item itself. Holding one over a taskbar button or a card of the window
//! picker brings up the window it stands for, so the item can be dropped there. A button with
//! several windows opens the picker first, as hovering does.
use super::{Shell, SurfaceRole};
use crate::{
    runtime::{ShellContext, SurfaceId, TimerAction, TimerId, input::PointerEvent},
    taskbar::BarHit,
};
use floaters_ipc::WindowAction;
use std::time::Duration;

/// How long an item is held over a window's button or card before the window comes up. Longer than
/// a picker takes to open, so passing over the taskbar on the way elsewhere raises nothing.
const RAISE_AFTER: Duration = Duration::from_millis(500);

/// An item over one of the shell's surfaces.
pub(crate) struct ItemDrag {
    surface: SurfaceId,
    /// The window under the item, and the timer that brings it up.
    held: Option<(u64, TimerId)>,
}

impl Shell {
    /// Whether an application's item is being dragged over the shell.
    pub(crate) fn is_item_over(&self) -> bool {
        self.item_drag.is_some()
    }

    /// Follows an item to `(x, y)` on `surface` as the pointer would be, and starts to bring up
    /// the window under it.
    pub(crate) fn item_dragged_to(
        &mut self,
        surface: SurfaceId,
        x: f32,
        y: f32,
        cx: &mut ShellContext<'_>,
    ) {
        if !matches!(
            self.surface_roles.get(&surface),
            Some(SurfaceRole::Taskbar(_) | SurfaceRole::Picker(_))
        ) {
            return;
        }
        let held = self
            .item_drag
            .take()
            .filter(|drag| drag.surface == surface)
            .and_then(|drag| drag.held);
        self.item_drag = Some(ItemDrag { surface, held });
        self.handle_pointer(surface, PointerEvent::Motion { x, y }, cx);

        let window = self.window_represented_at(surface, x, y);
        if window == held.map(|(window, _)| window) {
            return;
        }
        if let Some((_, timer)) = held {
            cx.cancel_timer(timer);
        }
        let held = window.map(|window| {
            let timer = cx.schedule_after(RAISE_AFTER, TimerAction::RaiseHeld(window));
            (window, timer)
        });
        self.item_drag = Some(ItemDrag { surface, held });
    }

    /// The item left the shell's surfaces or was let go of over one.
    pub(crate) fn item_drag_left(&mut self, cx: &mut ShellContext<'_>) {
        let Some(drag) = self.item_drag.take() else {
            return;
        };
        if let Some((_, timer)) = drag.held {
            cx.cancel_timer(timer);
        }
        self.handle_pointer(drag.surface, PointerEvent::Leave, cx);
    }

    /// Brings up `window` once an item was held over it for [`RAISE_AFTER`]. The picker would
    /// cover it, so that closes.
    pub(crate) fn raise_held_window(&mut self, window: u64, cx: &mut ShellContext<'_>) {
        self.close_picker(cx);
        if self.window(window).is_some() {
            self.window_action(WindowAction::Activate, Some(window), cx);
        }
    }

    /// The one window that the taskbar button or picker card at `(x, y)` stands for.
    fn window_represented_at(&self, surface: SurfaceId, x: f32, y: f32) -> Option<u64> {
        match self.surface_roles.get(&surface)? {
            SurfaceRole::Taskbar(display) => {
                let (BarHit::App(key), _) = self.taskbar_hit(*display, x, y)? else {
                    return None;
                };
                match self.group(*display, &key)?.windows.as_slice() {
                    [window] => Some(*window),
                    _ => None,
                }
            }
            SurfaceRole::Picker(session) => self
                .picker
                .as_ref()
                .filter(|picker| picker.session == *session)?
                .window_at(x, y),
            _ => None,
        }
    }
}
