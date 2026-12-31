//! The pointer image: client cursors, themed animation and drag icons.
use super::State;
use smithay::{
    input::pointer::CursorImageStatus,
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::Logical,
};

/// Cursor ownership during a client drag-and-drop grab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DndCursor {
    /// No client drag-and-drop grab is active.
    #[default]
    Inactive,
    /// A drag-and-drop grab is active and shows the grabbing cursor.
    Grabbing,
    /// A drag-and-drop grab is active, but the drag source explicitly hid the cursor.
    Hidden,
}

impl State {
    pub(crate) fn request_cursor_update(
        &mut self,
        old: Option<smithay::utils::Rectangle<i32, Logical>>,
    ) {
        // Client pointer images belong to the output under the pointer.
        if self.drag_icon.is_some() || matches!(self.cursor, CursorImageStatus::Surface(_)) {
            self.surface_outputs_dirty = true;
        }
        let new = crate::cursor::bounds(&self.cursor, &self.cursor_theme, self.pointer_location);
        let drag = self
            .drag_icon
            .as_ref()
            .and_then(|icon| icon.bounds(self.pointer_location));
        if let Some(backend) = &mut self.backend {
            for output in &mut backend.outputs {
                // The desktop area, so rotated and overscanned outputs get the right one.
                let Some(area) = output.mapping().map(|mapping| mapping.logical()) else {
                    continue;
                };
                if crate::cursor::affects(area, old, new)
                    || crate::cursor::affects(area, self.cursor_bounds, new)
                {
                    if old != new || self.cursor_bounds != new {
                        output.schedule.request_cursor_damage();
                    } else {
                        output.schedule.request_cursor();
                    }
                }
                if crate::cursor::affects(area, self.drag_bounds, drag) {
                    if self.drag_bounds == drag {
                        output.schedule.request();
                    } else {
                        output.schedule.request_damage();
                    }
                }
            }
        }
        if let Some(headless) = &mut self.headless {
            for output in &mut headless.outputs {
                // The desktop area, so rotated and overscanned outputs get the right one.
                let Some(area) = output.mapping().map(|mapping| mapping.logical()) else {
                    continue;
                };
                if crate::cursor::affects(area, old, new)
                    || crate::cursor::affects(area, self.cursor_bounds, new)
                {
                    if old != new || self.cursor_bounds != new {
                        output.schedule.request_cursor_damage();
                    } else {
                        output.schedule.request_cursor();
                    }
                }
                if crate::cursor::affects(area, self.drag_bounds, drag) {
                    if self.drag_bounds == drag {
                        output.schedule.request();
                    } else {
                        output.schedule.request_damage();
                    }
                }
            }
        }
        self.cursor_bounds = new;
        self.drag_bounds = drag;
        self.sync_capture_cursors(false);
        if let Some(nested) = &mut self.nested {
            nested.dirty = true;
            nested.window.request_redraw();
        }
    }

    pub(super) fn arm_cursor_animation(&mut self) {
        if let Some(timer) = self.cursor_animation.take() {
            self.handle.remove(timer);
        }
        if !matches!(self.cursor, CursorImageStatus::Named(_)) {
            return;
        }
        let Some(delay) = self.cursor_theme.frame_delay() else {
            return;
        };
        match self
            .handle
            .insert_source(Timer::from_duration(delay), |_, (), state| {
                let old = state.cursor_bounds;
                state.cursor_theme.advance();
                state.request_cursor_update(old);
                state
                    .cursor_theme
                    .frame_delay()
                    .map_or(TimeoutAction::Drop, TimeoutAction::ToDuration)
            }) {
            Ok(timer) => self.cursor_animation = Some(timer),
            Err(error) => tracing::warn!(error = ?error.error, "register cursor animation"),
        }
    }

    /// Drops the icon of a drag whose grab the caller cancelled.
    pub(crate) fn cancel_drag_icon(&mut self) {
        self.dnd_cursor = DndCursor::Inactive;
        self.drag_target = None;
        if self.drag_icon.take().is_some() {
            self.request_cursor_update(self.cursor_bounds);
        }
    }
    pub(crate) fn update_cursor(&mut self) {
        let pointer_image = self
            .cursor_override
            .map_or_else(|| self.client_cursor.clone(), CursorImageStatus::Named);
        self.set_stylus_pointer_cursor_hidden(pointer_image == CursorImageStatus::Hidden);
        let image = if self.stylus.drives_pointer {
            CursorImageStatus::Hidden
        } else {
            pointer_image
        };
        if self.cursor == image {
            return;
        }
        let old = self.cursor_bounds;
        if let CursorImageStatus::Named(icon) = &image {
            self.cursor_theme.select(*icon);
        }
        self.cursor = image;
        self.arm_cursor_animation();
        self.request_cursor_update(old);
        self.sync_capture_cursors(true);
    }
    /// Gives the pointer back to the mouse after the stylus drove it: the pointer returns to
    /// where the mouse left it and shows its cursor again. Called on mouse input.
    pub(crate) fn reveal_pointer(&mut self) {
        if !self.stylus.drives_pointer {
            return;
        }
        self.stylus.drives_pointer = false;
        let mouse = self.stylus.mouse_position.take();
        if let Some(position) = mouse
            .filter(|_| !self.stylus_holds_pointer() && !self.is_window_operation_active())
            .and_then(|position| self.clamp_pointer_position(position))
        {
            self.update_cursor();
            self.motion(position, self.clock.now().as_millis());
        } else {
            self.update_cursor();
        }
    }
}
