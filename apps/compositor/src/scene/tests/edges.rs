//! Edge fill and cropping while a window changes size.
use super::super::*;
use crate::animation::{MotionElement, VisualRect};
use floaters_core::Rect;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::element::{Element, Kind, texture::TextureBuffer},
    },
    utils::Transform,
};
use std::rc::Rc;

use super::{cropped_quadrants, draw_elements, pixel};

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
