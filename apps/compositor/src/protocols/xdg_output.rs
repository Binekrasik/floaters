//! `zxdg_output_manager_v1`: every output's desktop area as a logical position and size.
//!
//! Smithay's own xdg-output sizes an output from its mode and transform alone, but the desktop
//! area also leaves out the overscan inset. This reports [`State::output_desktop_area`], the
//! rectangle that windows, the pointer and absolute input devices use. Tablet drivers such as
//! `OpenTabletDriver` build their monitor layout from these events, and Xwayland its `RandR`
//! outputs. A client with a client scale (Xwayland, see [`crate::xwayland`]) gets the area in its
//! own coordinates.
use crate::state::State;
use floaters_core::Rect;
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::xdg::xdg_output::zv1::server::{
            zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
            zxdg_output_v1::{self, ZxdgOutputV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId, protocol::wl_output::WlOutput,
        },
    },
    utils::{Logical, Point},
};

/// Version 3 ends each update with `wl_output.done` instead of `zxdg_output_v1.done`.
const VERSION: u32 = 3;

/// User data of the manager global and its instances.
pub(crate) struct ManagerData;

/// User data of a `zxdg_output_v1`.
pub(crate) struct OutputData;

pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, ZxdgOutputManagerV1, _>(VERSION, ManagerData);
}

/// Live `zxdg_output_v1` objects and the area each was last told.
#[derive(Default)]
pub(crate) struct XdgOutputs {
    instances: Vec<Instance>,
}

struct Instance {
    resource: ZxdgOutputV1,
    output: WlOutput,
    sent: Option<Rect>,
}

impl Instance {
    /// Sends what changed since the last update, then the event that closes the update.
    fn update(&mut self, area: Rect) {
        let previous = self.sent.replace(area);
        if previous == Some(area) {
            return;
        }
        if previous.is_none_or(|old| (old.x(), old.y()) != (area.x(), area.y())) {
            self.resource.logical_position(area.x(), area.y());
        }
        if previous.is_none_or(|old| (old.width(), old.height()) != (area.width(), area.height())) {
            self.resource
                .logical_size(side(area.width()), side(area.height()));
        }
        self.done();
    }

    fn done(&self) {
        if self.resource.version() < 3 {
            self.resource.done();
        } else if self.output.version() >= 2 {
            self.output.done();
        }
    }
}

fn side(length: u32) -> i32 {
    i32::try_from(length).unwrap_or(i32::MAX)
}

/// `area` in the coordinates of a client whose own start at `origin` on the desktop and are
/// `client_scale` times as large. Both edges are scaled and rounded, so neighbouring areas still
/// meet.
pub(crate) fn client_rect(area: Rect, origin: Point<i32, Logical>, client_scale: f64) -> Rect {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the result is clamped to the i32 range first"
    )]
    let edge = |value: i64| {
        #[expect(
            clippy::cast_precision_loss,
            reason = "desktop coordinates are far below 2^52"
        )]
        let scaled = (value as f64 * client_scale).round();
        scaled.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    };
    let x = i64::from(area.x()) - i64::from(origin.x);
    let y = i64::from(area.y()) - i64::from(origin.y);
    let left = edge(x);
    let top = edge(y);
    let right = edge(x + i64::from(area.width()));
    let bottom = edge(y + i64::from(area.height()));
    Rect::new(
        left,
        top,
        right.abs_diff(left).max(1),
        bottom.abs_diff(top).max(1),
    )
    .unwrap_or(area)
}

impl State {
    /// How the scene of the output `id` maps onto its rotated physical pixels, or `None` while
    /// it shows no desktop.
    pub(crate) fn output_placement(
        &self,
        id: floaters_core::OutputId,
    ) -> Option<crate::outputs::layout::ScenePlacement> {
        if let Some(backend) = &self.backend {
            return backend
                .outputs
                .iter()
                .find(|native| native.id == id)
                .and_then(|native| Some(native.mapping()?.placement()));
        }
        if let Some(headless) = &self.headless {
            return headless
                .outputs
                .iter()
                .find(|headless| headless.id == id && headless.area().is_some())
                .and_then(|headless| Some(headless.mapping()?.placement()));
        }
        let bounds = self.policy.output_bounds(id)?;
        Some(crate::outputs::layout::ScenePlacement::unscaled((
            bounds.x(),
            bounds.y(),
        )))
    }

    /// The scale of the output `id`, 1 when it is unknown.
    pub(crate) fn output_scale(&self, id: floaters_core::OutputId) -> crate::config::schema::Scale {
        self.output_placement(id)
            .map_or(crate::config::schema::Scale::ONE, |placement| {
                placement.scale
            })
    }

    /// The desktop area `output` shows, or `None` while it shows none.
    pub(crate) fn output_desktop_area(&self, output: &Output) -> Option<Rect> {
        if let Some(backend) = &self.backend {
            return backend
                .outputs
                .iter()
                .find(|native| &native.output == output)
                .and_then(|native| Some(native.mapping()?.area));
        }
        if let Some(headless) = &self.headless {
            return headless
                .outputs
                .iter()
                .find(|headless| &headless.output == output)
                .and_then(crate::backend::headless::HeadlessOutput::area);
        }
        if let Some(nested) = &self.nested {
            return (&nested.output == output).then(|| nested.area());
        }
        #[cfg(test)]
        if let Some((_, area)) = self.test_output_area {
            return Some(area);
        }
        None
    }

    /// `area` in the coordinates of the client that owns `resource`. Xwayland gets X11 ones.
    fn client_area(&self, resource: &ZxdgOutputV1, area: Rect) -> Rect {
        use smithay::wayland::compositor::CompositorHandler as _;
        let Some(client) = resource.client() else {
            return area;
        };
        let origin = if self.xwayland.client.as_ref() == Some(&client) {
            self.xwayland.origin
        } else {
            Point::default()
        };
        client_rect(
            area,
            origin,
            self.client_compositor_state(&client).client_scale(),
        )
    }

    /// Tells every `zxdg_output_v1` its output's desktop area where that changed.
    pub(crate) fn update_xdg_outputs(&mut self) {
        let mut instances = std::mem::take(&mut self.xdg_outputs.instances);
        instances.retain(|instance| instance.resource.is_alive());
        for instance in &mut instances {
            if let Some(area) = Output::from_resource(&instance.output)
                .and_then(|output| self.output_desktop_area(&output))
            {
                instance.update(self.client_area(&instance.resource, area));
            }
        }
        self.xdg_outputs.instances = instances;
        self.refresh_capture_constraints();
    }
}

impl GlobalDispatch<ZxdgOutputManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<ZxdgOutputManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ZxdgOutputManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _manager: &ZxdgOutputManagerV1,
        request: zxdg_output_manager_v1::Request,
        _data: &ManagerData,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_output_manager_v1::Request::GetXdgOutput {
            id,
            output: wl_output,
        } = request
        {
            let resource = data_init.init(id, OutputData);
            let output = Output::from_resource(&wl_output);
            if resource.version() >= 2
                && let Some(output) = &output
            {
                resource.name(output.name());
                resource.description(output.description());
            }
            let mut instance = Instance {
                resource,
                output: wl_output,
                sent: None,
            };
            match output.and_then(|output| state.output_desktop_area(&output)) {
                Some(area) => instance.update(state.client_area(&instance.resource, area)),
                // A disabled or removed output has no area; close the update anyway.
                None => instance.done(),
            }
            state.xdg_outputs.instances.push(instance);
        }
    }
}

impl Dispatch<ZxdgOutputV1, OutputData> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZxdgOutputV1,
        _request: zxdg_output_v1::Request,
        _data: &OutputData,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // `destroy` is the only request; `destroyed` forgets the object.
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &ZxdgOutputV1, _data: &OutputData) {
        state
            .xdg_outputs
            .instances
            .retain(|instance| instance.resource != *resource);
    }
}
