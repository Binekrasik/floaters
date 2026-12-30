use floaters_core::{Placement, Rect};
use smithay::{
    backend::{
        drm::compositor::FrameFlags,
        renderer::element::{Kind, solid::SolidColorBuffer, texture::TextureBuffer},
    },
    utils::Rectangle,
};
use std::time::Duration;
mod backdrop_damage;
mod backdrop_pixels;
mod decorations;
mod edges;

use super::{
    elements::{crop_element, cursor_elements},
    present::output_frame_flags,
    *,
};
use crate::{
    animation::{MotionElement, VisualRect},
    outputs::layout::ScenePlacement,
};
use backdrop_damage::{rect, solid};
use floaters_vulkan::OffscreenBuffer;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Frame, Offscreen, Renderer,
            element::{Element, RenderElement},
        },
    },
    utils::Transform,
};
use std::rc::Rc;

fn cropped_quadrants(renderer: &mut VulkanRenderer, bounds: Rect) -> SceneElement {
    let mut pixels = Vec::new();
    for y in 0..8 {
        for x in 0..8 {
            pixels.extend_from_slice(match (x < 4, y < 4) {
                (true, true) => &[0, 0, 255, 255],
                (false, true) => &[0, 255, 0, 255],
                (true, false) => &[255, 0, 0, 255],
                (false, false) => &[255, 255, 255, 255],
            });
        }
    }
    let texture = TextureBuffer::from_memory(
        renderer,
        &pixels,
        Fourcc::Argb8888,
        (8, 8),
        false,
        1,
        Transform::Normal,
        None,
    )
    .unwrap();
    let element = TextureRenderElement::from_texture_buffer(
        (f64::from(bounds.x()), f64::from(bounds.y())),
        &texture,
        None,
        None,
        None,
        Kind::Unspecified,
    );
    crop_element(Rc::new(element.into()), bounds).unwrap()
}

fn draw_elements(renderer: &mut VulkanRenderer, elements: &[MotionElement], scale: f64) -> Vec<u8> {
    let mut target: OffscreenBuffer = renderer
        .create_buffer(Fourcc::Argb8888, (64, 64).into())
        .unwrap();
    let mut framebuffer = renderer.bind(&mut target).unwrap();
    let mut frame = renderer
        .render(&mut framebuffer, (64, 64).into(), Transform::Normal)
        .unwrap();
    frame
        .clear(
            [0.0, 0.0, 0.0, 1.0].into(),
            &[Rectangle::from_size((64, 64).into())],
        )
        .unwrap();
    for element in elements.iter().rev() {
        let geometry = element.geometry(scale.into());
        element
            .draw(
                &mut frame,
                element.src(),
                geometry,
                &[Rectangle::from_size(geometry.size)],
                &[],
            )
            .unwrap();
    }
    let _sync = frame.finish().unwrap();
    drop(framebuffer);
    renderer.readback(&target).unwrap()
}

fn pixel(pixels: &[u8], x: i32, y: i32) -> &[u8] {
    let offset = (usize::try_from(y).unwrap() * 64 + usize::try_from(x).unwrap()) * 4;
    &pixels[offset..offset + 4]
}

#[test]
fn only_an_opaque_element_over_the_whole_output_hides_what_is_behind_it() {
    use smithay::backend::renderer::element::{Kind, solid::SolidColorBuffer};
    let opaque = SolidColorBuffer::new((100, 50), [0.2, 0.2, 0.2, 1.0]);
    let translucent = SolidColorBuffer::new((100, 50), [0.1, 0.1, 0.1, 0.5]);
    let output = rect(0, 0, 100, 50);
    let hides = |buffer, location| {
        compose::hides_everything_in(&solid(buffer, location, Kind::Unspecified), output)
    };
    assert!(hides(&opaque, (0, 0)));
    assert!(!hides(&translucent, (0, 0)));
    assert!(!hides(&opaque, (1, 0)));
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn windows_filling_their_output_have_no_border() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let bounds = Rect::new(0, 0, 40, 48).unwrap();
    let mut decoration = Decoration::new();
    for (placement, bordered) in [
        (Placement::Floating, true),
        (Placement::Maximized, false),
        (Placement::Fullscreen, false),
    ] {
        let elements = decoration.elements(&mut renderer, "", bounds, true, placement, None, false);
        let borders = elements
            .iter()
            .filter(|element| matches!(element, SceneElement::Outline(_)))
            .count();
        assert_eq!(borders, usize::from(bordered), "{placement:?}");
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn cropped_maximize_snapshot_can_shrink_and_fade_when_interrupted() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let bounds = Rect::new(13, 23, 5, 6).unwrap();
    let cropped = Rc::new(cropped_quadrants(&mut renderer, bounds));
    let element = MotionElement::new(
        cropped,
        bounds,
        VisualRect {
            x: 2.0,
            y: 3.0,
            w: 2.5,
            h: 3.0,
            opacity: 0.5,
        },
        (0, 0),
    );
    let pixels = draw_elements(&mut renderer, &[element], 1.0);
    let red = pixel(&pixels, 2, 3);
    assert_eq!(red[0], 0);
    assert_eq!(red[1], 0);
    assert!((127..=128).contains(&red[2]));
    assert_eq!(red[3], 255);
    assert_eq!(pixel(&pixels, 5, 3), [0, 0, 0, 255]);
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn cursor_resampling_after_a_long_render_uses_latest_output_coordinates() -> Result<()> {
    use smithay::input::pointer::{CursorIcon, CursorImageStatus};
    let mut renderer = VulkanRenderer::new_offscreen()?;
    let mut theme = crate::cursor::ThemedCursor::default();
    let image = CursorImageStatus::Named(CursorIcon::Default);
    let origin = (1920, 0);
    let initial = (2000.0, 100.0).into();
    let (before, _) = cursor_elements(
        &mut renderer,
        &image,
        &mut theme,
        initial,
        crate::outputs::layout::ScenePlacement::unscaled(origin),
    )?;
    let mut schedule = crate::frame::scheduling::Schedule::default();
    schedule.set_cursor_plane(true);
    schedule.request();
    schedule.render_started(std::time::Duration::ZERO);
    // A render that blocks the output's capacity for many refreshes lets cursor-only flips run.
    schedule.wait_for_capacity();
    let mut clock = Duration::from_millis(17);
    for _ in 1..=8 {
        schedule.request_cursor_damage();
        let now = schedule.deadline(clock).expect("cursor deadline");
        assert!(schedule.cursor_due(now));
        schedule.cursor_submitted();
        schedule.flip_started(now, false);
        clock = now + Duration::from_millis(1);
        schedule.completed(Some(clock), None);
        assert!(!schedule.desktop_due(clock));
    }
    let latest = (2260.0, 250.0).into();
    let (at_submission, _) = cursor_elements(
        &mut renderer,
        &image,
        &mut theme,
        latest,
        crate::outputs::layout::ScenePlacement::unscaled(origin),
    )?;
    assert_eq!(before.len(), 1);
    assert_eq!(at_submission.len(), 1);
    assert_eq!(before[0].id(), at_submission[0].id());
    assert_eq!(
        before[0].current_commit(),
        at_submission[0].current_commit()
    );
    let delta = at_submission[0].location(1.0.into()) - before[0].location(1.0.into());
    assert_eq!(delta, (260, 150).into());
    let (on_first_output, _) = cursor_elements(
        &mut renderer,
        &image,
        &mut theme,
        latest,
        crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
    )?;
    assert_eq!(
        on_first_output[0].location(1.0.into()) - at_submission[0].location(1.0.into()),
        (1920, 0).into()
    );
    let (hidden, guards) = cursor_elements(
        &mut renderer,
        &CursorImageStatus::Hidden,
        &mut theme,
        latest,
        crate::outputs::layout::ScenePlacement::unscaled(origin),
    )?;
    assert!(hidden.is_empty());
    assert!(guards.is_empty());
    Ok(())
}

use blur::{BackdropKey, BackdropMode, Backdrops};
use smithay::backend::renderer::damage::OutputDamageTracker;

#[test]
fn partial_damage_check_requires_the_whole_area() {
    let size = (10, 6).into();
    assert!(blur::covers(size, &[rect(0, 0, 10, 6)]));
    assert!(blur::covers(size, &[rect(-2, -2, 20, 20)]));
    assert!(blur::covers(size, &[rect(0, 0, 10, 3), rect(0, 3, 10, 3)]));
    assert!(!blur::covers(size, &[rect(0, 0, 10, 3)]));
    assert!(!blur::covers(size, &[]));
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn uncovering_occluded_elements_does_not_corrupt_or_re_submit_backdrops() {
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mode = BackdropMode::of(&renderer);
        let size = (320, 200);
        let output = rect(0, 0, size.0, size.1);
        let mut target: OffscreenBuffer = renderer
            .create_buffer(Fourcc::Argb8888, size.into())
            .unwrap();
        let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
        let mut backdrops = Backdrops::default();

        let taskbar = SolidColorBuffer::new((320, 24), [0.1, 0.1, 0.1, 0.35]);
        // Overlaps left portion of both taskbar sample area and taskbar region.
        let left_window = SolidColorBuffer::new((100, 200), [0.9, 0.1, 0.1, 1.0]);
        let cover = SolidColorBuffer::new((40, 40), [0.1, 0.9, 0.1, 1.0]);
        let hidden = SolidColorBuffer::new((40, 40), [0.1, 0.1, 0.9, 1.0]);
        let blur = floaters_vulkan::BlurSettings::new(8.0, 3, 1.0, 1.0, [0.4, 0.0, 0.0]).unwrap();

        for step in 0..2 {
            let mut elements: Vec<SceneElement> = Vec::new();
            elements.push(solid(&taskbar, (0, 176), Kind::Unspecified));
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        rect(0, 176, 320, 24),
                        0.0,
                        blur,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            elements.push(solid(
                &cover,
                if step == 0 { (200, 10) } else { (250, 10) },
                Kind::Unspecified,
            ));
            elements.push(solid(&hidden, (200, 10), Kind::Unspecified));
            elements.push(solid(&left_window, (0, 0), Kind::Unspecified));

            let elements = backdrops.finish(elements, mode, Some(output));
            let before_sub = renderer.submission_id();
            let mut fb = renderer.bind(&mut target).unwrap();
            let result = tracker
                .render_output(
                    &mut renderer,
                    &mut fb,
                    usize::from(step > 0),
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .unwrap();
            drop(result);
            drop(fb);
            assert_eq!(
                renderer.submission_id(),
                before_sub + 1,
                "{composition:?} step {step}: occlusion-aware z avoids partial-damage retry"
            );
            let actual = renderer.readback(&target).unwrap();
            let mut ref_buf: OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, size.into())
                .unwrap();
            let mut fb = renderer.bind(&mut ref_buf).unwrap();
            OutputDamageTracker::new(size, 1.0, Transform::Normal)
                .render_output(&mut renderer, &mut fb, 0, &elements, [0.0, 0.0, 0.0, 1.0])
                .unwrap();
            drop(fb);
            assert!(
                actual == renderer.readback(&ref_buf).unwrap(),
                "{composition:?} step {step}: blurred pixels differ from full repaint"
            );
        }
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn previews_fill_their_slot_on_scaled_outputs() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let white = SolidColorBuffer::new((20, 20), [1.0, 1.0, 1.0, 1.0]);
    // The 24x24 slot at (8, 8) covers 12..48 physical pixels at 1.5 and 10..38 at 1.2.
    for (units, expected) in [(180_u16, rect(12, 12, 36, 36)), (144, rect(10, 10, 28, 28))] {
        let window = Rc::new(solid(&white, (0, 0), Kind::Unspecified));
        let source = Rect::new(0, 0, 20, 20).unwrap();
        let slot = Rect::new(8, 8, 24, 24).unwrap();
        let motion = MotionElement::new(window, source, slot.into(), (0, 0));
        let preview =
            crate::overlays::switcher::thumbnail::RoundedPreview::new(motion, rect(8, 8, 24, 24))
                .unwrap();
        let placement = ScenePlacement {
            origin: (0, 0),
            scale: crate::config::schema::Scale::from_units(units).unwrap(),
            offset: (0, 0),
        };
        let elements = scaled::wrap(vec![preview.into()], placement);
        let mut target: OffscreenBuffer = renderer
            .create_buffer(Fourcc::Argb8888, (64, 64).into())
            .unwrap();
        let mut framebuffer = renderer.bind(&mut target).unwrap();
        let mut frame = renderer
            .render(&mut framebuffer, (64, 64).into(), Transform::Normal)
            .unwrap();
        frame
            .clear([0.0; 4].into(), &[Rectangle::from_size((64, 64).into())])
            .unwrap();
        let geometry = elements[0].geometry(1.0.into());
        assert_eq!(geometry, expected, "scale {units}");
        elements[0]
            .draw(
                &mut frame,
                elements[0].src(),
                geometry,
                &[Rectangle::from_size(geometry.size)],
                &[],
            )
            .unwrap();
        let _sync = frame.finish().unwrap();
        drop(framebuffer);
        let pixels = renderer.readback(&target).unwrap();
        let (left, top) = (geometry.loc.x, geometry.loc.y);
        let (right, bottom) = (left + geometry.size.w - 1, top + geometry.size.h - 1);
        let (middle_x, middle_y) = (i32::midpoint(left, right), i32::midpoint(top, bottom));
        for (x, y) in [
            (middle_x, top + 1),
            (left + 1, middle_y),
            (right - 1, middle_y),
            (middle_x, bottom - 1),
            (middle_x, middle_y),
        ] {
            assert_eq!(
                pixel(&pixels, x, y),
                [255; 4],
                "inside at ({x}, {y}), scale {units}"
            );
        }
        for (x, y) in [
            (left - 1, middle_y),
            (right + 1, middle_y),
            (middle_x, bottom + 1),
        ] {
            assert_eq!(
                pixel(&pixels, x, y)[3],
                0,
                "outside at ({x}, {y}), scale {units}"
            );
        }
        for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
            assert!(
                pixel(&pixels, x, y)[3] < 128,
                "rounded corner at ({x}, {y}), scale {units}"
            );
        }
    }
}

#[test]
fn drag_icon_disables_cursor_plane_scanout_while_normal_frames_keep_it() {
    use crate::config::schema::Transform as OutputTransform;

    let normal = output_frame_flags(false, false, OutputTransform::Normal, true);
    assert!(normal.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
    assert!(normal.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));

    let with_drag_icon = output_frame_flags(false, true, OutputTransform::Normal, true);
    assert!(!with_drag_icon.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
    assert!(with_drag_icon.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));

    let plane_disabled = output_frame_flags(true, false, OutputTransform::Normal, true);
    assert!(!plane_disabled.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));

    let rotated = output_frame_flags(false, false, OutputTransform::Rotate90, true);
    assert_eq!(rotated, FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
}

#[test]
fn an_output_without_overlay_planes_still_scans_out_fullscreen_windows_and_the_cursor() {
    let transform = crate::config::schema::Transform::Normal;
    let with = output_frame_flags(false, false, transform, true);
    let without = output_frame_flags(false, false, transform, false);
    assert!(with.contains(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT));
    assert_eq!(with - without, FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT);
}

/// A window on an overlay plane stays there while the pointer moves. When a moved cursor counted
/// as a change of the planes, each frame drawn during a flip took the window off again.
#[test]
fn moving_the_cursor_leaves_the_other_planes_alone() {
    use smithay::{
        backend::{
            allocator::{Format, Modifier},
            drm::compositor::PlaneProperties,
        },
        utils::{Point, Rectangle, Size},
    };
    let cursor = PlaneProperties {
        src: Rectangle::from_size(Size::from((64.0, 64.0))),
        dst: Rectangle::new(Point::from((100, 200)), Size::from((64, 64))),
        transform: Transform::Normal,
        alpha: 1.0,
        format: Format {
            code: Fourcc::Argb8888,
            modifier: Modifier::Linear,
        },
    };
    let mut moved = cursor;
    moved.dst.loc.x += 7;
    assert!(cursor.needs_no_test_after(&cursor, false));
    assert!(moved.needs_no_test_after(&cursor, true));
    assert!(!moved.needs_no_test_after(&cursor, false), "a window moved");

    let mut resized = moved;
    resized.dst.size.w = 128;
    let mut reformatted = moved;
    reformatted.format.code = Fourcc::Xrgb8888;
    let mut retiled = moved;
    retiled.format.modifier = Modifier::Invalid;
    for changed in [resized, reformatted, retiled] {
        assert!(!changed.needs_no_test_after(&cursor, true), "{changed:?}");
    }
}

/// A rotated output shows its cursor plane unrotated, so the plane's image and position must
/// together look like the cursor the GPU would draw.
#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn cursor_plane_matches_the_composited_cursor_on_rotated_outputs() {
    use smithay::backend::{
        drm::compositor::{CursorPixels, copy_cursor_image, cursor_plane_location},
        renderer::damage::OutputDamageTracker,
    };
    const MODE: (i32, i32) = (48, 32);
    const PLANE: (i32, i32) = (16, 16);
    const CURSOR: (i32, i32) = (5, 7);
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let pixels: Vec<u8> = (0..CURSOR.0 * CURSOR.1)
        .flat_map(|index| {
            let index = u8::try_from(index).unwrap();
            [index * 7, 255 - index * 5, index + 40, 255]
        })
        .collect();
    let texture = TextureBuffer::from_memory(
        &mut renderer,
        &pixels,
        Fourcc::Argb8888,
        CURSOR,
        false,
        1,
        Transform::Normal,
        None,
    )
    .unwrap();
    for transform in [
        Transform::Normal,
        Transform::_90,
        Transform::_180,
        Transform::_270,
    ] {
        // Also where the image, though not the whole plane, is on the output.
        for location in [(9, 4), (0, 0), (20, 22)] {
            let element: SceneElement = TextureRenderElement::from_texture_buffer(
                (f64::from(location.0), f64::from(location.1)),
                &texture,
                None,
                None,
                None,
                Kind::Cursor,
            )
            .into();
            let mut target: OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, MODE.into())
                .unwrap();
            let mut framebuffer = renderer.bind(&mut target).unwrap();
            OutputDamageTracker::new(MODE, 1.0, transform)
                .render_output(
                    &mut renderer,
                    &mut framebuffer,
                    0,
                    &[element],
                    [0.0, 0.0, 0.0, 0.0],
                )
                .unwrap();
            drop(framebuffer);
            let composited = renderer.readback(&target).unwrap();

            let render = transform.invert();
            let mut plane = vec![0xff; usize::try_from(PLANE.0 * PLANE.1 * 4).unwrap()];
            let image = CursorPixels {
                pixels: &pixels,
                stride: CURSOR.0 * 4,
                size: CURSOR.into(),
            };
            let stride = u32::try_from(PLANE.0 * 4).unwrap();
            assert!(copy_cursor_image(
                image,
                &mut plane,
                stride,
                PLANE.into(),
                render
            ));
            let output = render.transform_size(MODE.into());
            let origin = cursor_plane_location(location.into(), output, PLANE.into(), render);
            let texel = |buffer: &[u8], width: i32, x: i32, y: i32| -> [u8; 4] {
                let offset = usize::try_from((y * width + x) * 4).unwrap();
                buffer[offset..offset + 4].try_into().unwrap()
            };
            for (x, y) in (0..MODE.1).flat_map(|y| (0..MODE.0).map(move |x| (x, y))) {
                let (column, row) = (x - origin.x, y - origin.y);
                let shown = if (0..PLANE.0).contains(&column) && (0..PLANE.1).contains(&row) {
                    texel(&plane, PLANE.0, column, row)
                } else {
                    [0; 4]
                };
                assert_eq!(
                    shown,
                    texel(&composited, MODE.0, x, y),
                    "{transform:?}, cursor at {location:?}, pixel ({x}, {y})"
                );
            }
        }
    }
}
