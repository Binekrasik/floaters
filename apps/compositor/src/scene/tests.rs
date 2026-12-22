use super::*;
use crate::animation::{MotionElement, VisualRect};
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
    let mut decoration = Decoration::new();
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
    let mut decoration = Decoration::new();
    for focused in [false, true] {
        let shadow: SceneElement = decoration
            .shadow_element(&mut renderer, bounds, focused)
            .into();
        let mut elements = vec![MotionElement::new(
            Rc::new(shadow),
            bounds,
            bounds.into(),
            (0, 0),
        )];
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
    let mut decoration = Decoration::new();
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
                true,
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
            // The outline lies over the window's outermost pixels and stays inside it.
            for (x, y) in [(16, 6), (8, 20), (47, 43), (30, 53)] {
                assert!(pixel(&pixels, x, y)[..3].iter().all(|channel| *channel > 0));
            }
            for (x, y) in [(16, 5), (7, 43), (48, 43), (30, 54)] {
                assert_eq!(pixel(&pixels, x, y)[..3], [0, 0, 0], "at ({x}, {y})");
            }
        }
    }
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
        schedule.flip_started(now);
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
use smithay::{backend::renderer::damage::OutputDamageTracker, utils::Physical};

/// Blur whose reach, 9 physical pixels, keeps the sample area inside [`BlurScene`]'s output.
fn blur_settings() -> floaters_vulkan::BlurSettings {
    floaters_vulkan::BlurSettings::new(4.0, 2, 1.0, 1.0, [0.0; 3]).unwrap()
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

fn solid(buffer: &SolidColorBuffer, location: (i32, i32), kind: Kind) -> SceneElement {
    SolidColorRenderElement::from_buffer(buffer, location, 1.0, 1.0, kind).into()
}

fn covered(damage: &[Rectangle<i32, Physical>], area: Rectangle<i32, Physical>) -> bool {
    Rectangle::subtract_rects_many([area], damage.iter().copied()).is_empty()
}

fn backdrop_in(elements: &[SceneElement]) -> &blur::BackdropElement {
    elements
        .iter()
        .find_map(|element| match element {
            SceneElement::Backdrop(backdrop) => Some(backdrop),
            _ => None,
        })
        .expect("frame has a backdrop")
}

/// The sample area of [`BlurScene`]'s panel: its region expanded by the filter's reach.
fn sample() -> Rectangle<i32, Physical> {
    let reach = i32::try_from(blur_settings().reach()).unwrap();
    rect(60 - reach, 10 - reach, 40 + 2 * reach, 20 + 2 * reach)
}

/// A 200x100 output where a translucent panel blurs (60, 10, 40, 20). Front to back: extra
/// front elements, the panel, its backdrop, an optional opaque 30x30 window, an opaque 20x20
/// element at (160, 70) outside the sample area, and an opaque background.
struct BlurScene {
    backdrops: Backdrops,
    tracker: OutputDamageTracker,
    panel: SolidColorBuffer,
    window: SolidColorBuffer,
    far: SolidColorBuffer,
    background: SolidColorBuffer,
}
impl BlurScene {
    fn new() -> Self {
        Self {
            backdrops: Backdrops::default(),
            tracker: OutputDamageTracker::new((200, 100), 1.0, Transform::Normal),
            panel: SolidColorBuffer::new((40, 20), [0.0, 0.0, 0.0, 0.25]),
            window: SolidColorBuffer::new((30, 30), [0.0, 0.0, 1.0, 1.0]),
            far: SolidColorBuffer::new((20, 20), [0.0, 1.0, 0.0, 1.0]),
            background: SolidColorBuffer::new((200, 100), [1.0, 0.0, 0.0, 1.0]),
        }
    }
    fn frame(
        &mut self,
        mode: BackdropMode,
        front: Vec<SceneElement>,
        window: Option<(i32, i32)>,
    ) -> Vec<SceneElement> {
        let mut elements = front;
        elements.push(solid(&self.panel, (60, 10), Kind::Unspecified));
        elements.extend(
            self.backdrops
                .element(
                    BackdropKey::TilingPreview,
                    rect(60, 10, 40, 20),
                    0.0,
                    blur_settings(),
                    1.0,
                )
                .map(SceneElement::from),
        );
        elements.extend(window.map(|at| solid(&self.window, at, Kind::Unspecified)));
        elements.push(solid(&self.far, (160, 70), Kind::Unspecified));
        elements.push(solid(&self.background, (0, 0), Kind::Unspecified));
        self.backdrops
            .finish(elements, mode, Some(rect(0, 0, 200, 100)))
    }
    /// Damage for a buffer that holds the previous frame.
    fn damage(&mut self, elements: &[SceneElement]) -> Vec<Rectangle<i32, Physical>> {
        let (damage, _) = self.tracker.damage_output(1, elements).unwrap();
        damage.cloned().unwrap_or_default()
    }
}

#[test]
fn scoped_backdrop_keeps_its_id_and_skips_idle_frames() {
    let mut scene = BlurScene::new();
    let first = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
    assert!(covered(&scene.damage(&first), rect(0, 0, 200, 100)));
    let backdrop = backdrop_in(&first);
    assert_eq!(backdrop.geometry(1.0.into()), sample());
    let (id, commit) = (backdrop.id().clone(), backdrop.current_commit());
    for _ in 0..2 {
        let idle = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
        assert_eq!(scene.damage(&idle), Vec::<Rectangle<i32, Physical>>::new());
        assert_eq!(backdrop_in(&idle).id(), &id);
        assert_eq!(backdrop_in(&idle).current_commit(), commit);
    }
}

#[test]
fn damage_outside_the_sample_area_does_not_reach_the_blur() {
    let mut scene = BlurScene::new();
    let first = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
    scene.damage(&first);
    let commit = backdrop_in(&first).current_commit();
    scene.far.update((20, 20), [1.0; 4]);
    let second = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
    assert_eq!(scene.damage(&second), vec![rect(160, 70, 20, 20)]);
    assert_eq!(backdrop_in(&second).current_commit(), commit);
}

#[test]
fn changes_beneath_or_in_front_damage_the_whole_sample_area() {
    for in_front in [false, true] {
        let mut scene = BlurScene::new();
        let first = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
        scene.damage(&first);
        let commit = backdrop_in(&first).current_commit();
        if in_front {
            scene.panel.update((40, 20), [0.0, 0.0, 0.0, 0.5]);
        } else {
            scene.window.update((30, 30), [1.0; 4]);
        }
        let second = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
        let damage = scene.damage(&second);
        assert!(
            covered(&damage, sample()),
            "in front {in_front}: {damage:?}"
        );
        assert!(
            damage
                .iter()
                .all(|damaged| !damaged.overlaps(rect(160, 70, 20, 20))),
            "in front {in_front}: {damage:?}"
        );
        assert_ne!(backdrop_in(&second).current_commit(), commit);
    }
}

#[test]
fn opaque_element_in_front_occludes_only_outside_the_sample_area() {
    let mut scene = BlurScene::new();
    let cover = SolidColorBuffer::new((60, 40), [1.0; 4]);
    let elsewhere = SolidColorBuffer::new((20, 20), [1.0; 4]);
    let hidden = SolidColorBuffer::new((20, 30), [0.5, 0.5, 0.5, 1.0]);
    let front = vec![
        solid(&cover, (90, 0), Kind::Unspecified),
        solid(&elsewhere, (10, 70), Kind::Unspecified),
        solid(&hidden, (115, 5), Kind::Unspecified),
    ];
    let elements = scene.frame(BackdropMode::Scoped, front, Some((90, 30)));
    let SceneElement::Scoped(wrapped) = &elements[0] else {
        panic!("an element in front that intersects the sample area is scoped");
    };
    let opaque = wrapped.opaque_regions(1.0.into());
    let overlap = rect(90, 0, 60, 40).intersection(sample()).unwrap();
    let mut local = sample();
    local.loc.x -= 90;
    assert!(opaque.iter().all(|region| !region.overlaps(local)));
    let area: i32 = opaque
        .iter()
        .map(|region| region.size.w * region.size.h)
        .sum();
    assert_eq!(area, 60 * 40 - overlap.size.w * overlap.size.h);
    assert!(matches!(elements[1], SceneElement::Solid(_)));
    assert_eq!(
        elements[1].opaque_regions(1.0.into()).to_vec(),
        vec![rect(0, 0, 20, 20)]
    );
    let hidden = elements[2].id().clone();
    let background = elements[7].id().clone();
    let (_, states) = scene.tracker.damage_output(1, &elements).unwrap();
    assert!(!states.element_was_presented(hidden));
    assert!(states.element_was_presented(background));
}

#[test]
fn a_fully_covered_backdrop_leaves_the_frame_until_it_is_uncovered() {
    let mut scene = BlurScene::new();
    // Covers the panel's blur region exactly, in two opaque pieces.
    let left = SolidColorBuffer::new((20, 20), [1.0; 4]);
    let right = SolidColorBuffer::new((20, 20), [1.0; 4]);
    let covers = |left: &SolidColorBuffer, right: &SolidColorBuffer| {
        vec![
            solid(left, (60, 10), Kind::Unspecified),
            solid(right, (80, 10), Kind::Unspecified),
        ]
    };
    let shown = scene.frame(BackdropMode::Scoped, Vec::new(), None);
    let id_before = backdrop_in(&shown).id().clone();

    let hidden = scene.frame(BackdropMode::Scoped, covers(&left, &right), None);
    assert!(
        !hidden
            .iter()
            .any(|element| matches!(element, SceneElement::Backdrop(_))),
        "a covered panel pays for no filter"
    );
    assert!(
        hidden
            .iter()
            .all(|element| !matches!(element, SceneElement::Scoped(_))),
        "with no backdrop left, nothing loses scanout eligibility"
    );
    assert_eq!(scene.backdrops.tracked(), 0, "its entry goes with it");

    let uncovered = scene.frame(BackdropMode::Scoped, Vec::new(), None);
    assert_ne!(
        backdrop_in(&uncovered).id(),
        &id_before,
        "an uncovered backdrop starts over and repaints its whole sample area"
    );
}

#[test]
fn a_partly_covered_or_translucent_cover_keeps_the_backdrop() {
    let mut scene = BlurScene::new();
    let partial = SolidColorBuffer::new((20, 20), [1.0; 4]);
    let front = vec![solid(&partial, (60, 10), Kind::Unspecified)];
    let elements = scene.frame(BackdropMode::Scoped, front, None);
    assert!(
        elements
            .iter()
            .any(|element| matches!(element, SceneElement::Backdrop(_)))
    );
    let translucent = SolidColorBuffer::new((40, 20), [0.0, 0.0, 0.0, 0.5]);
    let front = vec![solid(&translucent, (60, 10), Kind::Unspecified)];
    let elements = scene.frame(BackdropMode::Scoped, front, None);
    assert!(
        elements
            .iter()
            .any(|element| matches!(element, SceneElement::Backdrop(_)))
    );
}

#[test]
fn elements_leaving_or_disappearing_from_the_sample_area_mark_it_dirty() {
    for later in [Some((130, 50)), None] {
        let mut scene = BlurScene::new();
        let first = scene.frame(BackdropMode::Scoped, Vec::new(), Some((90, 30)));
        scene.damage(&first);
        let commit = backdrop_in(&first).current_commit();
        let second = scene.frame(BackdropMode::Scoped, Vec::new(), later);
        assert_ne!(backdrop_in(&second).current_commit(), commit, "{later:?}");
        assert!(covered(&scene.damage(&second), sample()), "{later:?}");
        let third = scene.frame(BackdropMode::Scoped, Vec::new(), later);
        assert_eq!(
            scene.damage(&third),
            Vec::<Rectangle<i32, Physical>>::new(),
            "{later:?}"
        );
    }
}

#[test]
fn self_damaging_elements_keep_the_sample_area_dirty() {
    let mut scene = BlurScene::new();
    let content = Rc::new(solid(
        &SolidColorBuffer::new((10, 10), [1.0; 4]),
        (0, 0),
        Kind::Unspecified,
    ));
    let resized = || -> SceneElement {
        MotionElement::new(
            Rc::clone(&content),
            Rect::new(0, 0, 10, 10).unwrap(),
            VisualRect {
                x: 70.0,
                y: 12.0,
                w: 20.0,
                h: 20.0,
                opacity: 1.0,
            },
            (0, 0),
        )
        .into()
    };
    let first = scene.frame(BackdropMode::Scoped, vec![resized()], None);
    scene.damage(&first);
    let commit = backdrop_in(&first).current_commit();
    let second = scene.frame(BackdropMode::Scoped, vec![resized()], None);
    assert_ne!(backdrop_in(&second).current_commit(), commit);
    assert!(covered(&scene.damage(&second), sample()));
}

#[test]
fn only_cursors_in_a_sample_area_keep_scanout() {
    let mut scene = BlurScene::new();
    let cursor = SolidColorBuffer::new((4, 8), [1.0; 4]);
    let front = vec![solid(&cursor, (70, 15), Kind::Cursor)];
    let elements = scene.frame(BackdropMode::Scoped, front, Some((90, 30)));
    let scanout = |element: &SceneElement| match element {
        SceneElement::Scoped(scoped) => Some(scoped.keeps_scanout()),
        _ => None,
    };
    // Cursor, panel, backdrop, window, far element, background.
    assert_eq!(scanout(&elements[0]), Some(true));
    assert_eq!(scanout(&elements[1]), Some(false));
    assert!(matches!(elements[2], SceneElement::Backdrop(_)));
    assert_eq!(scanout(&elements[3]), Some(false));
    assert!(matches!(elements[4], SceneElement::Solid(_)));
    assert_eq!(scanout(&elements[5]), Some(false));
}

#[test]
fn full_damage_mode_repaints_the_whole_output_without_occlusion() {
    let mut scene = BlurScene::new();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let elements = scene.frame(BackdropMode::FullDamage, Vec::new(), Some((90, 30)));
        assert_eq!(elements.len(), 6);
        assert!(
            elements
                .iter()
                .all(|element| matches!(element, SceneElement::Unoccluded(_)))
        );
        assert!(
            elements
                .iter()
                .all(|element| element.opaque_regions(1.0.into()).is_empty())
        );
        assert_eq!(elements[1].geometry(1.0.into()), rect(60, 10, 40, 20));
        ids.push(elements[1].id().clone());
        assert!(covered(&scene.damage(&elements), rect(0, 0, 200, 100)));
    }
    assert_eq!(ids[0], ids[1]);
}

fn nested_frame(
    backdrops: &mut Backdrops,
    window: &SolidColorBuffer,
    background: &SolidColorBuffer,
) -> Vec<SceneElement> {
    let mut elements: Vec<SceneElement> = Vec::new();
    // Sample areas (51, 1, 58, 38) in front and (31, 21, 98, 38) beneath; the window touches
    // only the one beneath.
    elements.extend(
        backdrops
            .element(
                BackdropKey::TilingPreview,
                rect(60, 10, 40, 20),
                0.0,
                blur_settings(),
                1.0,
            )
            .map(SceneElement::from),
    );
    elements.extend(
        backdrops
            .element(
                BackdropKey::Layer(smithay::reexports::wayland_server::backend::ObjectId::null()),
                rect(40, 30, 80, 20),
                0.0,
                blur_settings(),
                1.0,
            )
            .map(SceneElement::from),
    );
    elements.push(solid(window, (20, 50), Kind::Unspecified));
    elements.push(solid(background, (0, 0), Kind::Unspecified));
    backdrops.finish(elements, BackdropMode::Scoped, Some(rect(0, 0, 200, 100)))
}

#[test]
fn a_backdrop_in_front_reblurs_when_the_one_beneath_changes() {
    let mut backdrops = Backdrops::default();
    let mut window = SolidColorBuffer::new((30, 30), [0.0, 0.0, 1.0, 1.0]);
    let background = SolidColorBuffer::new((200, 100), [1.0, 0.0, 0.0, 1.0]);
    let commits =
        |elements: &[SceneElement]| (elements[0].current_commit(), elements[1].current_commit());
    let first = commits(&nested_frame(&mut backdrops, &window, &background));
    let idle = commits(&nested_frame(&mut backdrops, &window, &background));
    assert_eq!(first, idle);
    window.update((30, 30), [1.0; 4]);
    let changed = commits(&nested_frame(&mut backdrops, &window, &background));
    assert_ne!(changed.0, idle.0);
    assert_ne!(changed.1, idle.1);
}

#[test]
fn only_changes_behind_a_backdrop_make_its_capture_stale() {
    fn frame(
        backdrops: &mut Backdrops,
        popup: Option<&SolidColorBuffer>,
        panel: &SolidColorBuffer,
        window: &SolidColorBuffer,
    ) {
        let mut elements = Vec::new();
        elements.extend(popup.map(|popup| solid(popup, (30, 20), Kind::Unspecified)));
        elements.push(solid(panel, (10, 10), Kind::Unspecified));
        elements.extend(
            backdrops
                .element(
                    BackdropKey::TilingPreview,
                    rect(5, 5, 50, 30),
                    0.0,
                    blur_settings(),
                    1.0,
                )
                .map(SceneElement::from),
        );
        elements.push(solid(window, (0, 0), Kind::Unspecified));
        let _ = backdrops.finish(elements, BackdropMode::Scoped, Some(rect(0, 0, 100, 100)));
    }
    let mut backdrops = Backdrops::default();
    let mut panel = SolidColorBuffer::new((20, 10), [0.2, 0.2, 0.2, 0.5]);
    let popup = SolidColorBuffer::new((10, 10), [0.4, 0.4, 0.4, 1.0]);
    let mut window = SolidColorBuffer::new((80, 60), [0.6, 0.1, 0.1, 1.0]);
    let key = BackdropKey::TilingPreview;
    frame(&mut backdrops, None, &panel, &window);
    assert!(
        backdrops.take_stale(&key),
        "a new backdrop has nothing captured"
    );
    frame(&mut backdrops, None, &panel, &window);
    assert!(!backdrops.take_stale(&key));
    // Content in front, including a popup that shifts every z-index behind it, keeps the capture.
    panel.update((20, 10), [0.3, 0.3, 0.3, 0.5]);
    frame(&mut backdrops, Some(&popup), &panel, &window);
    assert!(!backdrops.take_stale(&key));
    window.update((80, 60), [0.1, 0.6, 0.1, 1.0]);
    frame(&mut backdrops, Some(&popup), &panel, &window);
    assert!(backdrops.take_stale(&key));
}

#[test]
fn backdrop_keys_are_dropped_with_the_frames_that_stop_drawing_them() {
    let mut backdrops = Backdrops::default();
    let request = |backdrops: &mut Backdrops| {
        backdrops.element(
            BackdropKey::TilingPreview,
            rect(60, 10, 40, 20),
            0.0,
            blur_settings(),
            1.0,
        )
    };
    let output = Some(rect(0, 0, 200, 100));
    let first = request(&mut backdrops).unwrap();
    let id = first.id().clone();
    assert!(
        request(&mut backdrops).is_none(),
        "one backdrop per key and frame"
    );
    let _ = backdrops.finish(vec![first.into()], BackdropMode::Scoped, output);
    let again = request(&mut backdrops).unwrap();
    assert_eq!(again.id(), &id);
    let _ = backdrops.finish(vec![again.into()], BackdropMode::Scoped, output);
    assert_eq!(backdrops.tracked(), 1);
    let _ = backdrops.finish(Vec::new(), BackdropMode::Scoped, output);
    assert_eq!(backdrops.tracked(), 0);
    assert_ne!(request(&mut backdrops).unwrap().id(), &id);
}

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
fn backdrop_damage_retains_background_and_repaints_when_covered_content_changes() {
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mode = BackdropMode::of(&renderer);
        let mut backdrops = Backdrops::default();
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
            let mut elements = vec![solid(&panel, (8, 4), Kind::Unspecified)];
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        rect(8, 4, 16, 16),
                        0.0,
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            elements.push(solid(&background, (0, 0), Kind::Unspecified));
            let elements = backdrops.finish(elements, mode, Some(rect(0, 0, 32, 24)));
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
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mode = BackdropMode::of(&renderer);
        let mut backdrops = Backdrops::default();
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
                elements.push(solid(&cursor, (5, 8), Kind::Cursor));
            }
            elements.push(solid(&panel, (9, 4), Kind::Unspecified));
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        rect(9, 4, 16, 16),
                        0.0,
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            elements.push(solid(&background, (0, 0), Kind::Unspecified));
            let elements = backdrops.finish(elements, mode, Some(rect(0, 0, 32, 24)));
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
        for mode in [BackdropMode::Scoped, BackdropMode::FullDamage] {
            let mut backdrops = Backdrops::default();
            let mut theme = crate::cursor::ThemedCursor::default();
            let cursor: SceneElement = theme
                .element(
                    &mut renderer,
                    (10.0, 10.0).into(),
                    crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
                )
                .unwrap()
                .into();
            let id = cursor.id().clone();
            let mut elements = vec![cursor];
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        rect(8, 8, 8, 8),
                        0.0,
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            let elements = backdrops.finish(elements, mode, Some(rect(0, 0, 32, 24)));
            assert_eq!(elements[0].id(), &id, "{mode:?}");
            assert_eq!(elements[0].kind(), Kind::Cursor, "{mode:?}");
            assert!(
                matches!(
                    elements[0].underlying_storage(&mut renderer),
                    Some(smithay::backend::renderer::element::UnderlyingStorage::Memory(_))
                ),
                "{mode:?}"
            );
        }
    }
}

/// Renders frames that change outside the sample area, beneath it, and nothing, each onto
/// the previous frame, and compares every result with a full repaint of the same elements.
/// With a renderer that needs full damage the frames repaint in full.
#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn incremental_backdrop_frames_match_a_full_repaint() {
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mode = BackdropMode::of(&renderer);
        let size = (64, 48);
        let mut target: OffscreenBuffer = renderer
            .create_buffer(Fourcc::Argb8888, size.into())
            .unwrap();
        let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
        let mut backdrops = Backdrops::default();
        let panel = SolidColorBuffer::new((24, 12), [0.0, 0.0, 0.0, 0.25]);
        let mut window = SolidColorBuffer::new((16, 16), [0.0, 0.0, 1.0, 1.0]);
        let mut far = SolidColorBuffer::new((8, 8), [0.0, 1.0, 0.0, 1.0]);
        let left = SolidColorBuffer::new((32, 48), [1.0, 0.0, 0.0, 1.0]);
        let right = SolidColorBuffer::new((32, 48), [1.0, 1.0, 1.0, 1.0]);
        for step in 0..4 {
            match step {
                1 => far.update((8, 8), [1.0, 1.0, 0.0, 1.0]),
                2 => window.update((16, 16), [0.0, 1.0, 1.0, 1.0]),
                _ => {}
            }
            // The region (20, 4, 24, 12) samples (11, 0, 42, 25): the window at (36, 16)
            // intersects it and the element at (52, 36) does not.
            let mut elements = vec![solid(&panel, (20, 4), Kind::Unspecified)];
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        rect(20, 4, 24, 12),
                        0.0,
                        blur_settings(),
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            elements.extend([
                solid(&window, (36, 16), Kind::Unspecified),
                solid(&far, (52, 36), Kind::Unspecified),
                solid(&left, (0, 0), Kind::Unspecified),
                solid(&right, (32, 0), Kind::Unspecified),
            ]);
            let elements = backdrops.finish(elements, mode, Some(rect(0, 0, 64, 48)));
            let mut framebuffer = renderer.bind(&mut target).unwrap();
            let result = tracker
                .render_output(
                    &mut renderer,
                    &mut framebuffer,
                    usize::from(step > 0),
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .unwrap();
            if mode == BackdropMode::Scoped && step == 3 {
                assert!(result.damage.is_none(), "{composition:?}: idle frame");
            }
            drop(result);
            drop(framebuffer);
            let incremental = renderer.readback(&target).unwrap();
            let mut reference: OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, size.into())
                .unwrap();
            let mut framebuffer = renderer.bind(&mut reference).unwrap();
            OutputDamageTracker::new(size, 1.0, Transform::Normal)
                .render_output(
                    &mut renderer,
                    &mut framebuffer,
                    0,
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                )
                .unwrap();
            drop(framebuffer);
            assert!(
                incremental == renderer.readback(&reference).unwrap(),
                "{composition:?} step {step}: incremental pixels differ from a full repaint"
            );
        }
    }
}

/// The panel, the window behind it and the two halves of the background.
type BackdropContent = [SolidColorBuffer; 4];
fn render_backdrop_scene(
    renderer: &mut VulkanRenderer,
    backdrops: &mut Backdrops,
    tracker: &mut OutputDamageTracker,
    target: &mut OffscreenBuffer,
    age: usize,
    [panel, window, left, right]: &BackdropContent,
) -> (bool, Vec<u8>) {
    let mode = BackdropMode::of(renderer);
    let mut elements = vec![solid(panel, (20, 4), Kind::Unspecified)];
    elements.extend(
        backdrops
            .element(
                BackdropKey::TilingPreview,
                rect(20, 4, 24, 12),
                4.0,
                blur_settings(),
                1.0,
            )
            .map(SceneElement::from),
    );
    elements.extend([
        solid(window, (30, 8), Kind::Unspecified),
        solid(left, (0, 0), Kind::Unspecified),
        solid(right, (32, 0), Kind::Unspecified),
    ]);
    let elements = backdrops.finish(elements, mode, Some(rect(0, 0, 64, 48)));
    let mut framebuffer = renderer.bind(target).unwrap();
    let damaged = tracker
        .render_output(
            renderer,
            &mut framebuffer,
            age,
            &elements,
            [0.0, 0.0, 0.0, 1.0],
        )
        .unwrap()
        .damage
        .is_some();
    drop(framebuffer);
    (damaged, renderer.readback(target).unwrap())
}
/// The bytes of the suspended-backdrop test's region (20, 4, 24, 12) in a 64-pixel-wide image, without
/// the 4-pixel corners, which show the live backdrop outside the rounded shape.
fn backdrop_region(pixels: &[u8]) -> Vec<u8> {
    let corner = |x: usize, y: usize| !(24..40).contains(&x) && !(8..12).contains(&y);
    (4..16)
        .flat_map(|y| (20..44).map(move |x| (x, y)))
        .filter(|&(x, y)| !corner(x, y))
        .flat_map(|(x, y)| {
            pixels[(y * 64 + x) * 4..(y * 64 + x + 1) * 4]
                .iter()
                .copied()
        })
        .collect()
}
fn nearly_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= 2)
}

/// While live blur is suspended, a backdrop shows its first capture like the live blur,
/// keeps it while content behind changes until a refresh, and matches the live blur again
/// once the refresh has blended in.
#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn suspended_backdrops_show_captures_that_catch_up_with_live_blur() {
    use std::time::Instant;
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let size = (64, 48);
        let mut target: OffscreenBuffer = renderer
            .create_buffer(Fourcc::Argb8888, size.into())
            .unwrap();
        let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
        let mut backdrops = Backdrops::default();
        let mut content = [
            SolidColorBuffer::new((24, 12), [0.0, 0.0, 0.0, 0.25]),
            SolidColorBuffer::new((16, 16), [0.0, 0.0, 1.0, 1.0]),
            SolidColorBuffer::new((32, 48), [1.0, 0.0, 0.0, 1.0]),
            SolidColorBuffer::new((32, 48), [1.0, 1.0, 1.0, 1.0]),
        ];
        let live = |renderer: &mut VulkanRenderer, content: &BackdropContent| {
            let mut reference: OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, size.into())
                .unwrap();
            let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
            let mut backdrops = Backdrops::default();
            backdrops.begin(false, Instant::now());
            render_backdrop_scene(
                renderer,
                &mut backdrops,
                &mut tracker,
                &mut reference,
                0,
                content,
            )
            .1
        };
        let start = Instant::now();
        let mut frame = |renderer: &mut VulkanRenderer, content: &BackdropContent, at| {
            backdrops.begin(true, at);
            render_backdrop_scene(
                renderer,
                &mut backdrops,
                &mut tracker,
                &mut target,
                1,
                content,
            )
        };
        let (_, first) = frame(&mut renderer, &content, start);
        assert!(
            nearly_equal(&first, &live(&mut renderer, &content)),
            "{composition:?}: the first capture looks like the live blur"
        );
        let (damaged, idle) = frame(&mut renderer, &content, start);
        assert!(!damaged, "{composition:?}: an unchanged scene stays idle");
        assert_eq!(
            backdrop_region(&idle),
            backdrop_region(&first),
            "{composition:?}: idle"
        );

        content[1].update((16, 16), [0.0, 1.0, 0.0, 1.0]);
        let (_, changed) = frame(&mut renderer, &content, start + blur::REFRESH / 2);
        assert_eq!(
            backdrop_region(&changed),
            backdrop_region(&first),
            "{composition:?}: the capture waits for its refresh"
        );
        let (_, refreshed) = frame(&mut renderer, &content, start + blur::REFRESH);
        assert_eq!(
            backdrop_region(&refreshed),
            backdrop_region(&first),
            "{composition:?}: the refresh starts from the old capture"
        );
        let (_, blended) = frame(&mut renderer, &content, start + blur::REFRESH + blur::FADE);
        let expected = live(&mut renderer, &content);
        assert!(
            !nearly_equal(&backdrop_region(&blended), &backdrop_region(&first)),
            "{composition:?}: the new content shows"
        );
        assert!(
            nearly_equal(&blended, &expected),
            "{composition:?}: the blended capture looks like the live blur"
        );
    }
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn scoped_backdrop_aborts_before_submission_on_partial_damage() {
    let mut renderer = VulkanRenderer::new_offscreen().unwrap();
    let mut backdrops = Backdrops::default();
    let elements: Vec<SceneElement> = backdrops
        .element(
            BackdropKey::TilingPreview,
            rect(8, 4, 16, 16),
            0.0,
            blur_settings(),
            1.0,
        )
        .into_iter()
        .map(SceneElement::from)
        .collect();
    let elements = backdrops.finish(elements, BackdropMode::Scoped, Some(rect(0, 0, 32, 24)));
    let backdrop = backdrop_in(&elements);
    let geometry = backdrop.geometry(1.0.into());
    assert_eq!(geometry, rect(0, 0, 32, 24));
    let mut target: OffscreenBuffer = renderer
        .create_buffer(Fourcc::Argb8888, (32, 24).into())
        .unwrap();
    let before = renderer.submission_id();
    {
        let mut framebuffer = renderer.bind(&mut target).unwrap();
        let mut frame = renderer
            .render(&mut framebuffer, (32, 24).into(), Transform::Normal)
            .unwrap();
        frame
            .clear([0.0, 0.0, 0.0, 1.0].into(), &[rect(0, 0, 32, 24)])
            .unwrap();
        let err = backdrop
            .draw(
                &mut frame,
                backdrop.src(),
                geometry,
                &[rect(0, 0, 4, 4)],
                &[],
            )
            .unwrap_err();
        assert!(matches!(err, floaters_vulkan::Error::PartialBackdrop));
    }
    assert_eq!(
        renderer.submission_id(),
        before,
        "partial backdrop aborts before submitting to the GPU"
    );
    let mut framebuffer = renderer.bind(&mut target).unwrap();
    let mut frame = renderer
        .render(&mut framebuffer, (32, 24).into(), Transform::Normal)
        .unwrap();
    frame
        .clear([0.0, 0.0, 0.0, 1.0].into(), &[rect(0, 0, 32, 24)])
        .unwrap();
    backdrop
        .draw(
            &mut frame,
            backdrop.src(),
            geometry,
            &[Rectangle::from_size(geometry.size)],
            &[],
        )
        .unwrap();
    let _sync = frame.finish().unwrap();
    assert_eq!(renderer.submission_id(), before + 1);
}

#[test]
fn shell_blur_regions_clip_unsigned_requests_before_coordinate_arithmetic() {
    use crate::protocols::shell_surface::Blur;
    let location = (10, -20).into();
    let size = (300, 200).into();
    let region = |x, y, width, height, radius| Blur::Region {
        x,
        y,
        width,
        height,
        radius,
    };
    assert_eq!(
        super::blur_region(
            region(290, 190, u32::MAX, u32::MAX, u32::MAX),
            location,
            size
        ),
        Some((rect(300, 170, 10, 10), 5.0))
    );
    for blur in [
        Blur::Disabled,
        region(u32::MAX, 0, 10, 10, 0),
        region(0, u32::MAX, 10, 10, 0),
        region(0, 0, 0, 10, 0),
    ] {
        assert!(super::blur_region(blur, location, size).is_none());
    }
    assert!(super::blur_region(Blur::Surface, (i32::MAX, 0).into(), size).is_none());
}

#[derive(Clone, Copy)]
struct ToggleStep {
    popup_blur: f32,
    popup_y: i32,
    menu: bool,
    taskbar_blur: bool,
    cover_taskbar: bool,
    window_a_pos: (i32, i32),
    tiling: Option<Rectangle<i32, Physical>>,
}

struct ToggleScene {
    bg_left: SolidColorBuffer,
    bg_right: SolidColorBuffer,
    taskbar: SolidColorBuffer,
    popup: SolidColorBuffer,
    menu: SolidColorBuffer,
    window_a: SolidColorBuffer,
    window_b: SolidColorBuffer,
    blur: floaters_vulkan::BlurSettings,
}

impl ToggleScene {
    fn new() -> Self {
        Self {
            bg_left: SolidColorBuffer::new((160, 200), [0.9, 0.1, 0.1, 1.0]),
            bg_right: SolidColorBuffer::new((160, 200), [0.1, 0.1, 0.9, 1.0]),
            taskbar: SolidColorBuffer::new((320, 24), [0.1, 0.1, 0.1, 0.35]),
            popup: SolidColorBuffer::new((120, 80), [0.15, 0.15, 0.15, 0.45]),
            menu: SolidColorBuffer::new((90, 50), [0.2, 0.2, 0.2, 0.5]),
            window_a: SolidColorBuffer::new((140, 100), [0.1, 0.8, 0.2, 1.0]),
            window_b: SolidColorBuffer::new((100, 80), [0.8, 0.8, 0.1, 1.0]),
            blur: floaters_vulkan::BlurSettings::new(8.0, 3, 1.0, 1.0, [0.0; 3]).unwrap(),
        }
    }

    fn build(
        &self,
        step: ToggleStep,
        backdrops: &mut Backdrops,
        mode: BackdropMode,
        output: Rectangle<i32, Physical>,
    ) -> Vec<SceneElement> {
        let mut elements: Vec<SceneElement> = Vec::new();
        if step.cover_taskbar {
            elements.push(solid(&self.window_b, (0, 150), Kind::Unspecified));
            elements.push(solid(&self.bg_left, (0, 176), Kind::Unspecified));
            elements.push(solid(&self.bg_right, (160, 176), Kind::Unspecified));
        }
        if step.menu {
            elements.push(solid(&self.menu, (90, 110), Kind::Unspecified));
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::Switcher,
                        rect(90, 110, 90, 50),
                        8.0,
                        self.blur,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
        }
        if step.popup_blur > 0.0 {
            elements.push(solid(&self.popup, (10, step.popup_y), Kind::Unspecified));
            if step.popup_blur > 0.02 {
                elements.extend(
                    backdrops
                        .element(
                            BackdropKey::Layer(
                                smithay::reexports::wayland_server::backend::ObjectId::null(),
                            ),
                            rect(10, step.popup_y, 120, 80),
                            10.0,
                            self.blur,
                            step.popup_blur,
                        )
                        .map(SceneElement::from),
                );
            }
        }
        elements.push(solid(&self.taskbar, (0, 176), Kind::Unspecified));
        if step.taskbar_blur {
            elements.extend(
                backdrops
                    .element(
                        BackdropKey::TilingPreview,
                        rect(0, 176, 320, 24),
                        0.0,
                        self.blur,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
        }
        elements.push(solid(&self.window_a, step.window_a_pos, Kind::Unspecified));
        if let Some(tiling) = step.tiling {
            elements.extend(
                backdrops
                    .element(BackdropKey::Switcher, tiling, 0.0, self.blur, 1.0)
                    .map(SceneElement::from),
            );
        }
        elements.push(solid(&self.bg_left, (0, 0), Kind::Unspecified));
        elements.push(solid(&self.bg_right, (160, 0), Kind::Unspecified));
        backdrops.finish(elements, mode, Some(output))
    }
}

fn toggle_steps() -> Vec<ToggleStep> {
    let base = ToggleStep {
        popup_blur: 0.0,
        popup_y: 96,
        menu: false,
        taskbar_blur: true,
        cover_taskbar: false,
        window_a_pos: (20, 20),
        tiling: None,
    };
    vec![
        base,
        base,
        base,
        ToggleStep {
            popup_blur: 0.01,
            popup_y: 104,
            ..base
        },
        ToggleStep {
            popup_blur: 0.2,
            popup_y: 102,
            ..base
        },
        ToggleStep {
            popup_blur: 1.0,
            ..base
        },
        ToggleStep {
            popup_blur: 1.0,
            menu: true,
            ..base
        },
        ToggleStep {
            popup_blur: 1.0,
            menu: true,
            taskbar_blur: false,
            ..base
        },
        ToggleStep {
            popup_blur: 1.0,
            menu: true,
            ..base
        },
        ToggleStep {
            popup_blur: 0.4,
            popup_y: 100,
            ..base
        },
        ToggleStep {
            popup_blur: 0.01,
            popup_y: 104,
            ..base
        },
        base,
        ToggleStep {
            cover_taskbar: true,
            ..base
        },
        base,
        ToggleStep {
            menu: true,
            window_a_pos: (80, 40),
            tiling: Some(rect(0, 0, 160, 176)),
            ..base
        },
        ToggleStep {
            window_a_pos: (80, 40),
            ..base
        },
        ToggleStep {
            popup_blur: 1.0,
            window_a_pos: (80, 40),
            ..base
        },
        ToggleStep {
            window_a_pos: (80, 40),
            ..base
        },
    ]
}

#[test]
#[ignore = "requires a Vulkan device with exportable synchronization"]
fn toggling_blurred_layers_across_multiple_buffers_matches_full_repaints() {
    let steps = toggle_steps();
    let size = (320, 200);
    let output = rect(0, 0, size.0, size.1);
    for composition in [
        floaters_vulkan::Composition::Compute,
        floaters_vulkan::Composition::Graphics,
    ] {
        let mut renderer = VulkanRenderer::new_offscreen_with(composition).unwrap();
        let mode = BackdropMode::of(&renderer);
        let mut buffers: [OffscreenBuffer; 3] = std::array::from_fn(|_| {
            renderer
                .create_buffer(Fourcc::Argb8888, size.into())
                .unwrap()
        });
        let mut ages = [0usize; 3];
        let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
        let mut backdrops = Backdrops::default();
        let scene = ToggleScene::new();

        for (i, &step) in steps.iter().enumerate() {
            let elements = scene.build(step, &mut backdrops, mode, output);
            let slot = i % 3;
            let mut age = ages[slot];
            let mut fb = renderer.bind(&mut buffers[slot]).unwrap();
            let before_sub = renderer.submission_id();
            let had_damage = loop {
                match tracker.render_output(
                    &mut renderer,
                    &mut fb,
                    age,
                    &elements,
                    [0.0, 0.0, 0.0, 1.0],
                ) {
                    Ok(result) => break result.damage.is_some(),
                    Err(smithay::backend::renderer::damage::Error::Rendering(
                        floaters_vulkan::Error::PartialBackdrop,
                    )) if age > 0 => {
                        assert_eq!(renderer.submission_id(), before_sub);
                        age = 0;
                    }
                    Err(err) => panic!("{composition:?} step {i}: {err:?}"),
                }
            };
            drop(fb);
            if had_damage {
                for slot_age in &mut ages {
                    if *slot_age > 0 {
                        *slot_age += 1;
                    }
                }
                ages[slot] = 1;
            }
            let actual = renderer.readback(&buffers[slot]).unwrap();
            let mut reference_buf: OffscreenBuffer = renderer
                .create_buffer(Fourcc::Argb8888, size.into())
                .unwrap();
            let mut fb = renderer.bind(&mut reference_buf).unwrap();
            OutputDamageTracker::new(size, 1.0, Transform::Normal)
                .render_output(&mut renderer, &mut fb, 0, &elements, [0.0, 0.0, 0.0, 1.0])
                .unwrap();
            drop(fb);
            assert!(
                actual == renderer.readback(&reference_buf).unwrap(),
                "{composition:?} step {i}: incremental mismatch (age={age})"
            );
        }
    }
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

    let normal = output_frame_flags(false, false, OutputTransform::Normal);
    assert!(normal.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
    assert!(normal.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));

    let with_drag_icon = output_frame_flags(false, true, OutputTransform::Normal);
    assert!(!with_drag_icon.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
    assert!(with_drag_icon.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));

    let plane_disabled = output_frame_flags(true, false, OutputTransform::Normal);
    assert!(!plane_disabled.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));

    let rotated = output_frame_flags(false, false, OutputTransform::Rotate90);
    assert!(!rotated.intersects(
        FrameFlags::ALLOW_SCANOUT
            | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
            | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY,
    ));
}
