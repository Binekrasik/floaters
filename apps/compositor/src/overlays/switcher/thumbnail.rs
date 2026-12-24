//! Live window thumbnails, cropped to their slot with the renderer's rounded clip.
use crate::{
    animation::{MotionElement, VisualRect},
    scene::{SceneElement, SurfaceBuffer},
    state::ManagedWindow,
};
use floaters_core::{Rect, WindowId, WindowManager};
use floaters_vulkan::{Error, VulkanRenderer};
use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, utils::CropRenderElement},
        utils::{CommitCounter, DamageSet},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Physical, Rectangle, Scale, Transform},
};
use std::collections::HashMap;

/// Element IDs of a live thumbnail set, kept across frames so damage tracking follows them.
pub(crate) type ThumbnailIds = HashMap<(WindowId, Id), Id>;

/// Shrinks everything around a fixed point, for a thumbnail on a pressed card.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shrink {
    /// The point that stays put, in output-global coordinates.
    pub(crate) centre: (f64, f64),
    /// Resulting size relative to the original, in 0 to 1.
    pub(crate) scale: f64,
}

impl Shrink {
    fn apply(self, rect: VisualRect) -> VisualRect {
        VisualRect {
            x: self.centre.0 + (rect.x - self.centre.0) * self.scale,
            y: self.centre.1 + (rect.y - self.centre.1) * self.scale,
            w: rect.w * self.scale,
            h: rect.h * self.scale,
            opacity: rect.opacity,
        }
    }
}

/// Draws `id`'s live image, aspect-preserved inside `slot`, in output-global coordinates, then
/// shrunk by `shrink`.
///
/// Moves the element IDs it reuses from `previous` to `next`, and does nothing for an unknown
/// window. Elements append in front-to-back order with `surfaces` and `buffers` kept in step.
#[expect(
    clippy::too_many_arguments,
    reason = "appends to the three parallel scene lists built by the caller"
)]
pub(crate) fn push_live_thumbnail(
    renderer: &mut VulkanRenderer,
    policy: &WindowManager,
    windows: &mut HashMap<WindowId, ManagedWindow>,
    id: WindowId,
    slot: Rect,
    shrink: Option<Shrink>,
    origin: (i32, i32),
    opacity: f32,
    previous: &mut ThumbnailIds,
    next: &mut ThumbnailIds,
    elements: &mut Vec<SceneElement>,
    surfaces: &mut Vec<WlSurface>,
    buffers: &mut Vec<SurfaceBuffer>,
) {
    let Some(window) = policy.window(id) else {
        return;
    };
    let Some(managed) = windows.get_mut(&id) else {
        return;
    };
    let generated;
    let snapshot = if managed.snapshot.rect.is_some() && policy.is_visible(id) {
        &managed.snapshot
    } else {
        generated =
            crate::scene::window_snapshot(renderer, managed, window, None, false, None, true);
        &generated
    };
    let source = snapshot.rect.expect("live snapshot bounds");
    let fitted = super::visuals::fit(source, slot);
    let target = shrink
        .map_or(fitted, |shrink| shrink.apply(fitted))
        .rounded_rect()
        .expect("preview fits inside the panel");
    let crop = Rectangle::new(
        (target.x() - origin.0, target.y() - origin.1).into(),
        (
            i32::try_from(target.width()).expect("bounded preview width"),
            i32::try_from(target.height()).expect("bounded preview height"),
        )
            .into(),
    );
    for element in &snapshot.elements {
        let key = (id, element.id().clone());
        let reused = previous.remove(&key).unwrap_or_else(Id::new);
        next.insert(key, reused.clone());
        let element =
            MotionElement::new(std::rc::Rc::clone(element), source, target.into(), origin)
                .with_id(reused);
        if let Some(element) = RoundedPreview::new(element, crop) {
            elements.push(element.with_opacity(opacity).into());
        }
    }
    buffers.extend(snapshot.buffers.iter().cloned());
    surfaces.push(managed.surface.wl_surface().clone());
}

/// Corner radius of a thumbnail, in logical pixels.
const RADIUS: f64 = 4.0;

/// A window image cropped to its preview rectangle, with rounded corners.
#[derive(Debug)]
pub(crate) struct RoundedPreview {
    inner: CropRenderElement<MotionElement>,
    opacity: f32,
    /// The rounded rectangle to clip to, instead of the image's own.
    clip: Option<RoundedClip>,
}

/// A rounded rectangle in the output's physical pixels.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RoundedClip {
    pub(crate) region: Rectangle<i32, Physical>,
    pub(crate) radius: f32,
}

impl RoundedPreview {
    pub(crate) fn new(inner: MotionElement, bounds: Rectangle<i32, Physical>) -> Option<Self> {
        Some(Self {
            inner: CropRenderElement::from_element(inner, 1.0, bounds)?,
            opacity: 1.0,
            clip: None,
        })
    }
}

impl RoundedPreview {
    /// Rounds the corners of `clip` instead of the thumbnail's, for one that is part of a
    /// larger picture.
    pub(crate) fn clipped_to(mut self, clip: RoundedClip) -> Self {
        self.clip = Some(clip);
        self
    }

    /// Draws the thumbnail at `opacity`, in 0 to 1, for a surface in transition.
    pub(crate) fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }
}

impl Element for RoundedPreview {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha() * self.opacity
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<VulkanRenderer> for RoundedPreview {
    fn draw(
        &self,
        frame: &mut <VulkanRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), Error> {
        // `dst` is the preview in frame pixels, so the clip follows the output's scale.
        let logical = self.inner.geometry(Scale::from(1.0));
        if logical.size.w <= 0 || dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the radius is a few pixels"
        )]
        let own = RoundedClip {
            region: dst,
            radius: (RADIUS * f64::from(dst.size.w) / f64::from(logical.size.w)) as f32,
        };
        let clip = self.clip.unwrap_or(own);
        frame.draw_with_rounded_clip(clip.region, clip.radius, |frame| {
            frame.draw_with_opacity(self.opacity, |frame| {
                self.inner.draw(frame, src, dst, damage, &[])
            })
        })
    }
}
