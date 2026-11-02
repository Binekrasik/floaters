//! Pixel assertions exercise the driver and checked-in shaders on the reference machine.
use floaters_vulkan::{OffscreenBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{Bind, Frame, ImportMem, Offscreen, Renderer},
    },
    utils::{Rectangle, Transform},
};

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn composed_pixels_match_solid_and_texture_colors() -> Result<(), Box<dyn std::error::Error>> {
    let mut renderer = VulkanRenderer::new_offscreen()?;
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, (32, 32).into())?;
    let texture = renderer.import_memory(
        &[255, 0, 0, 255].repeat(16),
        Fourcc::Argb8888,
        (4, 4).into(),
        false,
    )?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, (32, 32).into(), Transform::Normal)?;
    frame.clear(
        [1.0, 0.0, 0.0, 1.0].into(),
        &[Rectangle::from_size((32, 32).into())],
    )?;
    frame.draw_solid(
        Rectangle::new((0, 0).into(), (8, 8).into()),
        &[Rectangle::from_size((8, 8).into())],
        [0.0, 1.0, 0.0, 1.0].into(),
    )?;
    frame.render_texture_from_to(
        &texture,
        Rectangle::from_size((4.0, 4.0).into()),
        Rectangle::new((8, 0).into(), (8, 8).into()),
        &[Rectangle::from_size((8, 8).into())],
        &[],
        Transform::Normal,
        1.0,
    )?;
    let _sync = frame.finish()?;
    let pixels = renderer.readback(&target)?;
    assert_eq!(
        pixels.get(0..4),
        Some([0, 255, 0, 255].as_slice()),
        "solid green"
    );
    assert_eq!(
        pixels.get(32..36),
        Some([255, 0, 0, 255].as_slice()),
        "sampled blue"
    );
    assert_eq!(
        pixels.get(1280..1284),
        Some([0, 0, 255, 255].as_slice()),
        "clear red"
    );
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn partial_upload_preserves_pixels_and_collects_completed_gpu_timestamps()
-> Result<(), Box<dyn std::error::Error>> {
    let mut renderer = VulkanRenderer::new_offscreen()?;
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, (4, 4).into())?;
    let texture = renderer.import_memory(
        &[255, 0, 0, 255].repeat(16),
        Fourcc::Argb8888,
        (4, 4).into(),
        false,
    )?;
    let draw = |renderer: &mut VulkanRenderer,
                target: &mut OffscreenBuffer|
     -> Result<(), floaters_vulkan::Error> {
        let mut framebuffer = renderer.bind(target)?;
        let mut frame = renderer.render(&mut framebuffer, (4, 4).into(), Transform::Normal)?;
        frame.render_texture_from_to(
            &texture,
            Rectangle::from_size((4.0, 4.0).into()),
            Rectangle::from_size((4, 4).into()),
            &[Rectangle::from_size((4, 4).into())],
            &[],
            Transform::Normal,
            1.0,
        )?;
        let _sync = frame.finish()?;
        Ok(())
    };
    draw(&mut renderer, &mut target)?;
    assert_eq!(&renderer.readback(&target)?[..4], &[255, 0, 0, 255]);
    let mut changed = [0, 0, 255, 255].repeat(16);
    changed[..4].copy_from_slice(&[0, 255, 0, 255]);
    renderer.update_memory(&texture, &changed, Rectangle::from_size((1, 1).into()))?;
    draw(&mut renderer, &mut target)?;
    let pixels = renderer.readback(&target)?;
    assert_eq!(&pixels[..4], &[0, 255, 0, 255]);
    assert_eq!(
        &pixels[4..8],
        &[255, 0, 0, 255],
        "pixels outside upload damage stay blue"
    );
    renderer.reap()?;
    let timings: Vec<_> = renderer.take_timings().collect();
    assert!(!timings.is_empty());
    assert!(
        timings
            .iter()
            .all(|timing| timing.id > 0 && timing.readiness > std::time::Duration::ZERO)
    );
    assert!(
        timings
            .iter()
            .filter_map(|timing| timing.execution)
            .all(|time| time > std::time::Duration::ZERO)
    );
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn window_opacity_blends_solids_and_textures_without_affecting_later_draws()
-> Result<(), Box<dyn std::error::Error>> {
    let mut renderer = VulkanRenderer::new_offscreen()?;
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, (4, 1).into())?;
    let texture = renderer.import_memory(
        &[255, 255, 255, 255],
        Fourcc::Argb8888,
        (1, 1).into(),
        false,
    )?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, (4, 1).into(), Transform::Normal)?;
    frame.clear(
        [0.0, 0.0, 0.0, 1.0].into(),
        &[Rectangle::from_size((4, 1).into())],
    )?;
    let damage = [Rectangle::from_size((1, 1).into())];
    frame.draw_with_opacity(0.5, |frame| {
        frame.draw_solid(
            Rectangle::new((0, 0).into(), (1, 1).into()),
            &damage,
            [1.0, 1.0, 1.0, 1.0].into(),
        )?;
        frame.render_texture_from_to(
            &texture,
            Rectangle::from_size((1.0, 1.0).into()),
            Rectangle::new((1, 0).into(), (1, 1).into()),
            &damage,
            &[],
            Transform::Normal,
            1.0,
        )
    })?;
    frame.draw_solid(
        Rectangle::new((2, 0).into(), (1, 1).into()),
        &damage,
        [1.0, 1.0, 1.0, 1.0].into(),
    )?;
    assert!(frame.draw_with_opacity(f32::NAN, |_| Ok(())).is_err());
    let _sync = frame.finish()?;
    let pixels = renderer.readback(&target)?;
    for offset in [0, 4] {
        for channel in pixels.get(offset..offset + 3).ok_or("missing pixel")? {
            assert!((127..=128).contains(channel));
        }
        assert_eq!(pixels.get(offset + 3), Some(&255));
    }
    assert_eq!(pixels.get(8..12), Some([255, 255, 255, 255].as_slice()));
    Ok(())
}
