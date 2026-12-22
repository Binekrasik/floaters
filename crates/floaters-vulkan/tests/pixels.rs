//! Pixel assertions exercise the driver and checked-in shaders on the reference machine.
use floaters_vulkan::{Composition, OffscreenBuffer, VulkanRenderer};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{Bind, Frame, ImportMem, Offscreen, Renderer},
    },
    utils::{Rectangle, Transform},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Runs `test` with a renderer for each composition queue, including both lanes of an
/// adaptive renderer. The reference machine supports compute and adaptive composition, so
/// a fallback there is a failure rather than a skipped path.
fn each_composition(test: impl Fn(&mut VulkanRenderer) -> TestResult) -> TestResult {
    for (composition, lane) in [
        (Composition::Compute, None),
        (Composition::Graphics, None),
        (Composition::Adaptive, Some(Composition::Compute)),
        (Composition::Adaptive, Some(Composition::Graphics)),
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition)?;
        assert_eq!(renderer.composition(), composition, "composition fallback");
        renderer.force_composition(lane);
        if let Some(lane) = lane {
            assert_eq!(renderer.active_composition(), lane);
        }
        test(&mut renderer).map_err(|error| format!("{composition:?} {lane:?}: {error}"))?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn adaptive_lanes_alternate_frames_without_losing_uploads_or_target_contents() -> TestResult {
    let mut renderer = VulkanRenderer::new_offscreen_with(Composition::Adaptive)?;
    assert_eq!(
        renderer.composition(),
        Composition::Adaptive,
        "composition fallback"
    );
    let size = (64, 64);
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
    let texture =
        renderer.import_memory(&checker(size, 4, 0), Fourcc::Argb8888, size.into(), false)?;
    let lanes = [Composition::Compute, Composition::Graphics];
    for index in 0..48 {
        let lane = lanes[usize::try_from(index % 2)?];
        renderer.force_composition(Some(lane));
        assert_eq!(renderer.active_composition(), lane);
        while !renderer.has_submission_capacity() {
            renderer.reap()?;
        }
        // The upload overwrites a texture the other lane may still be sampling.
        renderer.update_memory(
            &texture,
            &checker(size, 4, index),
            Rectangle::from_size(size.into()),
        )?;
        let damage = [Rectangle::new(((index * 8) % 64, 0).into(), (8, 64).into())];
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
        draw_full(&mut frame, &texture, size, &damage)?;
        let _sync = frame.finish()?;
    }
    // The readback needs a submission slot too.
    while !renderer.has_submission_capacity() {
        renderer.reap()?;
    }
    let pixels = renderer.readback(&target)?;
    for index in 40..48 {
        let expected = checker(size, 4, index);
        let column = (index * 8) % 64;
        for y in 0..size.1 {
            for x in column..column + 8 {
                let at = pixel_index(size, x, y);
                let (actual, wanted) = (&pixels[at..at + 4], &expected[at..at + 4]);
                assert!(
                    actual.iter().zip(wanted).all(|(a, b)| a.abs_diff(*b) <= 1),
                    "frame {index} at ({x}, {y}): {actual:?} != {wanted:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn composed_pixels_match_solid_and_texture_colors() -> TestResult {
    each_composition(composed_pixels)
}
fn composed_pixels(renderer: &mut VulkanRenderer) -> TestResult {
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
fn colors_between_steps_dither_over_both_neighbours() -> TestResult {
    each_composition(dithered_pixels)
}
fn dithered_pixels(renderer: &mut VulkanRenderer) -> TestResult {
    let size = (32, 32);
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
    let white = renderer.import_memory(
        &[255, 255, 255, 255].repeat(16),
        Fourcc::Argb8888,
        (4, 4).into(),
        false,
    )?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
    let full = Rectangle::from_size(size.into());
    frame.clear([0.0, 0.0, 0.0, 1.0].into(), &[full])?;
    // An opaque solid halfway between 100 and 101 on the left, white at half opacity over
    // black, which blends to 127.5, on the right.
    let between = 100.5 / 255.0;
    frame.draw_solid(
        Rectangle::new((0, 0).into(), (16, 32).into()),
        &[Rectangle::from_size((16, 32).into())],
        [between, between, between, 1.0].into(),
    )?;
    frame.render_texture_from_to(
        &white,
        Rectangle::from_size((4.0, 4.0).into()),
        Rectangle::new((16, 0).into(), (16, 32).into()),
        &[Rectangle::from_size((16, 32).into())],
        &[],
        Transform::Normal,
        0.5,
    )?;
    let _sync = frame.finish()?;
    let pixels = renderer.readback(&target)?;
    for (left, low, name) in [(0, 100u8, "solid"), (16, 127, "blend")] {
        let mut counts = [0usize; 2];
        for y in 0..size.1 {
            for x in left..left + 16 {
                let at = pixel_index(size, x, y);
                let value = pixels[at];
                assert!(
                    value == low || value == low + 1,
                    "{name} at ({x}, {y}): {:?}",
                    &pixels[at..at + 4]
                );
                counts[usize::from(value - low)] += 1;
            }
        }
        // Half each, within the noise's slack.
        assert!(
            counts.iter().all(|&count| count > 16 * 32 / 3),
            "{name} pixels per step: {counts:?}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn partial_upload_preserves_pixels_and_collects_completed_gpu_timestamps() -> TestResult {
    each_composition(partial_upload)
}
fn partial_upload(renderer: &mut VulkanRenderer) -> TestResult {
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
    draw(renderer, &mut target)?;
    assert_eq!(&renderer.readback(&target)?[..4], &[255, 0, 0, 255]);
    let mut changed = [0, 0, 255, 255].repeat(16);
    changed[..4].copy_from_slice(&[0, 255, 0, 255]);
    renderer.update_memory(&texture, &changed, Rectangle::from_size((1, 1).into()))?;
    draw(renderer, &mut target)?;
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
fn window_opacity_blends_solids_and_textures_without_affecting_later_draws() -> TestResult {
    each_composition(window_opacity)
}
fn window_opacity(renderer: &mut VulkanRenderer) -> TestResult {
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

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn rounded_clips_cut_opaque_textures_and_solids_at_their_corners() -> TestResult {
    each_composition(rounded_clip)
}
fn rounded_clip(renderer: &mut VulkanRenderer) -> TestResult {
    let size = (40, 30);
    let region = [4, 3, 30, 24];
    let radius = 7.5;
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
    // An opaque format, so the clip alone makes the corners translucent.
    let white = vec![255_u8; 30 * 24 * 4];
    let texture = renderer.import_memory(&white, Fourcc::Xrgb8888, (30, 24).into(), false)?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
    let everything = [Rectangle::from_size(size.into())];
    frame.clear([0.0, 0.0, 1.0, 1.0].into(), &everything)?;
    let clip = Rectangle::new((region[0], region[1]).into(), (region[2], region[3]).into());
    frame.draw_with_rounded_clip(clip, radius, |frame| {
        // A solid under the texture: both are clipped, and the texture must not hide the
        // corners the clip leaves translucent.
        frame.draw_solid(
            clip,
            &[Rectangle::from_size(clip.size)],
            [1.0, 0.0, 0.0, 1.0].into(),
        )?;
        frame.render_texture_from_to(
            &texture,
            Rectangle::from_size((30.0, 24.0).into()),
            clip,
            &[Rectangle::from_size(clip.size)],
            &[Rectangle::from_size(clip.size)],
            Transform::Normal,
            1.0,
        )
    })?;
    assert!(
        frame
            .draw_with_rounded_clip(clip, -1.0, |_| Ok(()))
            .is_err()
    );
    let _sync = frame.finish()?;
    let pixels = renderer.readback(&target)?;
    for y in 0..size.1 {
        for x in 0..size.0 {
            let coverage = rounded_coverage(x, y, region, radius);
            let at = pixel_index(size, x, y);
            let [blue, green, red, alpha] =
                [0, 1, 2, 3].map(|channel| f32::from(pixels[at + channel]));
            // White over the clipped red over blue, by coverage twice.
            let expected_blue = 255.0 * (coverage + (1.0 - coverage) * (1.0 - coverage));
            let expected_green = 255.0 * coverage;
            let expected_red = 255.0 * (coverage + coverage * (1.0 - coverage));
            for (actual, expected, name) in [
                (blue, expected_blue, "blue"),
                (green, expected_green, "green"),
                (red, expected_red, "red"),
            ] {
                if (actual - expected).abs() > 2.0 {
                    return Err(format!(
                        "{name} at ({x}, {y}): {actual} for coverage {coverage}, pixel {:?}",
                        &pixels[at..at + 4]
                    )
                    .into());
                }
            }
            assert_eq!(alpha, 255.0);
        }
    }
    Ok(())
}

/// Draws translucent solids, scaled and rotated textures with both filters, opacity groups,
/// an output transform, and [`occluding_batches`].
fn mixed_scene(renderer: &mut VulkanRenderer) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let size = (97, 61);
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
    let gradient: Vec<u8> = (0..15u8)
        .flat_map(|i| {
            let alpha = 96 + i * 10;
            [alpha / 3, alpha / 2, alpha.saturating_sub(i * 4), alpha]
        })
        .collect();
    let translucent = renderer.import_memory(&gradient, Fourcc::Argb8888, (5, 3).into(), false)?;
    let checker: Vec<u8> = (0..49u8)
        .flat_map(|i| {
            if i % 2 == 0 {
                [250, 40, 10, 0]
            } else {
                [5, 200, 90, 17]
            }
        })
        .collect();
    let opaque = renderer.import_memory(&checker, Fourcc::Xrgb8888, (7, 7).into(), true)?;
    let full = Rectangle::from_size(size.into());
    {
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
        frame.clear([0.1, 0.2, 0.3, 1.0].into(), &[full])?;
        frame.draw_solid(
            Rectangle::new((3, 2).into(), (60, 40).into()),
            &[full],
            [0.2, 0.0, 0.4, 0.5].into(),
        )?;
        frame.render_texture_from_to(
            &translucent,
            Rectangle::new((0.5, 0.25).into(), (3.7, 2.1).into()),
            Rectangle::new((10, 5).into(), (41, 23).into()),
            &[Rectangle::from_size((41, 23).into())],
            &[],
            Transform::_90,
            0.8,
        )?;
        let grid: Vec<_> = (0..300)
            .map(|i| Rectangle::new(((i % 30) * 3, (i / 30) * 4).into(), (3, 2).into()))
            .collect();
        frame.draw_with_opacity(0.5, |frame| {
            frame.render_texture_from_to(
                &opaque,
                Rectangle::from_size((7.0, 7.0).into()),
                Rectangle::new((20, 12).into(), (90, 40).into()),
                &grid,
                &[],
                Transform::Flipped,
                1.0,
            )
        })?;
        let _sync = frame.finish()?;
    }
    // Readback waits for its copy, freeing both submission slots for the second frame.
    renderer.readback(&target)?;
    renderer.upscale_filter(smithay::backend::renderer::TextureFilter::Nearest)?;
    renderer.downscale_filter(smithay::backend::renderer::TextureFilter::Nearest)?;
    {
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Flipped180)?;
        frame.render_texture_from_to(
            &translucent,
            Rectangle::from_size((5.0, 3.0).into()),
            Rectangle::new((40, 20).into(), (50, 33).into()),
            &[
                Rectangle::new((0, 0).into(), (25, 33).into()),
                Rectangle::new((30, 5).into(), (20, 20).into()),
            ],
            &[],
            Transform::_270,
            1.0,
        )?;
        let _sync = frame.finish()?;
    }
    renderer.readback(&target)?;
    occluding_batches(renderer, &mut target, &opaque)?;
    Ok(renderer.readback(&target)?)
}

/// Draws more distinct textures than one compute batch samples, then opaque layers and a
/// clear that cover whole tiles drawn by the first batch, edge tiles included.
fn occluding_batches(
    renderer: &mut VulkanRenderer,
    target: &mut OffscreenBuffer,
    opaque: &floaters_vulkan::VulkanTexture,
) -> TestResult {
    let size = (97, 61);
    let swatches = (0..260u32)
        .map(|i| {
            let alpha = u8::try_from(160 + i % 90)?;
            let channel = |step: u32| u8::try_from(i * step % u32::from(alpha));
            let pixel = [channel(7)?, channel(13)?, channel(29)?, alpha];
            Ok(renderer.import_memory(&pixel, Fourcc::Argb8888, (1, 1).into(), false)?)
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let opaque_argb = renderer.import_memory(
        &[30, 60, 90, 255, 200, 10, 70, 255].repeat(2),
        Fourcc::Argb8888,
        (2, 2).into(),
        false,
    )?;
    {
        let mut framebuffer = renderer.bind(target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
        // The first dispatch samples 256 swatches; the rest and everything below follow.
        for (i, swatch) in (0..).zip(&swatches) {
            frame.render_texture_from_to(
                swatch,
                Rectangle::from_size((1.0, 1.0).into()),
                Rectangle::new(((i % 24) * 4, (i / 24) * 4).into(), (4, 4).into()),
                &[Rectangle::from_size((4, 4).into())],
                &[],
                Transform::Normal,
                1.0,
            )?;
        }
        frame.draw_solid(
            Rectangle::new((16, 16).into(), (32, 16).into()),
            &[Rectangle::from_size((32, 16).into())],
            [0.9, 0.5, 0.1, 1.0].into(),
        )?;
        frame.render_texture_from_to(
            opaque,
            Rectangle::from_size((7.0, 7.0).into()),
            Rectangle::new((48, 0).into(), (49, 16).into()),
            &[Rectangle::from_size((49, 16).into())],
            &[],
            Transform::Normal,
            1.0,
        )?;
        let dst = Rectangle::new((0, 32).into(), (32, 29).into());
        frame.render_texture_from_to(
            &opaque_argb,
            Rectangle::from_size((2.0, 2.0).into()),
            dst,
            &[Rectangle::from_size(dst.size)],
            &[Rectangle::from_size(dst.size)],
            Transform::Normal,
            1.0,
        )?;
        frame.clear(
            [0.4, 0.0, 0.2, 0.5].into(),
            &[Rectangle::new((64, 32).into(), (33, 29).into())],
        )?;
        frame.draw_solid(
            Rectangle::new((8, 8).into(), (82, 42).into()),
            &[Rectangle::from_size((82, 42).into())],
            [0.0, 0.15, 0.3, 0.3].into(),
        )?;
        let _sync = frame.finish()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn compute_composition_matches_the_graphics_pipeline() -> TestResult {
    let mut outputs = Vec::new();
    for composition in [Composition::Compute, Composition::Graphics] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition)?;
        assert_eq!(renderer.composition(), composition, "composition fallback");
        outputs.push(mixed_scene(&mut renderer)?);
    }
    let (compute, graphics) = (&outputs[0], &outputs[1]);
    assert_eq!(compute.len(), graphics.len());
    let mismatches: Vec<_> = compute
        .as_chunks::<4>()
        .0
        .iter()
        .zip(graphics.as_chunks::<4>().0)
        .enumerate()
        .filter(|(_, (a, b))| a.iter().zip(*b).any(|(x, y)| x.abs_diff(*y) > 1))
        .map(|(index, (a, b))| (index % 97, index / 97, *a, *b))
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} pixels differ by more than one step, first: {:?}",
        mismatches.len(),
        mismatches.iter().take(8).collect::<Vec<_>>()
    );
    assert!(
        compute
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..] != compute[..4]),
        "the scene draws more than the clear color"
    );
    Ok(())
}

/// Backdrop filter parameters as the tests describe them to [`reference_blur`].
#[derive(Clone, Copy)]
struct Filter {
    size: f32,
    passes: u32,
    saturation: f32,
    contrast: f32,
    bias: [f32; 3],
}
impl Filter {
    fn new(size: f32, passes: u32) -> Self {
        Self {
            size,
            passes,
            saturation: 1.0,
            contrast: 1.0,
            bias: [0.0; 3],
        }
    }
    fn settings(&self) -> Result<floaters_vulkan::BlurSettings, floaters_vulkan::Error> {
        floaters_vulkan::BlurSettings::new(
            self.size,
            self.passes,
            self.saturation,
            self.contrast,
            self.bias,
        )
    }
}

/// An opaque two-color checkerboard of `cell`-pixel squares in `Argb8888` byte order.
fn checker(size: (i32, i32), cell: i32, phase: i32) -> Vec<u8> {
    let mut pixels = Vec::new();
    for y in 0..size.1 {
        for x in 0..size.0 {
            pixels.extend_from_slice(if (x / cell + y / cell + phase) % 2 == 0 {
                &[20, 70, 230, 255]
            } else {
                &[220, 160, 30, 255]
            });
        }
    }
    pixels
}

/// Draws `texture`, the size of the frame, 1:1 over the frame inside `damage`.
fn draw_full(
    frame: &mut floaters_vulkan::VulkanFrame<'_, '_>,
    texture: &floaters_vulkan::VulkanTexture,
    size: (i32, i32),
    damage: &[Rectangle<i32, smithay::utils::Physical>],
) -> Result<(), floaters_vulkan::Error> {
    frame.render_texture_from_to(
        texture,
        Rectangle::from_size(texture_size(size)),
        Rectangle::from_size(size.into()),
        damage,
        &[],
        Transform::Normal,
        1.0,
    )
}

fn pixel_index(size: (i32, i32), x: i32, y: i32) -> usize {
    usize::try_from((y * size.0 + x) * 4).expect("bounded pixel index")
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn backdrop_blur_matches_reference_and_preserves_foreground() -> TestResult {
    each_composition(|renderer| {
        let size = (40, 28);
        let full = Rectangle::from_size(size.into());
        let region = Rectangle::new((9, 4).into(), (22, 20).into());
        let filter = Filter {
            saturation: 0.6,
            contrast: 1.2,
            bias: [0.12, -0.04, 0.08],
            ..Filter::new(4.0, 2)
        };
        let corner = Filter::new(2.0, 1);
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        for iteration in 0..4 {
            let input = checker(size, 3, iteration);
            let texture = renderer.import_memory(&input, Fourcc::Argb8888, size.into(), false)?;
            let mut framebuffer = renderer.bind(&mut target)?;
            let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
            frame.clear([0.0, 0.0, 0.0, 1.0].into(), &[full])?;
            draw_full(&mut frame, &texture, size, &[full])?;
            frame.blur_backdrop(region, filter.settings()?)?;
            let foreground = Rectangle::new((19, 12).into(), (2, 2).into());
            frame.draw_solid(
                foreground,
                &[Rectangle::from_size(foreground.size)],
                [0.0, 1.0, 0.0, 1.0].into(),
            )?;
            // Clipped by the frame's top-left corner, as is its sample area.
            frame.blur_backdrop(
                Rectangle::new((-3, -2).into(), (8, 8).into()),
                corner.settings()?,
            )?;
            let _sync = frame.finish()?;
            let actual = renderer.readback(&target)?;
            let mut expected = input.clone();
            reference_blur(&mut expected, size, [9, 4, 22, 20], &filter);
            for y in 12..14 {
                for x in 19..21 {
                    let i = pixel_index(size, x, y);
                    expected[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
                }
            }
            reference_blur(&mut expected, size, [-3, -2, 8, 8], &corner);
            for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    actual.abs_diff(*expected) <= 2,
                    "frame {iteration}, byte {index}: got {actual}, expected {expected}"
                );
            }
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn backdrop_blur_in_place_keeps_pixels_outside_the_region() -> TestResult {
    let tinted = Filter {
        saturation: 1.3,
        contrast: 0.9,
        bias: [0.02, 0.0, -0.03],
        ..Filter::new(8.0, 3)
    };
    // The default strength downsamples by two, the stronger filter by four.
    for (filter, reach) in [(tinted, 24), (Filter::new(16.0, 2), 41)] {
        each_composition(|renderer| in_place(renderer, &filter, reach))?;
    }
    Ok(())
}
/// Repaints only the sample area of a bottom-edge region over an older frame and blurs it.
fn in_place(renderer: &mut VulkanRenderer, filter: &Filter, reach: i32) -> TestResult {
    let size = (160, 112);
    let full = Rectangle::from_size(size.into());
    assert_eq!(i32::try_from(filter.settings()?.reach())?, reach);
    // Along the bottom edge, like a taskbar, so the sample area is clipped there.
    let region = Rectangle::new((50, 80).into(), (60, 32).into());
    let sample = Rectangle::new(
        (region.loc.x - reach, region.loc.y - reach).into(),
        (region.size.w + 2 * reach, region.size.h + 2 * reach).into(),
    )
    .intersection(full)
    .ok_or("sample area inside the frame")?;
    assert!(sample.loc.x > 0 && sample.loc.y > 0 && sample.loc.x + sample.size.w < size.0);
    let previous: Vec<u8> = [250, 250, 250, 255].repeat(160 * 112);
    let current = checker(size, 2, 0);
    let previous_texture =
        renderer.import_memory(&previous, Fourcc::Argb8888, size.into(), false)?;
    let current_texture = renderer.import_memory(&current, Fourcc::Argb8888, size.into(), false)?;
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
    draw_full(&mut frame, &previous_texture, size, &[full])?;
    // Both frames and the readback each need a submission slot; the renderer has two.
    frame.finish()?.wait()?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
    draw_full(&mut frame, &current_texture, size, &[sample])?;
    frame.blur_backdrop(region, filter.settings()?)?;
    frame.finish()?.wait()?;
    let actual = renderer.readback(&target)?;
    // The reference blurs the new content everywhere, so reading any old pixel beyond
    // the sample area would show up as a mismatch.
    let mut blurred = current.clone();
    reference_blur(
        &mut blurred,
        size,
        [region.loc.x, region.loc.y, region.size.w, region.size.h],
        filter,
    );
    for y in 0..size.1 {
        for x in 0..size.0 {
            let i = pixel_index(size, x, y);
            let (expected, tolerance, what) = if region.contains((x, y)) {
                (&blurred, 2, "blurred")
            } else if sample.contains((x, y)) {
                (&current, 0, "redrawn")
            } else {
                (&previous, 0, "undamaged")
            };
            for channel in i..i + 4 {
                assert!(
                    actual[channel].abs_diff(expected[channel]) <= tolerance,
                    "size {} {what} pixel ({x}, {y}) channel {}: got {}, expected {}",
                    filter.size,
                    channel - i,
                    actual[channel],
                    expected[channel]
                );
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn backdrop_blur_does_not_depend_on_the_region_position() -> TestResult {
    each_composition(|renderer| {
        let size = (96, 64);
        let full = Rectangle::from_size(size.into());
        let input = checker(size, 3, 0);
        let texture = renderer.import_memory(&input, Fourcc::Argb8888, size.into(), false)?;
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        for filter in [Filter::new(8.0, 3), Filter::new(16.0, 2)] {
            let mut frames = Vec::new();
            for offset in 0..5 {
                let mut framebuffer = renderer.bind(&mut target)?;
                let mut frame =
                    renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
                draw_full(&mut frame, &texture, size, &[full])?;
                frame.blur_backdrop(
                    Rectangle::new((30 + offset, 20 + offset / 2).into(), (31, 27).into()),
                    filter.settings()?,
                )?;
                let _sync = frame.finish()?;
                frames.push(renderer.readback(&target)?);
            }
            let overlap: Rectangle<i32, smithay::utils::Physical> =
                Rectangle::new((34, 22).into(), (27, 25).into());
            for frame in &frames[1..] {
                for y in overlap.loc.y..overlap.loc.y + overlap.size.h {
                    for x in overlap.loc.x..overlap.loc.x + overlap.size.w {
                        let i = pixel_index(size, x, y);
                        assert_eq!(
                            frame[i..i + 4],
                            frames[0][i..i + 4],
                            "size {} pixel ({x}, {y})",
                            filter.size
                        );
                    }
                }
            }
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn rounded_backdrop_blur_keeps_the_scene_outside_its_corners() -> TestResult {
    each_composition(|renderer| {
        let size = (40, 28);
        let full = Rectangle::from_size(size.into());
        let region = [6, 4, 28, 20];
        let radius = 8.0;
        let filter = Filter::new(4.0, 2);
        let settings = filter.settings()?;
        let input = checker(size, 2, 0);
        let texture = renderer.import_memory(&input, Fourcc::Argb8888, size.into(), false)?;
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
        frame.clear([0.0, 0.0, 0.0, 1.0].into(), &[full])?;
        draw_full(&mut frame, &texture, size, &[full])?;
        assert!(matches!(
            frame.blur_rounded_backdrop(full, -1.0, settings),
            Err(floaters_vulkan::Error::Invalid(_))
        ));
        frame.blur_rounded_backdrop(
            Rectangle::new((region[0], region[1]).into(), (region[2], region[3]).into()),
            radius,
            settings,
        )?;
        let _sync = frame.finish()?;
        let actual = renderer.readback(&target)?;
        let mut blurred = input.clone();
        reference_blur(&mut blurred, size, region, &filter);
        let mut partial = 0;
        for y in 0..size.1 {
            for x in 0..size.0 {
                let coverage = rounded_coverage(x, y, region, radius);
                if coverage > 0.0 && coverage < 1.0 {
                    partial += 1;
                }
                let i = pixel_index(size, x, y);
                for channel in i..i + 3 {
                    let expected = f32::from(input[channel])
                        + (f32::from(blurred[channel]) - f32::from(input[channel])) * coverage;
                    assert!(
                        (f32::from(actual[channel]) - expected).abs() <= 3.0,
                        "pixel ({x}, {y}) channel {}: got {}, expected {expected}",
                        channel - i,
                        actual[channel]
                    );
                }
            }
        }
        assert!(partial > 0, "the corners are antialiased");
        let corner = pixel_index(size, region[0], region[1]);
        assert_eq!(actual[corner..corner + 4], input[corner..corner + 4]);
        Ok(())
    })
}

/// The shaders' coverage of pixel (`x`, `y`) by `region` `[x, y, w, h]` with rounded corners.
fn rounded_coverage(x: i32, y: i32, region: [i32; 4], radius: f32) -> f32 {
    let [rx, ry, rw, rh] = region.map(|value| f32::from(i16::try_from(value).expect("small")));
    let point = [
        f32::from(i16::try_from(x).expect("small")) + 0.5,
        f32::from(i16::try_from(y).expect("small")) + 0.5,
    ];
    let half = [rw / 2.0, rh / 2.0];
    let r = radius.min(half[0]).min(half[1]);
    let q = [
        (point[0] - rx - half[0]).abs() - half[0] + r,
        (point[1] - ry - half[1]).abs() - half[1] + r,
    ];
    let distance = q[0].max(0.0).hypot(q[1].max(0.0)) + q[0].max(q[1]).min(0.0) - r;
    (0.5 - distance).clamp(0.0, 1.0)
}

fn texture_size(size: (i32, i32)) -> smithay::utils::Size<f64, smithay::utils::Buffer> {
    (f64::from(size.0), f64::from(size.1)).into()
}

/// Exact small-integer conversion for reference arithmetic.
fn float(value: i32) -> f32 {
    f32::from(i16::try_from(value).expect("small reference value"))
}

/// The filter the renderer documents for [`floaters_vulkan::BlurSettings::reach`]:
/// downsampling factor, Gaussian taps per side, and the Gaussian's standard deviation.
fn plan(filter: &Filter) -> (i32, i32, f32) {
    let sigma = filter.size / 2.0 * float(i32::try_from(filter.passes).expect("small")).sqrt();
    let factor = [16, 8, 4, 2]
        .into_iter()
        .find(|factor| sigma >= float(2 * factor))
        .unwrap_or(1);
    let f = float(factor);
    let deviation = (sigma * sigma - (f * f - 1.0) / 4.0).sqrt() / f;
    let radius = (1..=12)
        .find(|radius| float(*radius) >= 3.0 * deviation)
        .expect("radius within the shader limit");
    (factor, radius, deviation)
}

/// The reference's downsampled sample area: `size` texels, the first at grid position
/// `origin` in units of the downsampling factor.
struct Grid {
    values: Vec<[f32; 3]>,
    origin: [i32; 2],
    size: [i32; 2],
}
impl Grid {
    fn index(&self, x: i32, y: i32) -> usize {
        usize::try_from(y * self.size[0] + x).expect("grid index")
    }
    fn at(&self, x: i32, y: i32) -> [f32; 3] {
        self.values[self.index(x, y)]
    }
    /// The pixels of `area` `[x0, y0, x1, y1)`, halved `log2(factor)` times. Each level
    /// averages 2x2 blocks aligned to the frame, clamping to the previous level's extent.
    fn downsample(pixels: &[u8], size: (i32, i32), area: [i32; 4], factor: i32) -> Self {
        let mut grid = Self {
            values: Vec::new(),
            origin: [area[0], area[1]],
            size: [area[2] - area[0], area[3] - area[1]],
        };
        for y in area[1]..area[3] {
            for x in area[0]..area[2] {
                let p = pixel_index(size, x, y);
                grid.values.push(
                    [pixels[p + 2], pixels[p + 1], pixels[p]].map(|byte| f32::from(byte) / 255.0),
                );
            }
        }
        let mut level = 1;
        while level < factor {
            grid = grid.halve();
            level *= 2;
        }
        grid
    }
    fn halve(&self) -> Self {
        let end = [self.origin[0] + self.size[0], self.origin[1] + self.size[1]];
        let origin = [self.origin[0] / 2, self.origin[1] / 2];
        let mut next = Self {
            values: Vec::new(),
            origin,
            size: [(end[0] + 1) / 2 - origin[0], (end[1] + 1) / 2 - origin[1]],
        };
        for j in 0..next.size[1] {
            for i in 0..next.size[0] {
                let mut sum = [0.0; 3];
                for y in 0..2 {
                    let sy = ((origin[1] + j) * 2 + y).clamp(self.origin[1], end[1] - 1);
                    for x in 0..2 {
                        let sx = ((origin[0] + i) * 2 + x).clamp(self.origin[0], end[0] - 1);
                        let value = self.at(sx - self.origin[0], sy - self.origin[1]);
                        for (total, channel) in sum.iter_mut().zip(value) {
                            *total += channel;
                        }
                    }
                }
                next.values.push(sum.map(|total| total / 4.0));
            }
        }
        next
    }
    /// Horizontal, then vertical, Gaussian taps clamped to the grid, as `blur_gauss.comp`.
    fn gaussian(&mut self, radius: i32, deviation: f32) {
        let falloff = 1.0 / (2.0 * deviation * deviation);
        let weight = |k: i32| (-float(k * k) * falloff).exp();
        let scale = 1.0 / (1.0 + 2.0 * (1..=radius).map(weight).sum::<f32>());
        let last = [self.size[0] - 1, self.size[1] - 1];
        for axis in [[1, 0], [0, 1]] {
            let mut next = Vec::with_capacity(self.values.len());
            for j in 0..self.size[1] {
                for i in 0..self.size[0] {
                    let mut sum = self.at(i, j);
                    for k in 1..=radius {
                        let tap = |sign: i32| {
                            self.at(
                                (i + sign * k * axis[0]).clamp(0, last[0]),
                                (j + sign * k * axis[1]).clamp(0, last[1]),
                            )
                        };
                        let (before, after) = (tap(-1), tap(1));
                        for channel in 0..3 {
                            sum[channel] += (before[channel] + after[channel]) * weight(k);
                        }
                    }
                    next.push(sum.map(|value| value * scale));
                }
            }
            self.values = next;
        }
    }
}

/// Replaces `region` `[x, y, w, h]` of `pixels` (`Argb8888`, `size`) with the blur the
/// renderer computes there: box downsampling by the plan's factor on a grid aligned to
/// the frame, clamped to the sample area; a horizontal and a vertical Gaussian clamped to
/// the downsampled grid; a bilinear upsample; then saturation, contrast and bias.
fn reference_blur(pixels: &mut [u8], size: (i32, i32), region: [i32; 4], filter: &Filter) {
    let (factor, radius, deviation) = plan(filter);
    let reach = if factor == 1 {
        radius
    } else {
        (2 * radius + 3) * factor / 2 - 1
    };
    let settings = filter.settings().expect("valid reference filter");
    assert_eq!(Ok(reach), i32::try_from(settings.reach()));
    let region = [
        region[0].max(0),
        region[1].max(0),
        (region[0] + region[2]).min(size.0),
        (region[1] + region[3]).min(size.1),
    ];
    let area = [
        (region[0] - reach).max(0),
        (region[1] - reach).max(0),
        (region[2] + reach).min(size.0),
        (region[3] + reach).min(size.1),
    ];
    let mut low = Grid::downsample(pixels, size, area, factor);
    low.gaussian(radius, deviation);
    let (origin, low_size) = (low.origin, low.size);
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|c| a[c] * (1.0 - t) + b[c] * t);
    for y in region[1]..region[3] {
        for x in region[0]..region[2] {
            let position = [
                (float(x) + 0.5) / float(factor) - 0.5 - float(origin[0]),
                (float(y) + 0.5) / float(factor) - 0.5 - float(origin[1]),
            ];
            #[expect(
                clippy::cast_possible_truncation,
                reason = "small floored reference coordinates"
            )]
            let first = position.map(|value| value.floor() as i32);
            let t = [position[0] - float(first[0]), position[1] - float(first[1])];
            let at = |dx: i32, dy: i32| {
                low.at(
                    (first[0] + dx).clamp(0, low_size[0] - 1),
                    (first[1] + dy).clamp(0, low_size[1] - 1),
                )
            };
            let top = mix(at(0, 0), at(1, 0), t[0]);
            let bottom = mix(at(0, 1), at(1, 1), t[0]);
            let mut color = mix(top, bottom, t[1]);
            let luminance = color[0] * 0.2126 + color[1] * 0.7152 + color[2] * 0.0722;
            for (channel, bias) in color.iter_mut().zip(filter.bias) {
                *channel = ((luminance + (*channel - luminance) * filter.saturation - 0.5)
                    * filter.contrast
                    + 0.5
                    + bias)
                    .clamp(0.0, 1.0);
            }
            let i = pixel_index(size, x, y);
            for (out, channel) in pixels[i..i + 3].iter_mut().zip(color.into_iter().rev()) {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "reference result is clamped to a color byte"
                )]
                {
                    *out = (channel * 255.0).round() as u8;
                }
            }
            pixels[i + 3] = 255;
        }
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn maximum_blur_region_and_pass_budget_fits_descriptor_pool() -> TestResult {
    each_composition(|renderer| {
        let size = (96, 64);
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        let full = Rectangle::from_size(size.into());
        let settings = floaters_vulkan::BlurSettings::new(32.0, 8, 1.0, 1.0, [0.0; 3])?;
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
        frame.clear([1.0, 0.0, 0.0, 1.0].into(), &[full])?;
        for _ in 0..64 {
            frame.blur_backdrop(full, settings)?;
        }
        assert!(matches!(
            frame.blur_backdrop(full, settings),
            Err(floaters_vulkan::Error::CommandCapacity)
        ));
        let _sync = frame.finish()?;
        assert!(
            renderer
                .readback(&target)?
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel
                    .iter()
                    .zip([0, 0, 255, 255])
                    .all(|(a, b)| a.abs_diff(b) <= 1))
        );
        Ok(())
    })
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn inline_pixel_probe_reads_rendered_color_without_extra_submit() -> TestResult {
    each_composition(|renderer| {
        let size = (64, 64);
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        let full = Rectangle::from_size(size.into());
        renderer.set_pixel_probe(Some((12, 20)));
        let sync = {
            let mut framebuffer = renderer.bind(&mut target)?;
            let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
            frame.clear(
                [
                    f32::from(0x28u8) / 255.0,
                    f32::from(0xb8u8) / 255.0,
                    f32::from(0xe8u8) / 255.0,
                    1.0,
                ]
                .into(),
                &[full],
            )?;
            frame.finish()?
        };
        let id = renderer.submission_id();
        sync.wait()?;
        renderer.reap()?;
        renderer.set_pixel_probe(None);
        let samples: Vec<_> = renderer.take_pixel_samples().collect();
        assert_eq!(samples, vec![(id, 0x0028_b8e8)]);
        Ok(())
    })
}

/// Renders a checkerboard, then the backdrop of `region` with `blur`, into a target of `size`
/// under `transform`, and reads it back.
fn backdrop_frame(
    renderer: &mut VulkanRenderer,
    size: (i32, i32),
    transform: Transform,
    blur: impl FnOnce(&mut floaters_vulkan::VulkanFrame<'_, '_>) -> Result<(), floaters_vulkan::Error>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let frame_size = transform.transform_size(smithay::utils::Size::from(size));
    let scene = (frame_size.w, frame_size.h);
    let input = checker(scene, 2, 0);
    let texture = renderer.import_memory(&input, Fourcc::Argb8888, scene.into(), false)?;
    let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
    let mut framebuffer = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut framebuffer, size.into(), transform)?;
    let full = Rectangle::from_size(frame_size);
    frame.clear([0.0, 0.0, 0.0, 1.0].into(), &[full])?;
    draw_full(&mut frame, &texture, scene, &[full])?;
    blur(&mut frame)?;
    let _sync = frame.finish()?;
    Ok(renderer.readback(&target)?)
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn captured_backdrops_draw_like_the_in_place_blur() -> TestResult {
    each_composition(|renderer| {
        let settings = Filter::new(4.0, 2).settings()?;
        for transform in [Transform::Normal, Transform::_90] {
            let size = (40, 28);
            let frame_size = transform.transform_size(smithay::utils::Size::from(size));
            let region =
                Rectangle::new((5, 3).into(), (frame_size.w - 12, frame_size.h - 9).into());
            let radius = 6.0;
            let full = [Rectangle::from_size(frame_size)];
            let expected = backdrop_frame(renderer, size, transform, |frame| {
                frame.blur_rounded_backdrop(region, radius, settings)
            })?;
            let cache = floaters_vulkan::BackdropCache::default();
            assert!(!cache.is_filled());
            // Drawn in the frame that captures it.
            let same_frame = backdrop_frame(renderer, size, transform, |frame| {
                frame.capture_backdrop(region, radius, settings, &cache)?;
                frame.draw_backdrop_cache(&cache, region, 1.0, &full)
            })?;
            assert!(cache.is_filled());
            // Drawn by a later frame without filtering.
            let later = backdrop_frame(renderer, size, transform, |frame| {
                frame.draw_backdrop_cache(&cache, region, 1.0, &full)
            })?;
            for (name, actual) in [("same frame", &same_frame), ("later frame", &later)] {
                for (index, (got, want)) in actual.iter().zip(&expected).enumerate() {
                    assert!(
                        got.abs_diff(*want) <= 2,
                        "{transform:?} {name}: byte {index} is {got}, expected {want}"
                    );
                }
            }
            // A transparent cache draw leaves the scene alone.
            let scene = backdrop_frame(renderer, size, transform, |_| Ok(()))?;
            let hidden = backdrop_frame(renderer, size, transform, |frame| {
                frame.draw_backdrop_cache(&cache, region, 0.0, &full)
            })?;
            assert_eq!(hidden, scene, "{transform:?}");
            assert_ne!(expected, scene, "{transform:?}: the blur changes the scene");
        }
        Ok(())
    })
}
