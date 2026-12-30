//! Native seat, DRM device and per-connector GBM swapchains.
//! The event loop owns all handles. Rendering never waits for vblank on the input path.
mod outputs;
#[cfg(test)]
mod tests;

use crate::{
    frame::scheduling::Schedule,
    outputs::{OutputDescription, modes::ModeSelection},
    state::State,
};
use anyhow::{Context, Result, bail};
use floaters_core::{OutputId, Rect};
use floaters_vulkan::VulkanRenderer;
pub(crate) use outputs::connector_name;
use outputs::{KeptSettings, drm_description};
use smithay::{
    backend::{
        allocator::{
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmNode, NodeType,
            compositor::DrmCompositor, exporter::gbm::GbmFramebufferExporter,
        },
        renderer::ImportDma,
        session::{Session, libseat::LibSeatSession},
        udev::primary_gpu,
    },
    desktop::utils::OutputPresentationFeedback,
    output::Output,
    reexports::{calloop::LoopHandle, rustix::fs::OFlags, wayland_server::backend::GlobalId},
    utils::DeviceFd,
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
    pub(crate) timing: crate::frame::latency::FrameTiming,
    pub(crate) hardware_cursor: bool,
    pub(crate) allow_tearing: bool,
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
    pub(crate) latency: crate::frame::latency::Diagnostics,
    pub(crate) timing: Option<crate::frame::latency::FrameTiming>,
    pub(crate) cursor_only: bool,
    /// Whether the currently pending flip was submitted with `DRM_MODE_PAGE_FLIP_ASYNC`.
    pub(crate) tearing_flip: bool,
    pub(crate) cursor_plane_disabled: bool,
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
    /// Plane tests that waited for a moment without pending flips.
    pub(crate) plane_tests: crate::scene::plane_tests::PlaneTests,
    /// Optional effects suspended while composition is slow.
    pub(crate) effects: crate::scene::effects::Effects,
    /// Presented desktop frames for the performance overlay.
    pub(crate) perf: crate::overlays::performance::History,
    /// Presented frames that showed the display confirmation card.
    pub(crate) card_frames: u64,
    /// Whether the presented desktop frame shows the locked session.
    pub(crate) shows_lock: bool,
    /// The next commit performs a modeset; its duration is logged.
    pub(crate) modeset_pending: bool,
    /// A KMS commit just waited in the kernel for another output.
    pub(crate) kms_stalled: bool,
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
/// The exporter that turns buffers into KMS framebuffers. It takes client buffers only when they
/// carry `render_node`, which [`import_client_buffer`] gives them; any other client buffer is
/// composited without KMS being asked.
fn framebuffer_exporter(
    gbm: &GbmDevice<DrmDeviceFd>,
    render_node: DrmNode,
) -> GbmFramebufferExporter<DrmDeviceFd> {
    GbmFramebufferExporter::new(gbm.clone(), Some(render_node))
}

/// Imports a client's DMA-BUF for composition and marks it as readable by the GPU of
/// `render_node`, so [`framebuffer_exporter`] considers it for direct scanout. Returns whether the
/// renderer accepted it.
fn import_client_buffer(
    renderer: &mut VulkanRenderer,
    render_node: DrmNode,
    dmabuf: &Dmabuf,
) -> bool {
    let imported = renderer.import_dmabuf(dmabuf, None).is_ok();
    if imported {
        dmabuf.set_node(render_node);
    }
    imported
}

pub(crate) struct NativeBackend {
    pub(crate) renderer: VulkanRenderer,
    /// Render node of the GPU that both composites and scans out.
    render_node: DrmNode,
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
            render_node,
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
    /// Imports a client's DMA-BUF; see [`import_client_buffer`].
    pub(crate) fn import_client_buffer(&mut self, dmabuf: &Dmabuf) -> bool {
        import_client_buffer(&mut self.renderer, self.render_node, dmabuf)
    }
    pub(crate) fn areas(&self) -> impl Iterator<Item = (OutputId, Rect)> + '_ {
        self.outputs
            .iter()
            .filter_map(|output| Some((output.id, output.mapping()?.area)))
    }
}

fn drm_mode_timing(mode: &smithay::reexports::drm::control::Mode) -> serde_json::Value {
    serde_json::json!({"clock_khz":mode.clock(),"size":mode.size(),"hsync":mode.hsync(),"vsync":mode.vsync(),"hskew":mode.hskew(),"vscan":mode.vscan(),"flags":mode.flags().bits()})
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
