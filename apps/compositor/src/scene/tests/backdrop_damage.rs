//! Which frames sample, reuse or repaint a backdrop.
use super::super::*;
use crate::animation::{MotionElement, VisualRect};
use floaters_core::Rect;
use smithay::{
    backend::renderer::element::{Element, Kind, solid::SolidColorBuffer},
    utils::{Rectangle, Transform},
};
use std::rc::Rc;

use blur::{BackdropKey, BackdropMode, Backdrops};
use smithay::{backend::renderer::damage::OutputDamageTracker, utils::Physical};

/// Blur whose reach, 9 physical pixels, keeps the sample area inside [`BlurScene`]'s output.
pub(super) fn blur_settings() -> floaters_vulkan::BlurSettings {
    floaters_vulkan::BlurSettings::new(4.0, 2, 1.0, 1.0, [0.0; 3]).unwrap()
}

pub(super) fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

pub(super) fn solid(buffer: &SolidColorBuffer, location: (i32, i32), kind: Kind) -> SceneElement {
    SolidColorRenderElement::from_buffer(buffer, location, 1.0, 1.0, kind).into()
}

fn covered(damage: &[Rectangle<i32, Physical>], area: Rectangle<i32, Physical>) -> bool {
    Rectangle::subtract_rects_many([area], damage.iter().copied()).is_empty()
}

pub(super) fn backdrop_in(elements: &[SceneElement]) -> &blur::BackdropElement {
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
fn a_frame_never_asks_for_more_backdrops_than_the_renderer_accepts() {
    let area = Rect::new(0, 0, 2000, 100).unwrap();
    let output = Some(rect(0, 0, 2000, 100));
    let requested = floaters_vulkan::MAX_BACKDROPS + 10;
    let mut policy = floaters_core::WindowManager::new(requested);
    policy.add_output(floaters_core::OutputId(1), area).unwrap();
    for mode in [BackdropMode::Scoped, BackdropMode::FullDamage] {
        let mut backdrops = Backdrops::default();
        let elements: Vec<SceneElement> = (0..requested)
            .map(|index| {
                let window = policy
                    .create_window(floaters_core::OutputId(1), policy.workspace(), area)
                    .unwrap();
                let x = i32::try_from(index).unwrap() * 25;
                backdrops
                    .element(
                        BackdropKey::OverviewCard(window),
                        rect(x, 10, 20, 20),
                        0.0,
                        blur_settings(),
                        1.0,
                    )
                    .unwrap()
                    .into()
            })
            .collect();
        let front: Vec<_> = elements
            .iter()
            .take(floaters_vulkan::MAX_BACKDROPS)
            .map(|element| element.id().clone())
            .collect();
        let kept: Vec<_> = backdrops
            .finish(elements, mode, output)
            .iter()
            .map(|element| element.id().clone())
            .filter(|id| front.contains(id))
            .collect();
        assert_eq!(kept, front, "{mode:?} keeps the ones in front");
        assert_eq!(
            backdrops.tracked(),
            floaters_vulkan::MAX_BACKDROPS,
            "{mode:?} forgets the others"
        );
        policy = floaters_core::WindowManager::new(requested);
        policy.add_output(floaters_core::OutputId(1), area).unwrap();
    }
}
