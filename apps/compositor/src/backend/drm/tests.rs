use super::*;
use crate::backend::drm::outputs::describe_drm_mode;
use smithay::{
    backend::{
        allocator::{Fourcc, gbm::GbmBufferFlags},
        drm::compositor::{FrameError, RenderFrameError},
        renderer::Bind,
    },
    utils::Transform,
};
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
    let DrmError::Access(mut access) = DrmDevice::new(fd, false).expect_err("/dev/null is not DRM")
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
    use smithay::{
        backend::{
            allocator::{Allocator, dmabuf::AsDmabuf},
            renderer::{Frame, ImportDma, Offscreen, Renderer},
        },
        utils::Rectangle,
    };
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
    let mut renderer =
        VulkanRenderer::new_with_options(&node, floaters_vulkan::GpuPriority::Normal, composition)
            .unwrap();
    assert_eq!(renderer.composition(), composition);
    let file = File::options().read(true).write(true).open(&node).unwrap();
    let gbm = GbmDevice::new(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)))).unwrap();
    let mut allocator = GbmAllocator::new(gbm, GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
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

/// A client's buffer reaches KMS only if the import marks it with the node the exporter expects.
/// When the two disagree nothing fails: every fullscreen window is silently composited.
///
/// Creating a framebuffer needs neither DRM master nor a modeset, so the display is untouched.
#[test]
#[ignore = "requires a GPU with a primary and a render node"]
fn imported_client_buffers_become_kms_framebuffers() {
    use smithay::{
        backend::{
            allocator::{
                Allocator, Buffer,
                dmabuf::{AsDmabuf, DmabufFlags},
            },
            drm::exporter::{ExportBuffer, ExportFramebuffer},
        },
        reexports::wayland_server::{Display, protocol::wl_buffer::WlBuffer},
    };
    let node = (0..64)
        .filter_map(|minor| DrmNode::from_path(format!("/dev/dri/card{minor}")).ok())
        .find(DrmNode::has_render)
        .expect("GPU with a primary and a render node");
    let render_node = node.node_with_type(NodeType::Render).unwrap().unwrap();
    let mut renderer = VulkanRenderer::new(&render_node.dev_path().unwrap()).unwrap();
    let open = |node: DrmNode| {
        let path = node.dev_path().unwrap();
        let file = File::options().read(true).write(true).open(path).unwrap();
        DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)))
    };
    let modifiers: Vec<_> = renderer
        .dmabuf_formats()
        .iter()
        .filter(|format| format.code == Fourcc::Xrgb8888)
        .map(|format| format.modifier)
        .collect();
    let allocated = GbmAllocator::new(
        GbmDevice::new(open(render_node)).unwrap(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    )
    .create_buffer(256, 256, Fourcc::Xrgb8888, &modifiers)
    .unwrap()
    .export()
    .unwrap();
    // The protocol passes planes and a modifier, but not the GPU they came from.
    let mut received = Dmabuf::builder(
        allocated.size(),
        allocated.format().code,
        allocated.format().modifier,
        DmabufFlags::empty(),
    );
    for (index, ((plane, offset), stride)) in allocated
        .handles()
        .zip(allocated.offsets())
        .zip(allocated.strides())
        .enumerate()
    {
        let plane = plane.try_clone_to_owned().unwrap();
        assert!(received.add_plane(plane, u32::try_from(index).unwrap(), offset, stride));
    }
    let received = received.build().unwrap();

    let display = Display::<State>::new().unwrap();
    let (server, _client) = std::os::unix::net::UnixStream::pair().unwrap();
    let client = display
        .handle()
        .insert_client(server, crate::state::client_data())
        .unwrap();
    let buffer = client
        .create_resource::<WlBuffer, Dmabuf, State>(&display.handle(), 1, received.clone())
        .unwrap();

    let kms = open(node);
    let exporter = framebuffer_exporter(&GbmDevice::new(kms.clone()).unwrap(), render_node);
    assert!(
        !exporter.can_add_framebuffer(&ExportBuffer::Wayland(&buffer)),
        "a buffer the renderer hasn't accepted must stay off the planes"
    );
    assert!(import_client_buffer(&mut renderer, render_node, &received));
    assert!(exporter.can_add_framebuffer(&ExportBuffer::Wayland(&buffer)));
    let framebuffer = exporter
        .add_framebuffer(&kms, ExportBuffer::Wayland(&buffer), true)
        .unwrap();
    assert!(framebuffer.is_some());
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
    use smithay::{
        backend::renderer::{Frame, Renderer},
        utils::Rectangle,
    };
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
    use smithay::{
        backend::{
            allocator::{Allocator, dmabuf::AsDmabuf},
            renderer::{Frame, ImportDma, Offscreen, Renderer},
        },
        utils::Rectangle,
    };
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
