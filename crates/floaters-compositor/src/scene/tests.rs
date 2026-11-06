use super::*;
use crate::animations::{MotionElement, VisualRect};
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
fn floating_shadow_stays_centered_on_window_bounds() {
    let mut decoration = Decoration::new(None);
    for rect in [
        Rect::new(100, 120, 800, 632).unwrap(),
        Rect::new(-40, -20, 640, 452).unwrap(),
    ] {
        for focused in [false, true] {
            let shadow = decoration
                .shadow_elements(rect, focused)
                .iter()
                .map(|element| element.geometry(1.0.into()))
                .reduce(Rectangle::merge)
                .unwrap();
            assert_eq!(
                rect.x() - shadow.loc.x,
                shadow.loc.x + shadow.size.w - rect.x() - i32::try_from(rect.width()).unwrap(),
            );
            assert_eq!(
                rect.y() - shadow.loc.y,
                shadow.loc.y + shadow.size.h - rect.y() - i32::try_from(rect.height()).unwrap(),
            );
        }
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn floating_shadow_pixels_fade_outward_without_gaps() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let bounds = Rect::new(22, 20, 20, 24).unwrap();
    let background = SolidColorBuffer::new((64, 64), [1.0; 4]);
    let mut decoration = Decoration::new(None);
    for focused in [false, true] {
        let mut elements: Vec<_> = decoration
            .shadow_elements(bounds, focused)
            .into_iter()
            .map(|element| MotionElement::new(Rc::new(element), bounds, bounds.into(), (0, 0)))
            .collect();
        elements.push(MotionElement::new(
            Rc::new(
                SolidColorRenderElement::from_buffer(
                    &background,
                    (0, 0),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into(),
            ),
            bounds,
            bounds.into(),
            (0, 0),
        ));
        let pixels = draw_elements(&mut renderer, &elements, 1.0);
        let mut previous = 0;
        for distance in 2..=20 {
            let top = pixel(&pixels, 32, 20 - distance);
            let bottom = pixel(&pixels, 32, 43 + distance);
            let left = pixel(&pixels, 22 - distance, 32);
            let right = pixel(&pixels, 41 + distance, 32);
            assert_eq!(top, bottom, "vertical shadow alignment at {distance}");
            assert_eq!(left, right, "horizontal shadow alignment at {distance}");
            assert_eq!(top, left, "shadow strength on each edge at {distance}");
            if distance == 2 {
                assert!(top[0] < 255, "the shadow must meet the window border");
            }
            assert!(top[0] >= previous, "the shadow must fade outward");
            previous = top[0];
        }
        assert_eq!(previous, 255, "the shadow must fade into the background");
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn opaque_motion_culling_preserves_pixels_and_fades() {
    use smithay::backend::renderer::damage::OutputDamageTracker;
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let source = Rect::new(4, 6, 20, 24).unwrap();
    let bounds = Rect::new(0, 0, 64, 64).unwrap();
    let foreground = SolidColorBuffer::new((20, 24), [0.0, 1.0, 0.0, 1.0]);
    let background = SolidColorBuffer::new((64, 64), [1.0, 0.0, 0.0, 1.0]);
    let foreground = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
        &foreground,
        (4, 6),
        1.0,
        1.0,
        Kind::Unspecified,
    )));
    let background = Rc::new(SceneElement::from(SolidColorRenderElement::from_buffer(
        &background,
        (0, 0),
        1.0,
        1.0,
        Kind::Unspecified,
    )));
    for scale in [1.0, 1.25, 2.0] {
        for opacity in [0.5, 1.0] {
            let elements = [
                MotionElement::new(
                    Rc::clone(&foreground),
                    source,
                    VisualRect {
                        x: 7.25,
                        y: -2.5,
                        w: 32.5,
                        h: 35.25,
                        opacity,
                    },
                    (3, 5),
                ),
                MotionElement::new(Rc::clone(&background), bounds, bounds.into(), (0, 0)),
            ];
            let expected = draw_elements(&mut renderer, &elements, scale);
            let mut target: OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, (64, 64).into())
                .unwrap();
            let mut framebuffer = renderer.bind(&mut target).unwrap();
            let mut tracker = OutputDamageTracker::new((64, 64), scale, Transform::Normal);
            tracker
                .render_output(
                    &mut renderer,
                    &mut framebuffer,
                    0,
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .unwrap();
            drop(framebuffer);
            assert_eq!(renderer.readback(&target).unwrap(), expected);
        }
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn fading_decorations_leave_the_client_background_transparent() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let bounds = Rect::new(8, 6, 40, 48).unwrap();
    let content = SolidColorBuffer::new((20, 16), [0.0, 1.0, 0.0, 1.0]);
    let mut decoration = Decoration::new(None);
    for focused in [false, true] {
        for opacity in [0.25, 0.5, 1.0] {
            let mut elements = vec![
                SolidColorRenderElement::from_buffer(
                    &content,
                    (8, 38),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into(),
            ];
            elements.extend(decoration.elements(
                &mut renderer,
                "",
                bounds,
                focused,
                Placement::Floating,
                None,
            ));
            let visual = VisualRect {
                opacity,
                ..bounds.into()
            };
            let elements: Vec<_> = elements
                .into_iter()
                .map(|element| MotionElement::new(Rc::new(element), bounds, visual, (0, 0)))
                .collect();
            let pixels = draw_elements(&mut renderer, &elements, 1.0);
            let client = pixel(&pixels, 16, 43);
            assert_eq!(client[0], 0);
            assert_eq!(client[2], 0);
            assert!((f32::from(client[1]) - 255.0 * opacity).abs() <= 1.0);
            assert_eq!(pixel(&pixels, 36, 43), [0, 0, 0, 255]);
            for (x, y) in [(16, 5), (7, 43), (48, 43), (16, 54)] {
                assert!(pixel(&pixels, x, y)[..3].iter().all(|channel| *channel > 0));
            }
        }
    }
}

fn edge_pattern(renderer: &mut VulkanRenderer, location: (i32, i32)) -> SceneElement {
    let mut pixels = Vec::new();
    for y in 0..8_u8 {
        for x in 0..8_u8 {
            pixels.extend_from_slice(&[x * 31, y * 31, 64, 255]);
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
    TextureRenderElement::from_texture_buffer(
        (f64::from(location.0), f64::from(location.1)),
        &texture,
        None,
        None,
        None,
        Kind::Unspecified,
    )
    .into()
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn edge_pixels_fill_exposed_bounds_while_native_content_keeps_its_sampling() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    for (width, height) in [(14, 12), (14, 5), (5, 12), (5, 5), (8, 8)] {
        let bounds = Rect::new(7, 9, width, height).unwrap();
        let native = Rect::new(7, 9, 8, 8).unwrap();
        let original = Rc::new(edge_pattern(&mut renderer, (7, 9)));
        let filled: Vec<_> = edges::native_content_elements(
            vec![MotionElement::new(Rc::clone(&original), native, native.into(), (0, 0)).into()],
            bounds,
            (8, 8).into(),
        )
        .into_iter()
        .map(Rc::new)
        .collect();
        for scale in [1, 2] {
            for origin in [(0, 0), (3, 5)] {
                let baseline =
                    MotionElement::new(Rc::clone(&original), native, native.into(), origin);
                let baseline = draw_elements(&mut renderer, &[baseline], f64::from(scale));
                let elements: Vec<_> = filled
                    .iter()
                    .map(|element| {
                        MotionElement::new(Rc::clone(element), bounds, bounds.into(), origin)
                    })
                    .collect();
                let pixels = draw_elements(&mut renderer, &elements, f64::from(scale));
                let (x, y) = (
                    (bounds.x() - origin.0) * scale,
                    (bounds.y() - origin.1) * scale,
                );
                let width = i32::try_from(width).unwrap() * scale;
                let height = i32::try_from(height).unwrap() * scale;
                for dy in 0..height {
                    for dx in 0..width {
                        let actual = pixel(&pixels, x + dx, y + dy);
                        if dx < 8 * scale && dy < 8 * scale {
                            assert_eq!(actual, pixel(&baseline, x + dx, y + dy));
                        } else {
                            let source_x = u8::try_from((dx / scale).min(7)).unwrap();
                            let source_y = u8::try_from((dy / scale).min(7)).unwrap();
                            assert_eq!(actual, [source_x * 31, source_y * 31, 64, 255]);
                        }
                    }
                }
                assert_eq!(pixel(&pixels, x + width, y), [0, 0, 0, 255]);
                assert_eq!(pixel(&pixels, x, y + height), [0, 0, 0, 255]);
            }
        }
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn edge_filled_snapshot_can_shrink_and_fade_when_interrupted() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let bounds = Rect::new(7, 9, 14, 12).unwrap();
    let source = edge_pattern(&mut renderer, (7, 9));
    let visual = VisualRect {
        x: 2.0,
        y: 3.0,
        w: 7.0,
        h: 6.0,
        opacity: 0.5,
    };
    let elements: Vec<_> = edges::native_content_elements(vec![source], bounds, (8, 8).into())
        .into_iter()
        .map(|element| MotionElement::new(Rc::new(element), bounds, visual, (0, 0)))
        .collect();
    let pixels = draw_elements(&mut renderer, &elements, 1.0);
    let corner = pixel(&pixels, 8, 8);
    assert!((108..=109).contains(&corner[0]));
    assert!((108..=109).contains(&corner[1]));
    assert_eq!(corner[2..], [32, 255]);
    assert_eq!(pixel(&pixels, 9, 8), [0, 0, 0, 255]);
    assert_eq!(pixel(&pixels, 8, 9), [0, 0, 0, 255]);
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn maximized_content_keeps_native_pixels_inside_the_animated_viewport() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let bounds = Rect::new(13, 23, 5, 6).unwrap();
    let cropped = Rc::new(cropped_quadrants(&mut renderer, bounds));
    assert_eq!(cropped.src().size, (5.0, 6.0).into());
    for scale in [1, 2] {
        for origin in [(0, 0), (10, 20)] {
            let element = MotionElement::new(Rc::clone(&cropped), bounds, bounds.into(), origin);
            let geometry = element.geometry(f64::from(scale).into());
            assert_eq!(geometry.size, (5 * scale, 6 * scale).into());
            let pixels = draw_elements(&mut renderer, &[element], f64::from(scale));
            let (x, y) = (geometry.loc.x, geometry.loc.y);
            assert_eq!(pixel(&pixels, x + 3 * scale, y + scale), [0, 0, 255, 255]);
            assert_eq!(
                pixel(&pixels, x + 5 * scale - 1, y + scale),
                [0, 255, 0, 255]
            );
            assert_eq!(
                pixel(&pixels, x + scale, y + 5 * scale - 1),
                [255, 0, 0, 255]
            );
            assert_eq!(pixel(&pixels, x + 5 * scale, y), [0, 0, 0, 255]);
            assert_eq!(pixel(&pixels, x, y + 6 * scale), [0, 0, 0, 255]);
        }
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
    let (before, _) = cursor_elements(&mut renderer, &image, &mut theme, initial, origin)?;
    let mut schedule = crate::scheduling::Schedule::default();
    schedule.set_cursor_plane(true);
    schedule.request();
    schedule.render_started();
    for refresh in 1..=8 {
        schedule.request_cursor_damage();
        let now = Duration::from_millis(refresh * 17);
        assert!(schedule.cursor_due(now));
        schedule.cursor_submitted();
        schedule.completed(Some(now), None);
        assert!(!schedule.desktop_due(now));
    }
    let latest = (2260.0, 250.0).into();
    let (at_submission, _) = cursor_elements(&mut renderer, &image, &mut theme, latest, origin)?;
    assert_eq!(before.len(), 1);
    assert_eq!(at_submission.len(), 1);
    assert_eq!(before[0].id(), at_submission[0].id());
    assert_eq!(
        before[0].current_commit(),
        at_submission[0].current_commit()
    );
    let delta = at_submission[0].location(1.0.into()) - before[0].location(1.0.into());
    assert_eq!(delta, (260, 150).into());
    let (on_first_output, _) = cursor_elements(&mut renderer, &image, &mut theme, latest, (0, 0))?;
    assert_eq!(
        on_first_output[0].location(1.0.into()) - at_submission[0].location(1.0.into()),
        (1920, 0).into()
    );
    let (hidden, guards) = cursor_elements(
        &mut renderer,
        &CursorImageStatus::Hidden,
        &mut theme,
        latest,
        origin,
    )?;
    assert!(hidden.is_empty());
    assert!(guards.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn backdrop_damage_retains_background_and_repaints_when_covered_content_changes() {
    use smithay::backend::renderer::damage::OutputDamageTracker;
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mut target: OffscreenBuffer = renderer
            .create_buffer(Fourcc::Argb8888, (32, 24).into())
            .unwrap();
        let mut tracker = OutputDamageTracker::new((32, 24), 1.0, Transform::Normal);
        let mut background = SolidColorBuffer::new((16, 24), [1.0, 0.0, 0.0, 1.0]);
        let panel = SolidColorBuffer::new((16, 16), [0.0, 0.0, 0.0, 0.25]);
        let settings = floaters_vulkan::BlurSettings::new(4.0, 2, 1.0, 1.0, [0.0; 3]).unwrap();
        let mut samples = Vec::new();
        for green in [false, true] {
            if green {
                background.update((16, 24), [0.0, 1.0, 0.0, 1.0]);
            }
            let elements = vec![
                SolidColorRenderElement::from_buffer(&panel, (8, 4), 1.0, 1.0, Kind::Unspecified)
                    .into(),
                blur::BackdropElement::new(
                    Rectangle::new((8, 4).into(), (16, 16).into()),
                    settings,
                )
                .into(),
                SolidColorRenderElement::from_buffer(
                    &background,
                    (0, 0),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into(),
            ];
            let elements = blur::preserve_backdrop(elements, Rect::new(0, 0, 32, 24).unwrap());
            let mut framebuffer = renderer.bind(&mut target).unwrap();
            let result = tracker
                .render_output(
                    &mut renderer,
                    &mut framebuffer,
                    usize::from(green),
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .unwrap();
            assert!(result.damage.is_some());
            let pixels = renderer.readback(&target).unwrap();
            samples.push(pixels[(12 * 32 + 17) * 4..(12 * 32 + 17) * 4 + 4].to_vec());
        }
        assert!(
            samples[0][2] > 10 && samples[0][1] == 0,
            "red spreads beyond the background edge: {:?}",
            samples[0]
        );
        assert!(
            samples[1][1] > 10 && samples[1][2] == 0,
            "green replaces red under an unchanged panel: {:?}",
            samples[1]
        );
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn opaque_cursor_above_blur_does_not_occlude_filter_inputs() {
    use smithay::backend::renderer::damage::OutputDamageTracker;
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mut target: OffscreenBuffer = renderer
            .create_buffer(Fourcc::Argb8888, (32, 24).into())
            .unwrap();
        let mut tracker = OutputDamageTracker::new((32, 24), 1.0, Transform::Normal);
        let background = SolidColorBuffer::new((32, 24), [1.0, 0.0, 0.0, 1.0]);
        let panel = SolidColorBuffer::new((16, 16), [0.0, 0.0, 0.0, 0.25]);
        let cursor = SolidColorBuffer::new((4, 8), [1.0; 4]);
        let settings = floaters_vulkan::BlurSettings::new(4.0, 2, 1.0, 1.0, [0.0; 3]).unwrap();
        for with_cursor in [false, true] {
            let mut elements: Vec<SceneElement> = Vec::new();
            if with_cursor {
                elements.push(
                    SolidColorRenderElement::from_buffer(&cursor, (5, 8), 1.0, 1.0, Kind::Cursor)
                        .into(),
                );
            }
            elements.extend([
                SolidColorRenderElement::from_buffer(&panel, (9, 4), 1.0, 1.0, Kind::Unspecified)
                    .into(),
                blur::BackdropElement::new(
                    Rectangle::new((9, 4).into(), (16, 16).into()),
                    settings,
                )
                .into(),
                SolidColorRenderElement::from_buffer(
                    &background,
                    (0, 0),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into(),
            ]);
            let elements = blur::preserve_backdrop(elements, Rect::new(0, 0, 32, 24).unwrap());
            if with_cursor {
                assert_eq!(elements[0].kind(), Kind::Cursor);
                assert!(elements[0].opaque_regions(1.0.into()).is_empty());
            }
            let mut framebuffer = renderer.bind(&mut target).unwrap();
            tracker
                .render_output(
                    &mut renderer,
                    &mut framebuffer,
                    0,
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .unwrap();
            let pixels = renderer.readback(&target).unwrap();
            assert_eq!(
                &pixels[(12 * 32 + 10) * 4..(12 * 32 + 10) * 4 + 4],
                &[0, 0, 191, 255],
                "{composition:?}, cursor={with_cursor}"
            );
        }
        let mut theme = crate::cursor::ThemedCursor::default();
        let cursor: SceneElement = theme
            .element(&mut renderer, (10.0, 10.0).into())
            .unwrap()
            .into();
        let id = cursor.id().clone();
        let elements = blur::preserve_backdrop(vec![cursor], Rect::new(0, 0, 32, 24).unwrap());
        assert_eq!(elements[0].id(), &id);
        assert_eq!(elements[0].kind(), Kind::Cursor);
        assert!(matches!(
            elements[0].underlying_storage(&mut renderer),
            Some(smithay::backend::renderer::element::UnderlyingStorage::Memory(_))
        ));
    }
}
