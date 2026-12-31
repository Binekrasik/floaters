//! Seat, clipboard and drag-and-drop requests.
use super::{State, cursor::DndCursor};
use crate::window::KeyboardFocus;
use smithay::{
    input::{
        Seat, SeatHandler, SeatState,
        pointer::{CursorIcon, CursorImageStatus},
    },
    reexports::wayland_server::{
        Resource,
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    },
    wayland::selection::{
        SelectionHandler,
        data_device::{
            ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
            set_data_device_focus,
        },
    },
};
use std::os::fd::OwnedFd;

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
    fn focus_changed(&mut self, _seat: &Seat<Self>, focused: Option<&KeyboardFocus>) {
        use smithay::wayland::seat::WaylandFocus;
        // Whoever is at a lock screen must not paste the user's clipboard into it.
        set_data_device_focus(
            &self.display,
            &self.seat,
            focused
                .filter(|_| !self.is_locked())
                .and_then(WaylandFocus::wl_surface)
                .and_then(|surface| surface.client()),
        );
    }
    fn led_state_changed(&mut self, _seat: &Seat<Self>, leds: smithay::input::keyboard::LedState) {
        for keyboard in &mut self.led_keyboards {
            keyboard.led_update(leds.into());
        }
    }
    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.client_cursor = image;
        if self.dnd_cursor != DndCursor::Inactive {
            self.dnd_cursor = if self.client_cursor == CursorImageStatus::Hidden {
                DndCursor::Hidden
            } else {
                DndCursor::Grabbing
            };
            self.cursor_override = self.high_priority_cursor_override().or_else(|| {
                (self.dnd_cursor == DndCursor::Grabbing).then_some(CursorIcon::Grabbing)
            });
        }
        // Reusing a cursor surface can change its hotspot without a buffer commit.
        if self.cursor_override.is_none()
            && matches!((&self.cursor, &self.client_cursor), (CursorImageStatus::Surface(old), CursorImageStatus::Surface(new)) if old == new)
        {
            self.request_cursor_update(self.cursor_bounds);
        }
        self.update_cursor();
    }
}
impl SelectionHandler for State {
    type SelectionUserData = crate::overlays::screenshot::SelectionOwner;

    fn new_selection(
        &mut self,
        target: smithay::wayland::selection::SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if target == smithay::wayland::selection::SelectionTarget::Clipboard
            && let Some(wm) = &mut self.xwayland.wm
            && let Err(error) = wm.new_selection(target, source.map(|source| source.mime_types()))
        {
            tracing::debug!(?error, "forward Wayland clipboard offer to X11");
        }
    }

    fn send_selection(
        &mut self,
        target: smithay::wayland::selection::SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        owner: &Self::SelectionUserData,
    ) {
        match owner {
            crate::overlays::screenshot::SelectionOwner::Image(png) => {
                crate::overlays::screenshot::send_image(png, &mime_type, fd);
            }
            crate::overlays::screenshot::SelectionOwner::X11(xwm) => {
                if let Some(wm) = &mut self.xwayland.wm
                    && wm.id() == *xwm
                    && let Err(error) =
                        wm.send_selection(target, mime_type, fd, self.handle.clone())
                {
                    tracing::debug!(?error, "transfer X11 clipboard to Wayland");
                }
            }
        }
    }
}
impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for State {
    fn started(
        &mut self,
        source: Option<WlDataSource>,
        icon: Option<WlSurface>,
        _seat: Seat<Self>,
    ) {
        self.toplevel_drags.start(source.as_ref());
        self.drag_icon = icon.map(|surface| crate::cursor::DragIcon {
            surface,
            offset: (0, 0).into(),
        });
        // Show the grabbing cursor throughout the drag unless a higher-priority mode owns it
        // or the drag source explicitly hides the cursor during the grab.
        self.dnd_cursor = DndCursor::Grabbing;
        self.cursor_override = Some(
            self.high_priority_cursor_override()
                .unwrap_or(CursorIcon::Grabbing),
        );
        self.update_cursor();
        self.request_cursor_update(self.cursor_bounds);
    }

    fn dropped(&mut self, _target: Option<WlSurface>, _validated: bool, _seat: Seat<Self>) {
        self.toplevel_drags.finish();
        self.drag_icon = None;
        self.dnd_cursor = DndCursor::Inactive;
        self.drag_target = None;
        // Smithay calls this from inside the pointer grab, so the hit test waits for the next
        // motion; until a surface regains focus and sets its own cursor, show the default one.
        self.cursor_override = Some(
            self.high_priority_cursor_override()
                .unwrap_or(CursorIcon::Default),
        );
        self.update_cursor();
        self.request_cursor_update(self.cursor_bounds);
    }
}
impl ServerDndGrabHandler for State {
    fn send(&mut self, _mime: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}
