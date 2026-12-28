//! Shadows, borders and what a moving window hides.
use super::super::*;
use crate::animation::{MotionElement, VisualRect};
use floaters_core::{Placement, Rect};
use floaters_vulkan::OffscreenBuffer;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Offscreen,
            element::{Element, Kind, solid::SolidColorBuffer},
        },
    },
    utils::{Rectangle, Transform},
};
use std::rc::Rc;

use super::{draw_elements, pixel};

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
            // The window is small enough that its corners reach the middle of each edge.
            assert!(
                top[0].abs_diff(left[0]) <= 1,
                "shadow strength on each edge at {distance}: {} and {}",
                top[0],
                left[0]
            );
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
