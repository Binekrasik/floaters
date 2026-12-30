//! What connected outputs support, and applying a new output layout to them.
use super::{
    DisabledOutput, NativeBackend, NativeOutput, OutputFeedback, VrrHold, drm_mode_timing,
};
use crate::{
    frame::scheduling::Schedule,
    outputs::{ModeDescription, OutputDescription, OutputSupport, Support},
    state::State,
};
use anyhow::{Context, Result};
use floaters_core::OutputId;
use floaters_ipc::config::Diagnostic;
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        allocator::{
            Fourcc,
            gbm::{GbmAllocator, GbmBufferFlags},
        },
        drm::compositor::DrmCompositor,
        renderer::Bind,
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::drm::control::{Device, connector},
    utils::Transform,
};
use std::{collections::HashSet, path::Path};

/// Settings of a disabled output that only take effect once it is enabled again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct KeptSettings {
    pub(super) position: (i32, i32),
    pub(super) transform: crate::config::schema::Transform,
    pub(super) overscan: u8,
    pub(super) scale: crate::config::schema::Scale,
    pub(super) vrr: bool,
    pub(super) color_profile: Option<String>,
}
impl KeptSettings {
    pub(super) fn planned(planned: &crate::outputs::Planned) -> Self {
        Self {
            position: planned.position,
            transform: planned.transform,
            overscan: planned.overscan,
            scale: planned.scale,
            vrr: planned.vrr,
            color_profile: planned.color_profile.clone(),
        }
    }
}

impl NativeBackend {
    #[expect(
        clippy::too_many_lines,
        reason = "Connector enumeration and CRTC admission share the DRM resource snapshot"
    )]
    pub(crate) fn refresh_outputs(
        &mut self,
        display: &smithay::reexports::wayland_server::DisplayHandle,
    ) -> Result<()> {
        let resources = self
            .device
            .resource_handles()
            .context("enumerate DRM resources")?;
        // Forced probes, although each can block for as long as the display takes to answer. The
        // kernel's interface requires one after every hotplug event: until then the status, modes
        // and EDID it reports may be those from before, and which drivers update them sooner
        // differs. This only runs at startup, on hotplug and when the session is activated.
        let connectors = resources
            .connectors()
            .iter()
            .filter_map(|handle| self.device.get_connector(*handle, true).ok())
            .filter(|connector| connector.state() == connector::State::Connected)
            .collect::<Vec<_>>();
        self.outputs.retain_mut(|output| {
            let connected = output
                .scanout
                .pending_connectors()
                .into_iter()
                .any(|handle| {
                    connectors
                        .iter()
                        .any(|connector| connector.handle() == handle)
                });
            if !connected {
                output.cancel_prepared();
                self.retired_buffers.append(&mut output.rendering_buffers);
                display.remove_global::<State>(output.global.clone());
            }
            connected
        });
        let mut used = self
            .outputs
            .iter()
            .map(|output| output.scanout.crtc())
            .collect::<HashSet<_>>();
        let previous = std::mem::take(&mut self.disabled);
        for connector in connectors {
            let name = connector_name(&connector);
            if self.disabled_names.contains(&name) {
                let kept = previous
                    .iter()
                    .find(|output| output.name == name)
                    .map(|output| output.kept.clone())
                    .unwrap_or_default();
                let modes: Vec<_> = connector
                    .modes()
                    .iter()
                    .take(floaters_ipc::outputs::MAX_MODES)
                    .map(|mode| (describe_drm_mode(mode), *mode))
                    .collect();
                let mode = self
                    .chosen_modes
                    .get(&name)
                    .copied()
                    .filter(|mode| connector.modes().contains(mode))
                    .or_else(|| self.mode_selection.select(connector.modes()));
                self.disabled.push(DisabledOutput {
                    info: crate::outputs::edid::ConnectorInfo::read(
                        &self.device,
                        connector.handle(),
                    ),
                    name,
                    modes,
                    mode,
                    kept,
                });
                continue;
            }
            if self.outputs.iter().any(|output| {
                output
                    .scanout
                    .pending_connectors()
                    .into_iter()
                    .any(|handle| handle == connector.handle())
            }) {
                continue;
            }
            if self.outputs.len() >= 16 {
                tracing::warn!("output limit reached");
                break;
            }
            let chosen = self
                .chosen_modes
                .get(&name)
                .copied()
                .filter(|mode| connector.modes().contains(mode));
            let Some(mode) = chosen.or_else(|| self.mode_selection.select(connector.modes()))
            else {
                continue;
            };
            let crtc = connector
                .encoders()
                .iter()
                .filter_map(|handle| self.device.get_encoder(*handle).ok())
                .flat_map(|encoder| resources.filter_crtcs(encoder.possible_crtcs()))
                .find(|crtc| !used.contains(crtc));
            let Some(crtc) = crtc else {
                tracing::warn!(connector = ?connector.handle(), "no free compatible CRTC");
                continue;
            };
            let surface = self
                .device
                .create_surface(crtc, mode, &[connector.handle()])
                .context("create DRM output")?;
            let info = crate::outputs::edid::ConnectorInfo::read(&self.device, connector.handle());
            let edid = info.edid.clone().unwrap_or_default();
            let output = Output::new(
                name,
                PhysicalProperties {
                    size: connector
                        .size()
                        .map_or((0, 0), |(width, height)| {
                            (
                                i32::try_from(width).unwrap_or(0),
                                i32::try_from(height).unwrap_or(0),
                            )
                        })
                        .into(),
                    subpixel: Subpixel::Unknown,
                    make: edid.make.clone().unwrap_or_else(|| "Unknown".into()),
                    model: edid.model.clone().unwrap_or_else(|| "DRM display".into()),
                },
            );
            let wl_mode = Mode::from(mode);
            let x = self
                .outputs
                .iter()
                .filter_map(|output| {
                    output
                        .output
                        .current_mode()
                        .map(|mode| output.origin.0.saturating_add(mode.size.w))
                })
                .max()
                .unwrap_or(0);
            output.change_current_state(
                Some(wl_mode),
                Some(Transform::Normal),
                None,
                Some((x, 0).into()),
            );
            output.set_preferred(wl_mode);
            let scanout = DrmCompositor::new(&output, surface, None,
                GbmAllocator::new(self.gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT),
                super::framebuffer_exporter(&self.gbm, self.render_node),
                [Fourcc::Argb8888, Fourcc::Abgr8888], <VulkanRenderer as Bind<smithay::backend::allocator::dmabuf::Dmabuf>>::supported_formats(&self.renderer).context("renderer exposes no DMA-BUF render targets")?.iter().copied(), self.device.cursor_size(), Some(self.gbm.clone())).context("create Vulkan-compatible KMS swapchain")?;
            let dmabuf_feedback =
                OutputFeedback::new(&self.renderer, self.device.device_id(), &scanout)
                    .inspect_err(|error| {
                        tracing::warn!(
                            ?error,
                            "no scanout DMA-BUF feedback; clients get render feedback"
                        );
                    })
                    .ok();
            let global = output.create_global::<State>(display);
            let id = OutputId(u32::from(crtc));
            tracing::info!(
                ?id,
                connector = %output.name(),
                width = wl_mode.size.w,
                height = wl_mode.size.h,
                refresh_millihertz = wl_mode.refresh,
                "output connected"
            );
            self.outputs.push(NativeOutput {
                prepared: None,
                last_rendered: std::time::Duration::ZERO,
                configuration_modes: connector
                    .modes()
                    .iter()
                    .take(256)
                    .map(|mode| {
                        let timing = drm_mode_timing(mode);
                        let id = crate::config::mode_identifier(&timing);
                        serde_json::json!({"id":id,"timing":timing})
                    })
                    .collect(),
                modes: connector
                    .modes()
                    .iter()
                    .take(floaters_ipc::outputs::MAX_MODES)
                    .map(|mode| (describe_drm_mode(mode), *mode))
                    .collect(),
                info,
                id,
                output,
                scanout,
                schedule: Schedule::default(),
                latency: crate::frame::latency::Diagnostics::default(),
                timing: None,
                cursor_only: false,
                tearing_flip: false,
                cursor_plane_disabled: false,
                plane_tests: crate::scene::plane_tests::PlaneTests::default(),
                origin: (x, 0),
                global,
                pending_buffers: Vec::new(),
                displayed_buffers: Vec::new(),
                backdrops: crate::scene::blur::Backdrops::default(),
                dmabuf_feedback,
                scanout_status: crate::scene::scanout::Scanout::NoCandidate,
                effects: crate::scene::effects::Effects::default(),
                perf: crate::overlays::performance::History::default(),
                rendering_buffers: Vec::new(),
                card_frames: 0,
                shows_lock: false,
                modeset_pending: false,
                kms_stalled: false,
                transform: crate::config::schema::Transform::Normal,
                overscan: 0,
                scale: crate::config::schema::Scale::ONE,
                color_profile: None,
                vrr: false,
                vrr_hold: VrrHold::Released,
                gamma_size: {
                    use smithay::reexports::drm::control::Device as _;
                    self.device
                        .get_crtc(crtc)
                        .map_or(0, |info| info.gamma_length() as usize)
                },
            });
            if let Some(output) = self.outputs.last_mut() {
                output.schedule.request();
            }
            used.insert(crtc);
        }
        // Each output holds at most one prepared and one queued frame, plus headroom for async captures.
        self.renderer
            .set_submission_slots(self.outputs.len().saturating_mul(2).saturating_add(4));
        Ok(())
    }
}

/// Connector name as the kernel's sysfs and other compositors spell it, such as `DP-1`.
pub(crate) fn connector_name(connector: &connector::Info) -> String {
    let interface = match connector.interface() {
        connector::Interface::DisplayPort => "DP",
        connector::Interface::HDMIA => "HDMI-A",
        connector::Interface::HDMIB => "HDMI-B",
        connector::Interface::EmbeddedDisplayPort => "eDP",
        connector::Interface::DVII => "DVI-I",
        connector::Interface::DVID => "DVI-D",
        connector::Interface::DVIA => "DVI-A",
        connector::Interface::VGA => "VGA",
        connector::Interface::LVDS => "LVDS",
        connector::Interface::DSI => "DSI",
        connector::Interface::Virtual => "Virtual",
        connector::Interface::USB => "USB",
        connector::Interface::Writeback => "Writeback",
        _ => return format!("{:?}-{}", connector.interface(), connector.interface_id()),
    };
    format!("{interface}-{}", connector.interface_id())
}

fn physical_mm(output: &Output) -> Option<[u32; 2]> {
    let size = output.physical_properties().size;
    u32::try_from(size.w)
        .ok()
        .zip(u32::try_from(size.h).ok())
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map(|(width, height)| [width, height])
}

/// Describes a DRM mode; its id is a digest of the full timings, so modes that round to the
/// same size and rate stay distinct.
pub(crate) fn describe_drm_mode(
    mode: &smithay::reexports::drm::control::Mode,
) -> crate::outputs::ModeDescription {
    use smithay::reexports::drm::control::{ModeFlags, ModeTypeFlags};
    let (width, height) = mode.size();
    crate::outputs::ModeDescription {
        id: crate::config::mode_identifier(&drm_mode_timing(mode)),
        width: u32::from(width),
        height: u32::from(height),
        refresh_mhz: u32::try_from(Mode::from(*mode).refresh).unwrap_or(0),
        preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
        interlaced: mode.flags().contains(ModeFlags::INTERLACE),
    }
}

/// What a DRM output supports, from its connector properties.
fn drm_supports(
    info: &crate::outputs::edid::ConnectorInfo,
    modes: usize,
    gamma: bool,
) -> OutputSupport {
    let mut supports =
        crate::outputs::unsupported_all("Floaters can't change this on a running display yet");
    supports.enable = Support::Confirm;
    supports.position = Support::Live;
    supports.scale = Support::Confirm;
    supports.transform = Support::Confirm;
    supports.overscan = Support::Confirm;
    supports.overscan_max = crate::config::schema::MAX_OVERSCAN;
    if gamma {
        supports.color_profile = Support::Confirm;
        supports.color_profiles = crate::outputs::color::installed();
    } else {
        supports.color_profile =
            crate::outputs::unsupported("This display controller has no gamma table");
    }
    supports.mode = if modes > 0 {
        Support::Confirm
    } else {
        crate::outputs::unsupported("This display reports no modes")
    };
    supports.vrr = if info.vrr_capable {
        Support::Confirm
    } else {
        crate::outputs::unsupported("This display doesn't support variable refresh rate")
    };
    let hdr = info.edid.as_ref().is_some_and(|edid| edid.hdr) && info.hdr_metadata;
    supports.hdr = crate::outputs::unsupported(if hdr {
        "Floaters can't drive HDR displays yet"
    } else {
        "This display doesn't support HDR"
    });
    supports
}

#[expect(
    clippy::too_many_arguments,
    reason = "enabled and disabled outputs keep their state in different structs"
)]
pub(super) fn drm_description(
    name: &str,
    info: &crate::outputs::edid::ConnectorInfo,
    modes: &[(ModeDescription, smithay::reexports::drm::control::Mode)],
    current: Option<smithay::reexports::drm::control::Mode>,
    session_output: Option<u32>,
    position: (i32, i32),
    fallback_mm: Option<[u32; 2]>,
    gamma: bool,
) -> OutputDescription {
    let mode = current.and_then(|current| {
        modes
            .iter()
            .find(|(_, drm)| *drm == current)
            .map(|(mode, _)| mode.id.clone())
    });
    let edid = info.edid.clone().unwrap_or_default();
    OutputDescription {
        label: edid.label().unwrap_or_else(|| name.to_owned()),
        physical_mm: edid.physical_mm.or(fallback_mm),
        identity: floaters_ipc::outputs::Identity {
            connector: name.to_owned(),
            make: edid.make,
            model: edid.model,
            serial: edid.serial,
        },
        session_output,
        primary: false,
        current: crate::outputs::plain_settings(session_output.is_some(), mode, position),
        modes: modes.iter().map(|(mode, _)| mode.clone()).collect(),
        supports: drm_supports(info, modes.len(), gamma),
    }
}

impl NativeBackend {
    /// Turns an output off: dropping its compositor disables the CRTC and connector in one
    /// blocking commit, and the CRTC becomes free for other outputs. The connector stays
    /// described as a [`DisabledOutput`] with the settings it had.
    fn disable_output(&mut self, index: usize) {
        let mut output = self.outputs.remove(index);
        output.cancel_prepared();
        self.retired_buffers.append(&mut output.rendering_buffers);
        self.display.remove_global::<State>(output.global.clone());
        let name = output.output.name();
        let mode = output.scanout.pending_mode();
        self.chosen_modes.insert(name.clone(), mode);
        self.disabled_names.insert(name.clone());
        self.disabled.retain(|disabled| disabled.name != name);
        self.disabled.push(DisabledOutput {
            name: name.clone(),
            info: output.info.clone(),
            modes: std::mem::take(&mut output.modes),
            mode: Some(mode),
            kept: KeptSettings {
                position: output.origin,
                transform: output.transform,
                overscan: output.overscan,
                scale: output.scale,
                vrr: output.vrr,
                color_profile: output.color_profile.clone(),
            },
        });
        let started = std::time::Instant::now();
        drop(output);
        tracing::info!(
            output = %name,
            elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            "output disabled"
        );
    }
}

impl crate::outputs::OutputBackend for NativeBackend {
    fn describe(&self) -> Vec<OutputDescription> {
        let enabled = self.outputs.iter().map(|output| {
            let mut description = drm_description(
                &output.output.name(),
                &output.info,
                &output.modes,
                Some(output.scanout.pending_mode()),
                Some(output.id.0),
                output.origin,
                physical_mm(&output.output),
                output.gamma_size > 0,
            );
            description
                .current
                .color_profile
                .clone_from(&output.color_profile);
            description.current.transform = output.transform;
            description.current.overscan = output.overscan;
            description.current.scale = output.scale.factor();
            description.current.vrr = output.vrr;
            description
        });
        let disabled = self.disabled.iter().map(DisabledOutput::describe);
        enabled.chain(disabled).collect()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Mode tests, enables and disables share one rollback path"
    )]
    fn apply(&mut self, plan: &crate::outputs::Plan) -> Result<(), Diagnostic> {
        let failed = |field: &str, message: String| {
            crate::config::schema::error("device_failed", field, message)
        };
        let find_mode = |modes: &[(ModeDescription, smithay::reexports::drm::control::Mode)],
                         wanted: Option<&ModeDescription>| {
            wanted.and_then(|wanted| {
                modes
                    .iter()
                    .find(|(mode, _)| mode.id == wanted.id)
                    .map(|(_, drm)| *drm)
            })
        };
        // Profiles are read before anything changes, so a bad file rejects the whole plan.
        for planned in &plan.outputs {
            if let Some(path) = &planned.color_profile {
                crate::outputs::color::ramp(Path::new(path), 256)
                    .map_err(|error| failed("outputs.rules.color_profile", error))?;
            }
        }
        // Mode changes on enabled outputs: a TEST_ONLY commit each, undone together on failure.
        let mut switched = Vec::new();
        for planned in plan.outputs.iter().filter(|planned| planned.enabled) {
            let Some(index) = self
                .outputs
                .iter()
                .position(|output| output.output.name() == planned.connector)
            else {
                continue;
            };
            let output = &mut self.outputs[index];
            let Some(mode) = find_mode(&output.modes, planned.mode.as_ref()) else {
                continue;
            };
            let previous = output.scanout.pending_mode();
            if mode == previous {
                continue;
            }
            // Some monitors show garbage when they resync to a new mode with variable refresh
            // on, so it stays off until the new mode has been on screen for a moment.
            let held = output.scanout.vrr_enabled() && output.scanout.use_vrr(false).is_ok();
            if let Err(error) = output.scanout.use_mode(mode) {
                if held && let Err(error) = output.scanout.use_vrr(true) {
                    tracing::error!(?error, output = %output.output.name(), "restore VRR");
                }
                for (index, previous, held) in switched {
                    let output: &mut NativeOutput = &mut self.outputs[index];
                    if let Err(error) = output.scanout.use_mode(previous) {
                        tracing::error!(?error, output = %output.output.name(), "restore mode");
                    }
                    if held && let Err(error) = output.scanout.use_vrr(true) {
                        tracing::error!(?error, output = %output.output.name(), "restore VRR");
                    }
                }
                return Err(failed(
                    "outputs.rules.mode",
                    format!("The display refused the mode: {error}"),
                ));
            }
            switched.push((index, previous, held));
        }
        // Variable refresh on enabled outputs, also checked with TEST_ONLY commits.
        let mut toggled = Vec::new();
        for planned in plan.outputs.iter().filter(|planned| planned.enabled) {
            let Some(index) = self
                .outputs
                .iter()
                .position(|output| output.output.name() == planned.connector)
            else {
                continue;
            };
            let output = &mut self.outputs[index];
            let held = switched
                .iter()
                .any(|(switched, _, held)| *switched == index && *held)
                || output.vrr_hold != VrrHold::Released;
            if output.vrr == planned.vrr {
                continue;
            }
            if held {
                // Applied when the held variable refresh resumes.
                output.vrr = planned.vrr;
                continue;
            }
            if let Err(error) = output.scanout.use_vrr(planned.vrr) {
                for index in toggled {
                    let output: &mut NativeOutput = &mut self.outputs[index];
                    output.vrr = !output.vrr;
                    if let Err(error) = output.scanout.use_vrr(output.vrr) {
                        tracing::error!(?error, output = %output.output.name(), "restore VRR");
                    }
                }
                for (index, previous, held) in switched {
                    let output: &mut NativeOutput = &mut self.outputs[index];
                    if let Err(error) = output.scanout.use_mode(previous) {
                        tracing::error!(?error, output = %output.output.name(), "restore mode");
                    }
                    if held && let Err(error) = output.scanout.use_vrr(true) {
                        tracing::error!(?error, output = %output.output.name(), "restore VRR");
                    }
                }
                return Err(failed(
                    "outputs.rules.vrr",
                    format!("The display refused variable refresh rate: {error}"),
                ));
            }
            tracing::info!(output = %planned.connector, vrr = planned.vrr, "variable refresh rate changed");
            output.vrr = planned.vrr;
            output.schedule.request_damage();
            toggled.push(index);
        }
        for (index, _, held) in &switched {
            let output = &mut self.outputs[*index];
            if *held {
                output.vrr_hold = VrrHold::Modeset;
            }
            let mode = output.scanout.pending_mode();
            output.cancel_prepared();
            output.backdrops = crate::scene::blur::Backdrops::default();
            output
                .output
                .change_current_state(Some(Mode::from(mode)), None, None, None);
            output.modeset_pending = true;
            output.schedule.request_damage();
            self.chosen_modes.insert(output.output.name(), mode);
            tracing::info!(
                output = %output.output.name(),
                width = mode.size().0,
                height = mode.size().1,
                refresh_millihertz = Mode::from(mode).refresh,
                "output mode changed"
            );
        }
        // Outputs turned on again get a CRTC and a compositor from the connector list.
        let enabling: Vec<String> = plan
            .outputs
            .iter()
            .filter(|planned| planned.enabled && self.disabled_names.contains(&planned.connector))
            .map(|planned| planned.connector.clone())
            .collect();
        if !enabling.is_empty() {
            // Restored if enabling fails, so the connectors stay described.
            let parked: Vec<DisabledOutput> = self
                .disabled
                .iter()
                .filter(|output| enabling.contains(&output.name))
                .cloned()
                .collect();
            for planned in plan
                .outputs
                .iter()
                .filter(|planned| enabling.contains(&planned.connector))
            {
                if let Some(disabled) = self
                    .disabled
                    .iter()
                    .find(|output| output.name == planned.connector)
                    && let Some(mode) = find_mode(&disabled.modes, planned.mode.as_ref())
                {
                    self.chosen_modes.insert(planned.connector.clone(), mode);
                }
                self.disabled_names.remove(&planned.connector);
            }
            let display = self.display.clone();
            let refreshed = self.refresh_outputs(&display);
            let missing: Vec<&String> = enabling
                .iter()
                .filter(|name| {
                    !self
                        .outputs
                        .iter()
                        .any(|output| output.output.name() == **name)
                })
                .collect();
            if refreshed.is_err() || !missing.is_empty() {
                let reason = refreshed.err().map_or_else(
                    || "No free display controller for this output".to_owned(),
                    |error| format!("{error:#}"),
                );
                self.disabled_names.extend(enabling.iter().cloned());
                while let Some(index) = self
                    .outputs
                    .iter()
                    .position(|output| enabling.contains(&output.output.name()))
                {
                    self.disable_output(index);
                }
                for output in parked {
                    self.disabled
                        .retain(|disabled| disabled.name != output.name);
                    self.disabled.push(output);
                }
                for (index, previous, held) in switched {
                    let Some(output) = self.outputs.get_mut(index) else {
                        continue;
                    };
                    if let Err(error) = output.scanout.use_mode(previous) {
                        tracing::error!(?error, "restore mode after a failed enable");
                    }
                    if held {
                        output.vrr_hold = VrrHold::Released;
                        if let Err(error) = output.scanout.use_vrr(true) {
                            tracing::error!(?error, "restore VRR after a failed enable");
                        }
                    }
                }
                return Err(failed("outputs.rules.enabled", reason));
            }
        }
        for planned in plan.outputs.iter().filter(|planned| !planned.enabled) {
            if let Some(index) = self
                .outputs
                .iter()
                .position(|output| output.output.name() == planned.connector)
            {
                self.disable_output(index);
            }
        }
        if !enabling.is_empty() || plan.outputs.iter().any(|planned| !planned.enabled) {
            self.renderer
                .set_submission_slots(self.outputs.len().saturating_mul(2).saturating_add(4));
        }
        for planned in &plan.outputs {
            let Some(output) = self
                .outputs
                .iter_mut()
                .find(|output| output.output.name() == planned.connector)
            else {
                if let Some(disabled) = self
                    .disabled
                    .iter_mut()
                    .find(|output| output.name == planned.connector)
                {
                    let mode = find_mode(&disabled.modes, planned.mode.as_ref());
                    disabled.keep(planned, mode);
                    if let Some(mode) = mode {
                        self.chosen_modes.insert(planned.connector.clone(), mode);
                    }
                }
                continue;
            };
            if output.origin != planned.position {
                output.origin = planned.position;
                output
                    .output
                    .change_current_state(None, None, None, Some(planned.position.into()));
                output.schedule.request_damage();
            }
            if output.color_profile != planned.color_profile {
                let previous =
                    std::mem::replace(&mut output.color_profile, planned.color_profile.clone());
                if let Err(error) = output.load_gamma(&self.device) {
                    tracing::warn!(%error, output = %planned.connector, "colour profile not loaded");
                    output.color_profile = previous;
                } else {
                    tracing::info!(output = %planned.connector, profile = ?planned.color_profile, "colour profile loaded");
                }
            }
            // Outputs enabled by this plan start without variable refresh.
            if output.vrr != planned.vrr {
                output.vrr = planned.vrr;
                if output.vrr_hold == VrrHold::Released
                    && let Err(error) = output.scanout.use_vrr(planned.vrr)
                {
                    tracing::warn!(?error, output = %planned.connector, "variable refresh rate refused");
                    output.vrr = output.scanout.vrr_enabled();
                }
            }
            if output.transform != planned.transform
                || output.overscan != planned.overscan
                || output.scale != planned.scale
            {
                output.cancel_prepared();
                output.transform = planned.transform;
                output.overscan = planned.overscan;
                output.scale = planned.scale;
                output.output.change_current_state(
                    None,
                    Some(crate::outputs::layout::smithay_transform(planned.transform)),
                    Some(crate::outputs::layout::smithay_scale(planned.scale)),
                    None,
                );
                output.backdrops = crate::scene::blur::Backdrops::default();
                output.scanout.reset_buffers();
                output.schedule.request_damage();
            }
        }
        Ok(())
    }
}
