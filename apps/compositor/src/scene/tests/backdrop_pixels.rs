//! Backdrop frames compared pixel by pixel with a full repaint.
use super::super::*;
use floaters_vulkan::OffscreenBuffer;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Frame, Offscreen, Renderer,
            element::{Element, Kind, RenderElement, solid::SolidColorBuffer},
        },
    },
    utils::{Rectangle, Transform},
};

use super::backdrop_damage::{backdrop_in, blur_settings, rect, solid};
use blur::{BackdropKey, BackdropMode, Backdrops};
use smithay::{backend::renderer::damage::OutputDamageTracker, utils::Physical};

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
        super::super::elements::blur_region(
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
        assert!(super::super::elements::blur_region(blur, location, size).is_none());
    }
    assert!(
        super::super::elements::blur_region(Blur::Surface, (i32::MAX, 0).into(), size).is_none()
    );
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
