//! Native seat, DRM device and per-connector GBM swapchains.
//! The event loop owns all handles. Rendering never waits for vblank on the input path.
use crate::outputs::{ModeDescription, OutputDescription, OutputSupport, Support};
use crate::{output_modes::ModeSelection, protocol::State, scheduling::Schedule};
use anyhow::{Context, Result, bail};
use floaters_core::{OutputId, Rect};
use floaters_ipc::config::Diagnostic;
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        allocator::{
            Fourcc,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmNode, NodeType,
            compositor::DrmCompositor, exporter::gbm::GbmFramebufferExporter,
        },
        renderer::Bind,
        session::{Session, libseat::LibSeatSession},
        udev::primary_gpu,
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::wayland_server::backend::GlobalId,
    reexports::{
        calloop::LoopHandle,
        drm::control::{Device, connector},
        rustix::fs::OFlags,
    },
    utils::{DeviceFd, Transform},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
pub(crate) type Scanout = DrmCompositor<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    OutputPresentationFeedback,
    DrmDeviceFd,
>;
/// DMA-BUF feedback for surfaces whose primary scanout output is a native output: `scanout`
/// adds a preferred tranche of the formats its KMS planes can show for clients whose buffer
/// is, or was tried as, a plane's content.
pub(crate) struct OutputFeedback {
    pub(crate) render: smithay::wayland::dmabuf::DmabufFeedback,
    pub(crate) scanout: smithay::wayland::dmabuf::DmabufFeedback,
}
impl OutputFeedback {
    fn new(renderer: &VulkanRenderer, drm_device: u64, scanout: &Scanout) -> Result<Self> {
        use smithay::{
            backend::renderer::ImportDma,
            reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags,
            wayland::dmabuf::DmabufFeedbackBuilder,
        };
        let render_device = renderer
            .render_device()
            .context("Vulkan device has no DRM render node")?;
        let render_formats = renderer.dmabuf_formats();
        let surface = scanout.surface();
        // Only formats the renderer also imports, so composition stays available as a fallback.
        let plane_formats: Vec<_> = surface
            .plane_info()
            .formats
            .iter()
            .chain(
                surface
                    .planes()
                    .overlay
                    .iter()
                    .flat_map(|plane| plane.formats.iter()),
            )
            .filter(|format| render_formats.contains(format))
            .copied()
            .collect();
        let builder = DmabufFeedbackBuilder::new(render_device, render_formats.iter().copied());
        Ok(Self {
            render: builder
                .clone()
                .build()
                .context("build render DMA-BUF feedback")?,
            scanout: builder
                .add_preference_tranche(drm_device, Some(TrancheFlags::Scanout), plane_formats)
                .build()
                .context("build scanout DMA-BUF feedback")?,
        })
    }
}
pub(crate) struct PreparedDesktop {
    pub(crate) feedback: OutputPresentationFeedback,
    pub(crate) buffers: Vec<smithay::backend::renderer::utils::Buffer>,
    pub(crate) timing: crate::latency::FrameTiming,
    pub(crate) hardware_cursor: bool,
    pub(crate) allow_tearing: bool,
}
/// Most recently rendered primary-plane image on a native output, reused by zero-recomposition
/// async screen capture.
pub(crate) struct PrimaryCaptureSource {
    pub(crate) image: floaters_vulkan::DmabufImage,
    pub(crate) sync: Option<smithay::backend::renderer::sync::SyncPoint>,
    /// True when the pointer cursor was already composited into `image` (no hardware cursor plane).
    pub(crate) cursor_embedded: bool,
}
#[expect(
    clippy::struct_excessive_bools,
    reason = "cursor, modeset and variable refresh flags change independently"
)]
pub(crate) struct NativeOutput {
    pub(crate) prepared: Option<PreparedDesktop>,
    pub(crate) last_rendered: std::time::Duration,
    pub(crate) configuration_modes: Vec<serde_json::Value>,
    /// The connector's modes, at most [`floaters_ipc::outputs::MAX_MODES`], with the DRM mode
    /// each description names.
    pub(crate) modes: Vec<(
        crate::outputs::ModeDescription,
        smithay::reexports::drm::control::Mode,
    )>,
    /// EDID and display properties read when the connector appeared.
    pub(crate) info: crate::outputs::edid::ConnectorInfo,
    pub(crate) id: OutputId,
    pub(crate) output: Output,
    pub(crate) scanout: Scanout,
    pub(crate) schedule: Schedule,
    pub(crate) latency: crate::latency::Diagnostics,
    pub(crate) timing: Option<crate::latency::FrameTiming>,
    pub(crate) cursor_only: bool,
    /// Whether the currently pending flip was submitted with `DRM_MODE_PAGE_FLIP_ASYNC`.
    pub(crate) tearing_flip: bool,
    pub(crate) cursor_plane_disabled: bool,
    pub(crate) last_submission_id: u64,
    pub(crate) origin: (i32, i32),
    pub(crate) global: GlobalId,
    pub(crate) pending_buffers: Vec<smithay::backend::renderer::utils::Buffer>,
    pub(crate) rendering_buffers: Vec<(
        smithay::backend::renderer::sync::SyncPoint,
        Vec<smithay::backend::renderer::utils::Buffer>,
    )>,
    pub(crate) displayed_buffers: Vec<smithay::backend::renderer::utils::Buffer>,
    /// Backdrop blur state that outlives frames on this output.
    pub(crate) backdrops: crate::scene::blur::Backdrops,
    /// Per-surface DMA-BUF feedback; `None` when it could not be built.
    pub(crate) dmabuf_feedback: Option<OutputFeedback>,
    /// Direct scanout outcome of the latest non-empty desktop frame.
    pub(crate) scanout_status: crate::scene::scanout::Scanout,
    /// Optional effects suspended while composition is slow.
    pub(crate) effects: crate::scene::effects::Effects,
    /// Presented desktop frames for the performance overlay.
    pub(crate) perf: crate::overlay::History,
    /// Presented frames that showed the display confirmation card.
    pub(crate) card_frames: u64,
    /// The next commit performs a modeset; its duration is logged.
    pub(crate) modeset_pending: bool,
    /// Content rotation.
    pub(crate) transform: crate::config::schema::Transform,
    /// Overscan inset in percent of the mode on every edge.
    pub(crate) overscan: u8,
    /// Physical pixels per logical pixel.
    pub(crate) scale: crate::config::schema::Scale,
    /// ICC profile whose calibration curves are on the CRTC's gamma table.
    pub(crate) color_profile: Option<String>,
    /// Entries in the CRTC's gamma table; zero when it has none.
    pub(crate) gamma_size: usize,
    /// Cached Vulkan DMA-BUF imports of this output's GBM swapchain slots, keyed by GEM handle,
    /// so zero-recomposition screen capture avoids per-frame `gbm_bo_get_fd` and `vkAllocateMemory`.
    pub(crate) primary_cache: Vec<(
        smithay::reexports::drm::buffer::Handle,
        floaters_vulkan::DmabufImage,
    )>,
    /// Most recently composited or directly scanned-out primary image for async output capture.
    pub(crate) last_primary: Option<PrimaryCaptureSource>,
    /// Variable refresh as configured.
    pub(crate) vrr: bool,
    /// Whether variable refresh is held off around a modeset.
    pub(crate) vrr_hold: VrrHold,
}

/// Variable refresh held off while a monitor resyncs to a new mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VrrHold {
    /// Not held.
    Released,
    /// Held until the modeset is committed.
    Modeset,
    /// Held until this instant, a moment after the modeset.
    Until(std::time::Instant),
}

impl NativeOutput {
    /// Loads the calibration curves of [`Self::color_profile`], or the linear ramp, into the
    /// CRTC's gamma table through the legacy gamma ioctl, which needs no change to Smithay's
    /// atomic state.
    pub(crate) fn load_gamma(&self, device: &DrmDevice) -> Result<(), String> {
        use smithay::reexports::drm::control::Device as _;
        if self.gamma_size == 0 {
            return Ok(());
        }
        let ramp = match &self.color_profile {
            Some(path) => crate::outputs::color::ramp(Path::new(path), self.gamma_size)?,
            None => crate::outputs::color::Ramp::identity(self.gamma_size),
        };
        device
            .set_gamma(self.scanout.crtc(), &ramp.red, &ramp.green, &ramp.blue)
            .map_err(|error| format!("set gamma: {error}"))
    }

    pub(crate) fn mapping(&self) -> Option<crate::outputs::layout::Mapping> {
        let (width, height) = self.scanout.pending_mode().size();
        crate::outputs::layout::mapping(
            self.origin,
            (u32::from(width), u32::from(height)),
            self.overscan,
            self.transform,
            self.scale,
        )
    }

    /// How the output's scene maps onto its rotated mode.
    pub(crate) fn placement(&self) -> crate::outputs::layout::ScenePlacement {
        self.mapping().map_or(
            crate::outputs::layout::ScenePlacement::unscaled(self.origin),
            |mapping| mapping.placement(),
        )
    }
}

/// A connected output the configuration turned off. It holds no CRTC, but stays in
/// [`crate::outputs::OutputBackend::describe`]: a connector missing there counts as unplugged,
/// and the configuration ignores rules for unplugged connectors, so it could never be turned on
/// again.
#[derive(Clone, Debug)]
pub(crate) struct DisabledOutput {
    name: String,
    info: crate::outputs::edid::ConnectorInfo,
    modes: Vec<(
        crate::outputs::ModeDescription,
        smithay::reexports::drm::control::Mode,
    )>,
    /// The mode it shows when enabled again.
    mode: Option<smithay::reexports::drm::control::Mode>,
    /// What the latest plan asked of it, reported back so that plan stays the current one.
    kept: KeptSettings,
}

/// Settings of a disabled output that only take effect once it is enabled again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct KeptSettings {
    position: (i32, i32),
    transform: crate::config::schema::Transform,
    overscan: u8,
    scale: crate::config::schema::Scale,
    vrr: bool,
    color_profile: Option<String>,
}
impl KeptSettings {
    fn planned(planned: &crate::outputs::Planned) -> Self {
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

impl DisabledOutput {
    fn describe(&self) -> OutputDescription {
        let mut description = drm_description(
            &self.name,
            &self.info,
            &self.modes,
            self.mode,
            None,
            self.kept.position,
            None,
            true,
        );
        description.current.transform = self.kept.transform;
        description.current.overscan = self.kept.overscan;
        description.current.scale = self.kept.scale.factor();
        description.current.vrr = self.kept.vrr;
        description
            .current
            .color_profile
            .clone_from(&self.kept.color_profile);
        description
    }

    /// Records what `planned` asks of this output while it stays off; `mode` is the DRM mode
    /// its planned mode names.
    fn keep(
        &mut self,
        planned: &crate::outputs::Planned,
        mode: Option<smithay::reexports::drm::control::Mode>,
    ) {
        if mode.is_some() {
            self.mode = mode;
        }
        self.kept = KeptSettings::planned(planned);
    }
}
pub(crate) struct NativeBackend {
    pub(crate) renderer: VulkanRenderer,
    pub(crate) device: DrmDevice,
    pub(crate) outputs: Vec<NativeOutput>,
    pub(crate) active: bool,
    pub(crate) retired_buffers: Vec<(
        smithay::backend::renderer::sync::SyncPoint,
        Vec<smithay::backend::renderer::utils::Buffer>,
    )>,
    gbm: GbmDevice<DrmDeviceFd>,
    mode_selection: ModeSelection,
    display: smithay::reexports::wayland_server::DisplayHandle,
    /// Connectors the configuration turned off; [`Self::refresh_outputs`] leaves them dark.
    disabled_names: HashSet<String>,
    /// Connected outputs in `disabled_names`, refreshed with the connector list.
    disabled: Vec<DisabledOutput>,
    /// Modes chosen by the configuration, by connector, used when an output is created.
    chosen_modes: HashMap<String, smithay::reexports::drm::control::Mode>,
}
impl NativeBackend {
    pub(crate) fn new(
        mut session: LibSeatSession,
        requested: Option<&Path>,
        mode_selection: ModeSelection,
        composition: floaters_vulkan::Composition,
        handle: &LoopHandle<'static, State>,
        display: &smithay::reexports::wayland_server::DisplayHandle,
    ) -> Result<Self> {
        let path = select_device(requested, &session.seat())?;
        let node = DrmNode::from_path(&path).context("identify DRM device")?;
        let render_node = node
            .node_with_type(NodeType::Render)
            .context("DRM device has no render node")??;
        let render_path = render_node
            .dev_path()
            .context("render node has no device path")?;
        let renderer = VulkanRenderer::new_with_options(
            &render_path,
            floaters_vulkan::GpuPriority::High,
            composition,
        )
        .context("initialize Vulkan renderer")?;
        let fd = session
            .open(
                &path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .context("open seat DRM device")?;
        let fd = DrmDeviceFd::new(DeviceFd::from(fd));
        let (device, notifier) =
            DrmDevice::new(fd.clone(), true).context("initialize atomic DRM device")?;
        let gbm = GbmDevice::new(fd).context("initialize GBM")?;
        handle
            .insert_source(notifier, |event, metadata, state| match event {
                DrmEvent::VBlank(crtc) => state.vblank(crtc, *metadata),
                DrmEvent::Error(error) => tracing::error!(?error, "DRM event failed"),
            })
            .map_err(|error| anyhow::anyhow!("register DRM events: {error}"))?;
        let mut backend = Self {
            renderer,
            device,
            outputs: Vec::new(),
            active: true,
            retired_buffers: Vec::new(),
            gbm,
            mode_selection,
            display: display.clone(),
            disabled_names: HashSet::new(),
            disabled: Vec::new(),
            chosen_modes: HashMap::new(),
        };
        backend.refresh_outputs(display)?;
        if backend.outputs.is_empty() {
            bail!("no connected outputs with usable CRTCs");
        }
        Ok(backend)
    }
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
                GbmFramebufferExporter::new(self.gbm.clone(), None),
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
                latency: crate::latency::Diagnostics::default(),
                timing: None,
                cursor_only: false,
                tearing_flip: false,
                cursor_plane_disabled: false,
                last_submission_id: 0,
                origin: (x, 0),
                global,
                pending_buffers: Vec::new(),
                displayed_buffers: Vec::new(),
                backdrops: crate::scene::blur::Backdrops::default(),
                dmabuf_feedback,
                scanout_status: crate::scene::scanout::Scanout::NoCandidate,
                effects: crate::scene::effects::Effects::default(),
                perf: crate::overlay::History::default(),
                rendering_buffers: Vec::new(),
                card_frames: 0,
                modeset_pending: false,
                transform: crate::config::schema::Transform::Normal,
                overscan: 0,
                scale: crate::config::schema::Scale::ONE,
                color_profile: None,
                vrr: false,
                vrr_hold: VrrHold::Released,
                primary_cache: Vec::new(),
                last_primary: None,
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
    pub(crate) fn areas(&self) -> impl Iterator<Item = (OutputId, Rect)> + '_ {
        self.outputs
            .iter()
            .filter_map(|output| Some((output.id, output.mapping()?.area)))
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

fn drm_mode_timing(mode: &smithay::reexports::drm::control::Mode) -> serde_json::Value {
    serde_json::json!({"clock_khz":mode.clock(),"size":mode.size(),"hsync":mode.hsync(),"vsync":mode.vsync(),"hskew":mode.hskew(),"vscan":mode.vscan(),"flags":mode.flags().bits()})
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
fn drm_description(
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
            output.primary_cache.clear();
            output.last_primary = None;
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
                output.primary_cache.clear();
                output.last_primary = None;
                output.scanout.reset_buffers();
                output.schedule.request_damage();
            }
        }
        Ok(())
    }
}

pub(crate) fn select_device(requested: Option<&Path>, seat: &str) -> Result<PathBuf> {
    if let Some(path) = requested {
        return Ok(path.to_owned());
    }
    primary_gpu(seat)
        .context("query primary GPU")?
        .context("no DRM GPU found for seat")
}

pub(crate) fn session_interrupted(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| match cause.downcast_ref::<DrmError>() {
            Some(DrmError::DeviceInactive) => true,
            Some(DrmError::Access(access)) => {
                access.source.kind() == std::io::ErrorKind::PermissionDenied
            }
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::drm::compositor::{FrameError, RenderFrameError};
    use std::{fs::File, io, os::fd::OwnedFd};

    type TestFrameError = FrameError<io::Error, io::Error, io::Error>;
    type TestRenderError = RenderFrameError<io::Error, io::Error, io::Error, io::Error>;

    fn drm_mode(clock_khz: u32, preferred: bool) -> smithay::reexports::drm::control::Mode {
        smithay::reexports::drm::control::Mode::from(drm_ffi::drm_mode_modeinfo {
            clock: clock_khz,
            hdisplay: 1920,
            vdisplay: 1080,
            htotal: 2200,
            vtotal: 1125,
            type_: if preferred {
                smithay::reexports::drm::control::ModeTypeFlags::PREFERRED.bits()
            } else {
                0
            },
            ..Default::default()
        })
    }

    fn connector_rule(connector: &str, position: [i32; 2]) -> crate::config::schema::OutputRule {
        crate::config::schema::OutputRule {
            identity: crate::config::schema::Identity {
                connector: connector.into(),
                make: None,
                model: None,
                serial: None,
            },
            enabled: true,
            mode: None,
            position,
            scale: crate::config::schema::Scale::ONE,
            transform: crate::config::schema::Transform::Normal,
            overscan: 0,
            vrr: false,
            hdr: false,
            color_profile: None,
        }
    }

    /// A DRM output turned off by the configuration must describe exactly what that plan asked
    /// for (or reconciliation reapplies it on every poll), and a rule turning it on again must
    /// resolve to an enable.
    #[test]
    fn disabled_outputs_report_their_plan_and_enable_again() {
        use crate::outputs::{Class, Plan, Topology, classify, resolve};
        let primary_mode = drm_mode(148_500, true);
        let primary = drm_description(
            "DP-1",
            &crate::outputs::edid::ConnectorInfo::default(),
            &[(describe_drm_mode(&primary_mode), primary_mode)],
            Some(primary_mode),
            Some(98),
            (0, 0),
            None,
            true,
        );
        let modes = [drm_mode(148_500, true), drm_mode(177_400, false)];
        let mut hdmi = DisabledOutput {
            name: "HDMI-A-1".into(),
            info: crate::outputs::edid::ConnectorInfo::default(),
            modes: modes
                .iter()
                .map(|mode| (describe_drm_mode(mode), *mode))
                .collect(),
            mode: Some(modes[0]),
            kept: KeptSettings::default(),
        };
        let mut off = connector_rule("HDMI-A-1", [1920, -518]);
        off.enabled = false;
        off.transform = crate::config::schema::Transform::Rotate90;
        off.mode = Some(describe_drm_mode(&modes[1]).id);
        let mut outputs = crate::config::schema::Outputs {
            rules: vec![connector_rule("DP-1", [0, 0]), off],
            ..Default::default()
        };
        let topology = Topology::new(vec![primary.clone(), hdmi.describe()]);
        let plan = resolve(&outputs, &topology).expect("plan with HDMI-A-1 off");
        let planned = plan.get("HDMI-A-1").expect("HDMI-A-1 planned");
        hdmi.keep(planned, Some(modes[1]));

        let topology = Topology::new(vec![primary, hdmi.describe()]);
        assert_eq!(Plan::current(&topology, Some("DP-1")), plan);

        outputs.rules[1].enabled = true;
        let enabled = resolve(&outputs, &topology).expect("plan with HDMI-A-1 on");
        assert!(enabled.get("HDMI-A-1").is_some_and(|output| output.enabled));
        assert!(
            matches!(classify(&plan, &enabled, &topology), Ok(Class::Confirm)),
            "turning HDMI-A-1 on is a confirmed change"
        );
    }

    fn access_error(kind: io::ErrorKind) -> DrmError {
        // Smithay keeps AccessError's constructor private; /dev/null cannot acquire a DRM master or change a display.
        let fd = OwnedFd::from(File::open("/dev/null").expect("open harmless non-DRM device"));
        let fd = DrmDeviceFd::new(DeviceFd::from(fd));
        let DrmError::Access(mut access) =
            DrmDevice::new(fd, false).expect_err("/dev/null is not DRM")
        else {
            panic!("expected DRM access error");
        };
        access.source = io::Error::from(kind);
        DrmError::Access(access)
    }

    #[test]
    fn session_errors_survive_frame_and_render_contexts() {
        for drm in [
            access_error(io::ErrorKind::PermissionDenied),
            DrmError::DeviceInactive,
        ] {
            let frame = TestFrameError::DrmError(drm);
            let error = anyhow::Error::new(frame).context("queue KMS frame");
            assert!(session_interrupted(&error));
        }
        let render = TestRenderError::PrepareFrame(TestFrameError::DrmError(access_error(
            io::ErrorKind::PermissionDenied,
        )));
        let error = anyhow::Error::new(render).context("render output");
        assert!(session_interrupted(&error));
    }

    #[test]
    fn session_recovery_preserves_unrelated_errors() {
        for kind in [io::ErrorKind::InvalidInput, io::ErrorKind::OutOfMemory] {
            let error = anyhow::Error::new(TestFrameError::DrmError(access_error(kind)))
                .context("queue KMS frame");
            assert!(!session_interrupted(&error));
        }
        let error = anyhow::Error::new(TestFrameError::Allocator(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )))
        .context("render output");
        assert!(!session_interrupted(&error));
    }

    /// Composites into a GBM scanout buffer for every advertised target modifier, then samples
    /// that buffer into an offscreen image, so compute storage writes reach the DMA-BUF memory
    /// that KMS would scan out. Adaptive renderers write on one lane and sample on the other
    /// without CPU waits in between, which leaves their order to implicit DMA-BUF sync.
    #[test]
    #[ignore = "requires a GPU render node with GBM and Vulkan DMA-BUF support"]
    fn compute_composition_writes_every_scanout_modifier() {
        use floaters_vulkan::Composition;
        for (composition, write, sample) in [
            (Composition::Compute, None, None),
            (
                Composition::Adaptive,
                Some(Composition::Compute),
                Some(Composition::Graphics),
            ),
            (
                Composition::Adaptive,
                Some(Composition::Graphics),
                Some(Composition::Compute),
            ),
        ] {
            write_and_sample_scanout_modifiers(composition, write, sample);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one write-then-sample round trip per modifier reads best in sequence"
    )]
    fn write_and_sample_scanout_modifiers(
        composition: floaters_vulkan::Composition,
        write: Option<floaters_vulkan::Composition>,
        sample: Option<floaters_vulkan::Composition>,
    ) {
        use smithay::backend::{
            allocator::{Allocator, dmabuf::AsDmabuf},
            renderer::{Frame, ImportDma, Offscreen, Renderer},
        };
        use smithay::utils::Rectangle;
        let node = std::fs::read_dir("/dev/dri")
            .expect("list DRM nodes")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("renderD"))
            })
            .min()
            .expect("render node");
        let mut renderer = VulkanRenderer::new_with_options(
            &node,
            floaters_vulkan::GpuPriority::Normal,
            composition,
        )
        .unwrap();
        assert_eq!(renderer.composition(), composition);
        let file = File::options().read(true).write(true).open(&node).unwrap();
        let gbm = GbmDevice::new(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)))).unwrap();
        let mut allocator =
            GbmAllocator::new(gbm, GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
        let sampled = renderer.dmabuf_formats();
        let targets: Vec<_> =
            Bind::<smithay::backend::allocator::dmabuf::Dmabuf>::supported_formats(&renderer)
                .unwrap()
                .iter()
                .filter(|format| format.code == Fourcc::Argb8888)
                .copied()
                .collect();
        assert!(!targets.is_empty(), "no storage-capable scanout modifiers");
        let full = Rectangle::from_size((32, 32).into());
        let mut verified = 0;
        for format in targets {
            let buffer = allocator
                .create_buffer(32, 32, Fourcc::Argb8888, &[format.modifier])
                .unwrap();
            let mut dmabuf = buffer.export().unwrap();
            renderer.force_composition(write);
            {
                let mut framebuffer = renderer.bind(&mut dmabuf).unwrap();
                let mut frame = renderer
                    .render(&mut framebuffer, (32, 32).into(), Transform::Normal)
                    .unwrap();
                frame.clear([1.0, 0.0, 0.0, 1.0].into(), &[full]).unwrap();
                frame
                    .draw_solid(
                        Rectangle::from_size((8, 8).into()),
                        &[full],
                        [0.0, 1.0, 0.0, 1.0].into(),
                    )
                    .unwrap();
                let sync = frame.finish().unwrap();
                if write.is_none() {
                    sync.wait().unwrap();
                }
            }
            renderer.reap().unwrap();
            if !sampled.contains(&format) {
                continue;
            }
            renderer.force_composition(sample);
            let texture = renderer.import_dmabuf(&dmabuf, None).unwrap();
            let mut target: floaters_vulkan::OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, (32, 32).into())
                .unwrap();
            {
                let mut framebuffer = renderer.bind(&mut target).unwrap();
                let mut frame = renderer
                    .render(&mut framebuffer, (32, 32).into(), Transform::Normal)
                    .unwrap();
                frame
                    .render_texture_from_to(
                        &texture,
                        Rectangle::from_size((32.0, 32.0).into()),
                        full,
                        &[full],
                        &[],
                        Transform::Normal,
                        1.0,
                    )
                    .unwrap();
                let sync = frame.finish().unwrap();
                if sample.is_none() {
                    sync.wait().unwrap();
                }
            }
            renderer.reap().unwrap();
            let pixels = renderer.readback(&target).unwrap();
            let pixel = |x: usize, y: usize| &pixels[(y * 32 + x) * 4..(y * 32 + x) * 4 + 4];
            assert_eq!(
                pixel(1, 1),
                [0, 255, 0, 255],
                "green quad, {format:?}, {write:?}"
            );
            assert_eq!(
                pixel(20, 20),
                [0, 0, 255, 255],
                "red clear, {format:?}, {write:?}"
            );
            verified += 1;
        }
        assert!(verified > 0, "no scanout modifier could be sampled back");
    }

    fn draw_blurred_test_scene<T>(
        renderer: &mut VulkanRenderer,
        target: &mut T,
        size: (i32, i32),
        blur_on: bool,
        settings: floaters_vulkan::BlurSettings,
    ) -> smithay::backend::renderer::sync::SyncPoint
    where
        VulkanRenderer: Bind<T>,
    {
        use smithay::backend::renderer::{Frame, Renderer};
        use smithay::utils::Rectangle;
        let full = Rectangle::from_size(size.into());
        let mut fb = renderer.bind(target).unwrap();
        let mut frame = renderer
            .render(&mut fb, size.into(), Transform::Normal)
            .unwrap();
        frame.clear([0.1, 0.1, 0.1, 1.0].into(), &[full]).unwrap();
        frame
            .draw_solid(
                Rectangle::new((0, 0).into(), (64, 96).into()),
                &[Rectangle::from_size((64, 96).into())],
                [0.9, 0.2, 0.1, 1.0].into(),
            )
            .unwrap();
        if blur_on {
            frame
                .blur_rounded_backdrop(
                    Rectangle::new((24, 16).into(), (80, 64).into()),
                    10.0,
                    settings,
                )
                .unwrap();
            frame
                .draw_solid(
                    Rectangle::new((24, 16).into(), (80, 64).into()),
                    &[Rectangle::from_size((80, 64).into())],
                    [0.0, 0.0, 0.0, 0.25].into(),
                )
                .unwrap();
        }
        frame.finish().unwrap()
    }

    fn render_node() -> PathBuf {
        std::fs::read_dir("/dev/dri")
            .expect("list DRM nodes")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("renderD"))
            })
            .min()
            .expect("render node")
    }

    #[test]
    #[ignore = "requires a GPU render node with GBM and Vulkan DMA-BUF support"]
    fn backdrop_blur_writes_every_scanout_modifier() {
        use smithay::backend::{
            allocator::{Allocator, dmabuf::AsDmabuf},
            renderer::{Frame, ImportDma, Offscreen, Renderer},
        };
        use smithay::utils::Rectangle;
        let node = render_node();
        let size = (128, 96);
        let full = Rectangle::from_size(size.into());
        let settings = floaters_vulkan::BlurSettings::new(8.0, 3, 1.0, 1.0, [0.0; 3]).unwrap();
        for composition in [
            floaters_vulkan::Composition::Compute,
            floaters_vulkan::Composition::Graphics,
        ] {
            let mut renderer = VulkanRenderer::new_with_options(
                &node,
                floaters_vulkan::GpuPriority::Normal,
                composition,
            )
            .unwrap();
            let file = File::options().read(true).write(true).open(&node).unwrap();
            let gbm =
                GbmDevice::new(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)))).unwrap();
            let mut allocator =
                GbmAllocator::new(gbm, GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
            let sampled = renderer.dmabuf_formats();
            let targets: Vec<_> =
                Bind::<smithay::backend::allocator::dmabuf::Dmabuf>::supported_formats(&renderer)
                    .unwrap()
                    .iter()
                    .filter(|format| format.code == Fourcc::Argb8888)
                    .copied()
                    .collect();
            let mut reference_buf: floaters_vulkan::OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, size.into())
                .unwrap();
            draw_blurred_test_scene(&mut renderer, &mut reference_buf, size, true, settings)
                .wait()
                .unwrap();
            let reference = renderer.readback(&reference_buf).unwrap();
            for format in targets {
                if !sampled.contains(&format) {
                    continue;
                }
                let buffer = allocator
                    .create_buffer(128, 96, Fourcc::Argb8888, &[format.modifier])
                    .unwrap();
                let mut dmabuf = buffer.export().unwrap();
                for step in 0..8 {
                    let sync = draw_blurred_test_scene(
                        &mut renderer,
                        &mut dmabuf,
                        size,
                        step % 2 == 1,
                        settings,
                    );
                    if step == 7 {
                        sync.wait().unwrap();
                    }
                    renderer.reap().unwrap();
                    while !renderer.has_submission_capacity() {
                        std::thread::yield_now();
                        renderer.reap().unwrap();
                    }
                }
                let texture = renderer.import_dmabuf(&dmabuf, None).unwrap();
                let mut out: floaters_vulkan::OffscreenBuffer = renderer
                    .create_buffer(Fourcc::Argb8888, size.into())
                    .unwrap();
                let mut fb = renderer.bind(&mut out).unwrap();
                let mut frame = renderer
                    .render(&mut fb, size.into(), Transform::Normal)
                    .unwrap();
                frame
                    .render_texture_from_to(
                        &texture,
                        Rectangle::from_size((128.0, 96.0).into()),
                        full,
                        &[full],
                        &[],
                        Transform::Normal,
                        1.0,
                    )
                    .unwrap();
                frame.finish().unwrap().wait().unwrap();
                drop(fb);
                assert_eq!(
                    renderer.readback(&out).unwrap(),
                    reference,
                    "{composition:?} modifier {format:?} differed"
                );
            }
        }
    }
}
