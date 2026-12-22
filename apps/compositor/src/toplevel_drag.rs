//! Toplevel attachments follow a validated data-device drag on the protocol thread.
//! Smithay owns the pointer grab and drop negotiation; attached windows cannot be drop targets.
use crate::protocol::State;
use floaters_core::{Placement, Rect, WindowId};
use smithay::{
    reexports::{
        wayland_protocols::xdg::toplevel_drag::v1::server::{
            xdg_toplevel_drag_manager_v1::{self, XdgToplevelDragManagerV1},
            xdg_toplevel_drag_v1::{self, XdgToplevelDragV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
            protocol::{
                wl_data_device::{self, WlDataDevice},
                wl_data_device_manager::WlDataDeviceManager,
                wl_data_source::{self, WlDataSource},
                wl_surface::WlSurface,
            },
        },
    },
    utils::{Logical, Point},
    wayland::{
        selection::data_device::{DataDeviceState, DataDeviceUserData, DataSourceUserData},
        shell::xdg::XdgShellHandler,
    },
};
use std::collections::HashSet;

#[derive(Default)]
pub(crate) struct ToplevelDrags {
    drags: Vec<Drag>,
    used_sources: HashSet<WlDataSource>,
}

struct Drag {
    resource: XdgToplevelDragV1,
    source: WlDataSource,
    phase: Phase,
    attachment: Option<Attachment>,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Pending,
    Active,
    Finished,
}

struct Attachment {
    surface: WlSurface,
    offset: Point<i32, Logical>,
}

pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, XdgToplevelDragManagerV1, _>(1, ());
}

impl ToplevelDrags {
    pub(crate) fn start(&mut self, source: Option<&WlDataSource>) {
        for drag in &mut self.drags {
            if Some(&drag.source) == source && drag.phase == Phase::Pending {
                drag.phase = Phase::Active;
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        // Drop callbacks hold Smithay's pointer lock; only change our own state here.
        for drag in &mut self.drags {
            if drag.phase == Phase::Active {
                drag.phase = Phase::Finished;
                drag.attachment = None;
            }
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.drags
            .iter()
            .any(|drag| drag.phase == Phase::Active && drag.source.is_alive())
    }

    pub(crate) fn detach(&mut self, surface: &WlSurface) {
        for drag in &mut self.drags {
            if drag
                .attachment
                .as_ref()
                .is_some_and(|a| &a.surface == surface)
            {
                drag.attachment = None;
            }
        }
    }

    fn attachment(&self) -> Option<&Attachment> {
        self.drags
            .iter()
            .find(|drag| drag.phase == Phase::Active && drag.source.is_alive())?
            .attachment
            .as_ref()
    }
}

impl State {
    pub(crate) fn dragged_toplevel(&self) -> Option<WindowId> {
        self.window_id(&self.toplevel_drags.attachment()?.surface)
    }

    pub(crate) fn update_toplevel_drag(&mut self) {
        let Some(attachment) = self.toplevel_drags.attachment() else {
            return;
        };
        let Some(id) = self.window_id(&attachment.surface) else {
            return;
        };
        let offset = attachment.offset;
        let Some(window) = self.policy.window(id) else {
            return;
        };
        if !self.policy.is_visible(id) || window.placement() == Placement::Fullscreen {
            return;
        }
        if window.placement() != Placement::Floating
            && let Err(error) = self.policy.restore(id)
        {
            tracing::debug!(?error, "restore dragged toplevel");
            return;
        }
        let window = self.policy.window(id).expect("attached window exists");
        let old_output = window.output();
        let geometry = window.geometry();
        let title = crate::scene::title_height(&self.windows[&id].surface, window.placement());
        let pointer = self.pointer_location.to_i32_round::<i32>();
        let Some(x) = pointer.x.checked_sub(offset.x) else {
            return;
        };
        let Some(y) = pointer
            .y
            .checked_sub(offset.y)
            .and_then(|y| y.checked_sub(title))
        else {
            return;
        };
        let Ok(rect) = Rect::new(x, y, geometry.width(), geometry.height()) else {
            return;
        };
        let output = self
            .output_areas()
            .into_iter()
            .find(|(_, area)| area.contains(self.pointer_location.x, self.pointer_location.y))
            .map_or(old_output, |(output, _)| output);
        if rect == geometry && output == old_output {
            return;
        }
        match self.policy.move_resize(id, output, rect) {
            Ok(()) => self.configure_interaction(id, old_output),
            Err(error) => tracing::debug!(?error, "move dragged toplevel"),
        }
    }
}

impl GlobalDispatch<XdgToplevelDragManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<XdgToplevelDragManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<XdgToplevelDragManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgToplevelDragManagerV1,
        request: xdg_toplevel_drag_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let xdg_toplevel_drag_manager_v1::Request::GetXdgToplevelDrag { id, data_source } =
            request
        {
            let drag_resource = data_init.init(id, ());
            state
                .toplevel_drags
                .drags
                .retain(|drag| drag.source.is_alive());
            if state
                .toplevel_drags
                .drags
                .iter()
                .any(|drag| drag.source == data_source)
            {
                resource.post_error(
                    xdg_toplevel_drag_manager_v1::Error::InvalidSource,
                    "data source already used for a toplevel drag",
                );
                return;
            }
            if state.toplevel_drags.used_sources.contains(&data_source) {
                resource.post_error(
                    xdg_toplevel_drag_manager_v1::Error::InvalidSource,
                    "data source has already been used",
                );
                return;
            }
            if state
                .toplevel_drags
                .drags
                .iter()
                .filter(|drag| drag.resource.id().same_client_as(&resource.id()))
                .count()
                >= 128
            {
                resource.post_error(
                    2_u32, // wl_display.error.no_memory applies to every interface.
                    "too many toplevel drag sources",
                );
                return;
            }
            state.toplevel_drags.drags.push(Drag {
                resource: drag_resource,
                source: data_source,
                phase: Phase::Pending,
                attachment: None,
            });
        }
    }
}

smithay::reexports::wayland_server::delegate_global_dispatch!(State: [WlDataDeviceManager: ()] => DataDeviceState);
smithay::reexports::wayland_server::delegate_dispatch!(State: [WlDataDeviceManager: ()] => DataDeviceState);

impl Dispatch<WlDataDevice, DataDeviceUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlDataDevice,
        request: wl_data_device::Request,
        data: &DataDeviceUserData,
        display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match &request {
            wl_data_device::Request::SetSelection {
                source: Some(source),
                ..
            } => {
                if state
                    .toplevel_drags
                    .drags
                    .iter()
                    .any(|drag| &drag.source == source)
                {
                    source.post_error(
                        wl_data_source::Error::InvalidSource,
                        "a toplevel drag source cannot be used for a selection",
                    );
                    return;
                }
                state.toplevel_drags.used_sources.insert(source.clone());
            }
            wl_data_device::Request::StartDrag {
                source: Some(source),
                ..
            } => {
                state.toplevel_drags.used_sources.insert(source.clone());
            }
            _ => {}
        }
        <DataDeviceState as Dispatch<WlDataDevice, DataDeviceUserData, Self>>::request(
            state, client, resource, request, data, display, data_init,
        );
    }
}

impl Dispatch<WlDataSource, DataSourceUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlDataSource,
        request: wl_data_source::Request,
        data: &DataSourceUserData,
        display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        <DataDeviceState as Dispatch<WlDataSource, DataSourceUserData, Self>>::request(
            state, client, resource, request, data, display, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: ClientId,
        source: &WlDataSource,
        data: &DataSourceUserData,
    ) {
        state.toplevel_drags.used_sources.remove(source);
        state
            .toplevel_drags
            .drags
            .retain(|drag| &drag.source != source);
        <DataDeviceState as Dispatch<WlDataSource, DataSourceUserData, Self>>::destroyed(
            state, client, source, data,
        );
    }
}

impl Dispatch<XdgToplevelDragV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgToplevelDragV1,
        request: xdg_toplevel_drag_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_toplevel_drag_v1::Request::Attach {
                toplevel,
                x_offset,
                y_offset,
            } => {
                let Some(toplevel) = state.xdg_shell_state().get_toplevel(&toplevel) else {
                    return;
                };
                let Some(drag) = state
                    .toplevel_drags
                    .drags
                    .iter_mut()
                    .find(|d| &d.resource == resource)
                else {
                    return;
                };
                if drag.attachment.is_some() {
                    resource.post_error(
                        xdg_toplevel_drag_v1::Error::ToplevelAttached,
                        "a toplevel is already attached",
                    );
                    return;
                }
                if drag.phase == Phase::Finished {
                    return;
                }
                drag.attachment = Some(Attachment {
                    surface: toplevel.wl_surface().clone(),
                    offset: (x_offset, y_offset).into(),
                });
                state.update_toplevel_drag();
                state.request_redraw();
            }
            xdg_toplevel_drag_v1::Request::Destroy
                if state.toplevel_drags.drags.iter().any(|drag| {
                    &drag.resource == resource
                        && drag.phase == Phase::Active
                        && drag.source.is_alive()
                }) =>
            {
                resource.post_error(
                    xdg_toplevel_drag_v1::Error::OngoingDrag,
                    "the data-device drag has not ended",
                );
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &XdgToplevelDragV1, _data: &()) {
        if let Some(drag) = state
            .toplevel_drags
            .drags
            .iter_mut()
            .find(|d| &d.resource == resource)
        {
            drag.attachment = None;
        }
    }
}
