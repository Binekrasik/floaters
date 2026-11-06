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

/// Runs `test` with a renderer for each composition queue. The reference machine supports
/// compute composition, so a fallback there is a failure rather than a skipped path.
fn each_composition(test: impl Fn(&mut VulkanRenderer) -> TestResult) -> TestResult {
    for composition in [Composition::Compute, Composition::Graphics] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition)?;
        assert_eq!(renderer.composition(), composition, "composition fallback");
        test(&mut renderer).map_err(|error| format!("{composition:?}: {error}"))?;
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

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn backdrop_blur_matches_separable_reference_and_preserves_foreground() -> TestResult {
    each_composition(|renderer| {
        let size = (40, 28);
        let full = Rectangle::from_size(size.into());
        let region = Rectangle::new((9, 4).into(), (22, 20).into());
        let settings = floaters_vulkan::BlurSettings::new(4.0, 2, 0.6, 1.2, [0.12, -0.04, 0.08])?;
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        for iteration in 0..4 {
            let mut input = Vec::new();
            for y in 0..size.1 {
                for x in 0..size.0 {
                    input.extend_from_slice(if (x / 3 + y / 3 + iteration) % 2 == 0 {
                        &[20, 70, 230, 255]
                    } else {
                        &[220, 160, 30, 255]
                    });
                }
            }
            let texture = renderer.import_memory(&input, Fourcc::Argb8888, size.into(), false)?;
            let mut framebuffer = renderer.bind(&mut target)?;
            let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
            frame.clear([0.0, 0.0, 0.0, 1.0].into(), &[full])?;
            frame.render_texture_from_to(
                &texture,
                Rectangle::from_size(texture_size(size)),
                full,
                &[full],
                &[],
                Transform::Normal,
                1.0,
            )?;
            frame.blur_backdrop(region, settings)?;
            let foreground = Rectangle::new((19, 12).into(), (2, 2).into());
            frame.draw_solid(
                foreground,
                &[Rectangle::from_size(foreground.size)],
                [0.0, 1.0, 0.0, 1.0].into(),
            )?;
            frame.blur_backdrop(
                Rectangle::new((-3, -2).into(), (8, 8).into()),
                floaters_vulkan::BlurSettings::new(2.0, 1, 1.0, 1.0, [0.0; 3])?,
            )?;
            let _sync = frame.finish()?;
            let actual = renderer.readback(&target)?;
            let mut expected = input.clone();
            reference_blur(
                &mut expected,
                size,
                [9, 4, 22, 20],
                2,
                2,
                [0.6, 1.2],
                [0.12, -0.04, 0.08],
            );
            for y in 12..14 {
                for x in 19..21 {
                    let i = usize::try_from((y * size.0 + x) * 4)?;
                    expected[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
                }
            }
            reference_blur(
                &mut expected,
                size,
                [0, 0, 5, 6],
                1,
                1,
                [1.0, 1.0],
                [0.0; 3],
            );
            for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    actual.abs_diff(*expected) <= 3,
                    "frame {iteration}, byte {index}: got {actual}, expected {expected}"
                );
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
        let settings = floaters_vulkan::BlurSettings::new(4.0, 2, 1.0, 1.0, [0.0; 3])?;
        let mut input = Vec::new();
        for y in 0..size.1 {
            for x in 0..size.0 {
                input.extend_from_slice(if (x / 2 + y / 2) % 2 == 0 {
                    &[20, 70, 230, 255]
                } else {
                    &[220, 160, 30, 255]
                });
            }
        }
        let texture = renderer.import_memory(&input, Fourcc::Argb8888, size.into(), false)?;
        let mut target: OffscreenBuffer = renderer.create_buffer(Fourcc::Argb8888, size.into())?;
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, size.into(), Transform::Normal)?;
        frame.clear([0.0, 0.0, 0.0, 1.0].into(), &[full])?;
        frame.render_texture_from_to(
            &texture,
            Rectangle::from_size(texture_size(size)),
            full,
            &[full],
            &[],
            Transform::Normal,
            1.0,
        )?;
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
        reference_blur(
            &mut blurred,
            size,
            [0, 0, size.0, size.1],
            2,
            2,
            [1.0, 1.0],
            [0.0; 3],
        );
        let mut partial = 0;
        for y in 0..size.1 {
            for x in 0..size.0 {
                let coverage = rounded_coverage(x, y, region, radius);
                if coverage > 0.0 && coverage < 1.0 {
                    partial += 1;
                }
                let i = usize::try_from((y * size.0 + x) * 4)?;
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
        let corner = usize::try_from((region[1] * size.0 + region[0]) * 4)?;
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

fn reference_blur(
    pixels: &mut [u8],
    size: (i32, i32),
    region: [i32; 4],
    step: i32,
    passes: u32,
    adjustment: [f32; 2],
    bias: [f32; 3],
) {
    let mut source = pixels.to_vec();
    for pass in 0..passes {
        for axis in 0..2 {
            let mut next = source.clone();
            for y in 0..size.1 {
                for x in 0..size.0 {
                    let mut rgb = [0.0; 3];
                    for (offset, weight) in
                        [(-2, 0.0625), (-1, 0.25), (0, 0.375), (1, 0.25), (2, 0.0625)]
                    {
                        let sx =
                            (x + if axis == 0 { offset * step } else { 0 }).clamp(0, size.0 - 1);
                        let sy =
                            (y + if axis == 1 { offset * step } else { 0 }).clamp(0, size.1 - 1);
                        let i = usize::try_from((sy * size.0 + sx) * 4)
                            .expect("bounded reference pixel index");
                        for (channel, byte) in
                            rgb.iter_mut()
                                .zip([source[i + 2], source[i + 1], source[i]])
                        {
                            *channel += f32::from(byte) / 255.0 * weight;
                        }
                    }
                    if pass + 1 == passes && axis == 1 {
                        let luminance = rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722;
                        for (channel, bias) in rgb.iter_mut().zip(bias) {
                            *channel = ((luminance + (*channel - luminance) * adjustment[0] - 0.5)
                                * adjustment[1]
                                + 0.5
                                + bias)
                                .clamp(0.0, 1.0);
                        }
                    }
                    let i = usize::try_from((y * size.0 + x) * 4)
                        .expect("bounded reference pixel index");
                    for (out, channel) in next[i..i + 3].iter_mut().zip(rgb.into_iter().rev()) {
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "reference result is clamped to a color byte"
                        )]
                        {
                            *out = (channel * 255.0).round() as u8;
                        }
                    }
                }
            }
            source = next;
        }
    }
    for y in region[1]..region[1] + region[3] {
        for x in region[0]..region[0] + region[2] {
            let i = usize::try_from((y * size.0 + x) * 4).expect("bounded reference pixel index");
            pixels[i..i + 4].copy_from_slice(&source[i..i + 4]);
        }
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn maximum_blur_region_and_pass_budget_fits_descriptor_pool() -> TestResult {
    each_composition(|renderer| {
        let mut target: OffscreenBuffer =
            renderer.create_buffer(Fourcc::Argb8888, (8, 8).into())?;
        let full = Rectangle::from_size((8, 8).into());
        let settings = floaters_vulkan::BlurSettings::new(32.0, 8, 1.0, 1.0, [0.0; 3])?;
        let mut framebuffer = renderer.bind(&mut target)?;
        let mut frame = renderer.render(&mut framebuffer, (8, 8).into(), Transform::Normal)?;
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
                .all(|pixel| *pixel == [0, 0, 255, 255])
        );
        Ok(())
    })
}
