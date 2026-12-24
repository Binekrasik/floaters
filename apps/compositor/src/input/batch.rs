//! One batch of input events, from the first one dispatched until its clients have them all.
//!
//! The clients that got events are flushed at the end of the batch, before the compositor does
//! any work of its own for it. What only the screen needs, the pointer image and the frame that
//! moves it, waits until after that flush and is done once for the pointer's final position.
use super::pointer::TargetCursor;
use crate::{
    frame::latency::Metric,
    state::{DndCursor, State},
};
use smithay::{
    reexports::wayland_server::{
        DisplayHandle, Resource as _, backend::ClientId, protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Rectangle},
    wayland::seat::WaylandFocus,
};
use std::time::Instant;

/// Clients remembered by name; a batch that reaches more flushes every client.
const MAX_CLIENTS: usize = 4;

/// Who an input event went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The clients with pointer or keyboard focus.
    Focus,
    /// Clients that neither focus tells, such as the surface a finger holds.
    Anyone,
}

#[derive(Debug, Default)]
struct Recipients {
    clients: [Option<ClientId>; MAX_CLIENTS],
    everyone: bool,
}

impl Recipients {
    fn add(&mut self, client: ClientId) {
        if self.everyone || self.clients.iter().flatten().any(|known| *known == client) {
            return;
        }
        match self.clients.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => *slot = Some(client),
            None => self.everyone = true,
        }
    }

    /// Writes the buffered events to the clients' sockets. A socket that fails or is full is
    /// left to the event loop, which flushes every client later in the turn.
    fn flush(self, display: &DisplayHandle) {
        let mut handle = display.backend_handle();
        let result = if self.everyone {
            handle.flush(None)
        } else {
            self.clients
                .into_iter()
                .flatten()
                .map(|client| handle.flush(Some(client)))
                .fold(Ok(()), Result::and)
        };
        if let Err(error) = result {
            tracing::trace!(?error, "flush input to its client");
        }
    }
}

/// What the batch being dispatched leaves for its end.
#[derive(Debug, Default)]
pub(crate) struct InputBatch {
    recipients: Recipients,
    /// The pointer image may no longer fit what is under the pointer.
    cursor_stale: bool,
    /// What the last event found under the pointer, `None` to look again.
    cursor_target: Option<TargetCursor>,
    pointer_moved: bool,
    /// Where the pointer image was before the batch moved it.
    cursor_before: Option<Rectangle<i32, Logical>>,
}

impl InputBatch {
    pub(super) fn cursor_changed(&mut self, target: Option<TargetCursor>) {
        self.cursor_stale = true;
        self.cursor_target = target;
    }

    pub(super) fn has_moved_pointer(&self) -> bool {
        self.pointer_moved
    }

    pub(super) fn pointer_moved_from(&mut self, bounds: Option<Rectangle<i32, Logical>>) {
        if !self.pointer_moved {
            self.pointer_moved = true;
            self.cursor_before = bounds;
        }
    }
}

impl State {
    /// Starts a batch. Every batch ends with [`Self::finish_input_batch`] before anything but
    /// input events runs.
    pub(crate) fn begin_input_batch(&mut self) {
        self.input_batch = Some(InputBatch::default());
        // Whoever has focus now gets the `leave` if an event moves it.
        self.note_input_recipients(Reach::Focus);
    }

    /// Remembers who got the event that was just dispatched.
    pub(crate) fn note_input_recipients(&mut self, reach: Reach) {
        let Some(mut batch) = self.input_batch.take() else {
            return;
        };
        // A drag sends its events to surfaces without pointer focus.
        if reach == Reach::Anyone || self.dnd_cursor != DndCursor::Inactive {
            batch.recipients.everyone = true;
        }
        if !batch.recipients.everyone {
            let client = |surface: &WlSurface| surface.client().map(|client| client.id());
            let pointer = self
                .seat
                .get_pointer()
                .and_then(|pointer| client(&pointer.current_focus()?));
            let keyboard = self
                .seat
                .get_keyboard()
                .and_then(|keyboard| client(&*keyboard.current_focus()?.wl_surface()?));
            for client in [pointer, keyboard].into_iter().flatten() {
                batch.recipients.add(client);
            }
        }
        self.input_batch = Some(batch);
    }

    /// Ends the batch: sends its events to their clients, then updates the pointer image.
    ///
    /// `delivered` is false for a batch that only dragged a window, which no client hears of.
    /// `started` is when the batch began, for the latency trace.
    pub(crate) fn finish_input_batch(&mut self, started: Option<Instant>, delivered: bool) {
        let Some(batch) = self.input_batch.take() else {
            return;
        };
        if delivered {
            batch.recipients.flush(&self.display);
            if let Some(started) = started {
                self.latency.record(Metric::InputToFlush, started.elapsed());
            }
        }
        if batch.cursor_stale {
            self.show_pointer_cursor(batch.cursor_target);
        }
        if batch.pointer_moved {
            self.request_cursor_update(batch.cursor_before);
        }
    }
}
