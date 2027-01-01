//! Server-side window decorations: the title bar, the outline, the drop shadow and the rounded
//! clip of a floating window's content.
//!
//! They follow `ThornyUI`'s client-drawn window frame. A floating window has corners of
//! [`WINDOW_RADIUS`] logical pixels: the title bar's texture is transparent outside its top
//! corners, and [`ClippedElement`] cuts the client's content to the same shape at the bottom.
//! Floating and snapped windows draw a hairline outline over their outermost pixels, as wide as
//! `ThornyUI` draws one logical pixel: in whole physical pixels, so it stays sharp. It never
//! reaches past the window onto a neighbouring output. Maximized and fullscreen windows have
//! square corners and no outline.
//!
//! Every element is built in logical pixels at scale 1, like the rest of a window's snapshot.
//! The outline and shadow textures hold physical pixels for the window's output scale and are
//! cut into nine patches, so they keep their shape at any size.
use super::SceneElement;
use crate::{
    config::schema::{Decorations, Scale as OutputScale},
    input::actions::Action,
    outputs::layout::line_width,
    window::title_bar::{self, WINDOW_RADIUS},
};
use floaters_core::{Placement, Rect};
use floaters_vulkan::{VulkanFrame, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Color32F, Frame as _, ImportMem as _,
            element::{Element, Id, Kind, RenderElement, texture::TextureBuffer},
            utils::{CommitCounter, DamageSet, OpaqueRegions},
        },
    },
    utils::{Buffer, Logical, Physical, Rectangle, Scale, Transform},
};
use std::{rc::Rc, sync::Arc};
use thornyui::shape::{RoundedBox, SMOOTH_REACH};

/// How far the drop shadow reaches past a window, in logical pixels.
pub(crate) const SHADOW_REACH: i32 = 20;

/// Whether a window placed like this has rounded corners: only floating windows do, as in
/// `ThornyUI`, where tiled and maximized windows meet their neighbours edge to edge.
pub(crate) fn rounded(placement: Placement) -> bool {
    placement == Placement::Floating
}

/// Whether a window placed like this draws an outline. Maximized and fullscreen windows fill
/// their output, where an outline would only show on the neighbouring one.
pub(crate) fn outlined(placement: Placement) -> bool {
    !matches!(placement, Placement::Maximized | Placement::Fullscreen)
}

type CacheKey = (Rect, bool, Placement, Option<Action>, bool, u64);

/// One window's decoration state and cached elements.
pub(crate) struct Decoration {
    settings: Decorations,
    /// Physical pixels per logical pixel of the window's output.
    scale: OutputScale,
    title: Option<TextureBuffer<VulkanTexture>>,
    /// What the title texture shows, compared before drawing it again.
    title_key: Option<TitleKey>,
    /// Size of the title texture in physical pixels.
    title_pixels: (i32, i32),
    title_generation: u64,
    outline: Outline,
    shadow: Shadow,
    cached: Option<(CacheKey, Vec<Rc<SceneElement>>)>,
}

#[derive(Clone, Debug, PartialEq)]
struct TitleKey {
    title: String,
    size: (u32, u32),
    scale: OutputScale,
    focused: bool,
    hover: Option<Action>,
    maximized: bool,
    rounded: bool,
    fill: [u32; 4],
    icon: Option<usize>,
}

/// The textures of one window's outline and the element state that tracks them.
struct Outline {
    id: Id,
    commit: CommitCounter,
    key: Option<(i32, i32, [u32; 4], bool, OutputScale)>,
    /// Nine-patch ring texture and the side of its corner patches, in physical pixels.
    texture: Option<(VulkanTexture, OutputScale, [u32; 4], i32)>,
}

struct Shadow {
    id: Id,
    commit: CommitCounter,
    key: Option<(i32, i32, bool)>,
    textures: [Option<VulkanTexture>; 2],
}

impl Default for Decoration {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoration {
    pub(crate) fn new() -> Self {
        Self {
            settings: Decorations::default(),
            scale: OutputScale::ONE,
            title: None,
            title_key: None,
            title_pixels: (0, 0),
            title_generation: 0,
            outline: Outline {
                id: Id::new(),
                commit: CommitCounter::default(),
                key: None,
                texture: None,
            },
            shadow: Shadow {
                id: Id::new(),
                commit: CommitCounter::default(),
                key: None,
                textures: [None, None],
            },
            cached: None,
        }
    }

    /// Draws the decorations for an output of `scale` from the next frame on.
    pub(crate) fn set_scale(&mut self, scale: OutputScale) {
        self.scale = scale;
    }

    pub(crate) fn configure(&mut self, settings: Decorations) {
        if self.settings != settings {
            self.settings = settings;
            self.cached = None;
        }
    }

    /// The physical side of the window icon at this decoration's scale.
    pub(crate) fn icon_pixels(&self) -> u32 {
        title_bar::icon_pixels(self.scale.factor())
    }

    /// Appends the title bar, outline and (with `shadows`) drop shadow of a window at `rect`
    /// to `out`, reusing the elements of the last frame while nothing changed.
    #[expect(
        clippy::too_many_arguments,
        reason = "decoration state of one window in one frame"
    )]
    pub(crate) fn push_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        icon: Option<Arc<thornyui::Image>>,
        rect: Rect,
        focused: bool,
        placement: Placement,
        hover: Option<Action>,
        shadows: bool,
        out: &mut Vec<Rc<SceneElement>>,
    ) {
        self.upload_title(renderer, title, icon, rect, focused, placement, hover);
        let key = (
            rect,
            focused,
            placement,
            hover,
            shadows,
            self.title_generation,
        );
        if let Some((cached, elements)) = &self.cached
            && *cached == key
        {
            out.extend(elements.iter().cloned());
            return;
        }
        let built: Vec<Rc<SceneElement>> = self
            .elements_for(renderer, rect, focused, placement, shadows)
            .into_iter()
            .map(Rc::new)
            .collect();
        out.extend(built.iter().cloned());
        self.cached = Some((key, built));
    }

    /// The title bar, outline and (with `shadows`) drop shadow of a window at `rect`, front
    /// to back.
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "decoration state of one window in one frame"
    )]
    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        rect: Rect,
        focused: bool,
        placement: Placement,
        hover: Option<Action>,
        shadows: bool,
    ) -> Vec<SceneElement> {
        self.upload_title(renderer, title, None, rect, focused, placement, hover);
        self.elements_for(renderer, rect, focused, placement, shadows)
    }

    fn elements_for(
        &mut self,
        renderer: &mut VulkanRenderer,
        rect: Rect,
        focused: bool,
        placement: Placement,
        shadows: bool,
    ) -> Vec<SceneElement> {
        let mut elements = Vec::with_capacity(3);
        let (x, y) = (rect.x(), rect.y());
        let (width, height) = (
            i32::try_from(rect.width()).expect("validated width"),
            i32::try_from(rect.height()).expect("validated height"),
        );
        if outlined(placement) {
            elements.push(
                self.outline_element(renderer, rect, focused, placement)
                    .into(),
            );
        }
        if let Some(texture) = &self.title {
            let logical = (width, super::TITLE_HEIGHT.min(height).max(1));
            elements.push(
                super::elements::texture_in(
                    (f64::from(x), f64::from(y)),
                    texture,
                    self.title_pixels,
                    logical,
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        if shadows && placement == Placement::Floating {
            elements.push(self.shadow_element(renderer, rect, focused).into());
        }
        elements
    }

    #[expect(clippy::too_many_arguments, reason = "everything the title bar shows")]
    fn upload_title(
        &mut self,
        renderer: &mut VulkanRenderer,
        title: &str,
        icon: Option<Arc<thornyui::Image>>,
        rect: Rect,
        focused: bool,
        placement: Placement,
        hover: Option<Action>,
    ) {
        let height = u32::try_from(super::TITLE_HEIGHT)
            .expect("positive title height")
            .min(rect.height())
            .max(1);
        let fill = if focused {
            self.settings.title_active
        } else {
            self.settings.title_inactive
        };
        let key = TitleKey {
            title: title.to_owned(),
            size: (rect.width().clamp(1, 4096), height),
            scale: self.scale,
            focused,
            hover,
            maximized: placement == Placement::Maximized,
            rounded: rounded(placement),
            fill: fill.map(f32::to_bits),
            icon: icon.as_ref().map(|icon| Arc::as_ptr(icon) as usize),
        };
        if self.title_key.as_ref() == Some(&key) {
            return;
        }
        let bar = title_bar::TitleBar {
            title,
            width: key.size.0,
            height: key.size.1,
            scale: self.scale.factor(),
            focused,
            hover,
            maximized: key.maximized,
            rounded: key.rounded,
            fill,
            icon,
        };
        let (pixel_width, pixel_height) =
            title_bar::physical_size(bar.width, bar.height, bar.scale);
        let size = (
            i32::try_from(pixel_width).expect("bounded title width"),
            i32::try_from(pixel_height).expect("bounded title height"),
        );
        let pixels = title_bar::pixels(&bar);
        match TextureBuffer::from_memory(
            renderer,
            &pixels,
            Fourcc::Argb8888,
            size,
            false,
            1,
            Transform::Normal,
            None,
        ) {
            Ok(texture) => {
                self.title = Some(texture);
                self.title_key = Some(key);
                self.title_pixels = size;
                self.title_generation = self.title_generation.wrapping_add(1);
            }
            Err(error) => tracing::warn!(?error, "upload the title bar"),
        }
    }

    fn outline_element(
        &mut self,
        renderer: &mut VulkanRenderer,
        rect: Rect,
        focused: bool,
        placement: Placement,
    ) -> OutlineElement {
        let color = if focused {
            self.settings.border_active
        } else {
            self.settings.border_inactive
        };
        let rounded = rounded(placement);
        let bits = color.map(f32::to_bits);
        let size = (
            i32::try_from(rect.width()).expect("validated width"),
            i32::try_from(rect.height()).expect("validated height"),
        );
        let key = (size.0, size.1, bits, rounded, self.scale);
        if self.outline.key != Some(key) {
            self.outline.key = Some(key);
            self.outline.commit.increment();
        }
        let current = self
            .outline
            .texture
            .as_ref()
            .is_some_and(|(_, scale, color, _)| *scale == self.scale && *color == bits);
        if rounded && !current {
            let (pixels, texture_side, corner) = outline_pixels(self.scale.factor(), color);
            let extent = (texture_side, texture_side).into();
            match renderer.import_memory(&pixels, Fourcc::Argb8888, extent, false) {
                Ok(texture) => self.outline.texture = Some((texture, self.scale, bits, corner)),
                Err(error) => tracing::warn!(?error, "upload the window outline"),
            }
        }
        OutlineElement {
            id: self.outline.id.clone(),
            commit: self.outline.commit,
            rect: Rectangle::new((rect.x(), rect.y()).into(), size.into()),
            color: color.into(),
            factor: self.scale.factor(),
            corners: rounded
                .then(|| {
                    self.outline
                        .texture
                        .as_ref()
                        .map(|(texture, _, _, corner)| (texture.clone(), *corner))
                })
                .flatten(),
        }
    }

    pub(crate) fn shadow_element(
        &mut self,
        renderer: &mut VulkanRenderer,
        rect: Rect,
        focused: bool,
    ) -> ShadowElement {
        let size = (
            i32::try_from(rect.width()).expect("validated width"),
            i32::try_from(rect.height()).expect("validated height"),
        );
        let key = (size.0, size.1, focused);
        if self.shadow.key != Some(key) {
            self.shadow.key = Some(key);
            self.shadow.commit.increment();
        }
        let slot = usize::from(focused);
        if self.shadow.textures[slot].is_none() {
            let pixels = shadow_pixels(focused);
            match renderer.import_memory(
                &pixels,
                Fourcc::Argb8888,
                (SHADOW_SIDE, SHADOW_SIDE).into(),
                false,
            ) {
                Ok(texture) => self.shadow.textures[slot] = Some(texture),
                Err(error) => tracing::warn!(?error, "upload the window shadow"),
            }
        }
        ShadowElement {
            id: self.shadow.id.clone(),
            commit: self.shadow.commit,
            rect: Rectangle::new(
                (rect.x() - SHADOW_REACH, rect.y() - SHADOW_REACH).into(),
                (size.0 + 2 * SHADOW_REACH, size.1 + 2 * SHADOW_REACH).into(),
            ),
            texture: self.shadow.textures[slot].clone(),
        }
    }

    /// The drop shadow alone, for tests that check its geometry.
    #[cfg(test)]
    pub(crate) fn shadow_elements(&mut self, rect: Rect, focused: bool) -> Vec<SceneElement> {
        let size = (
            i32::try_from(rect.width()).expect("validated width"),
            i32::try_from(rect.height()).expect("validated height"),
        );
        vec![
            ShadowElement {
                id: self.shadow.id.clone(),
                commit: self.shadow.commit,
                rect: Rectangle::new(
                    (rect.x() - SHADOW_REACH, rect.y() - SHADOW_REACH).into(),
                    (size.0 + 2 * SHADOW_REACH, size.1 + 2 * SHADOW_REACH).into(),
                ),
                texture: self.shadow.textures[usize::from(focused)].clone(),
            }
            .into(),
        ]
    }
}

/// Premultiplied BGRA pixels of `color`, `alpha` covered.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped unit values scale to bytes"
)]
fn premultiplied(color: [f32; 4], alpha: f64) -> [u8; 4] {
    let a = (f64::from(color[3]) * alpha).clamp(0.0, 1.0);
    let channel = |value: f32| (f64::from(value).clamp(0.0, 1.0) * a * 255.0).round() as u8;
    [
        channel(color[2]),
        channel(color[1]),
        channel(color[0]),
        (a * 255.0).round() as u8,
    ]
}

/// The outline's line width in physical pixels at `factor`.
fn outline_width(factor: f64) -> i32 {
    line_width(1.0, factor)
}

/// A rounded outline ring as a nine-patch texture at `factor`: its pixels, its side, and the
/// side of its corner patches, all in physical pixels. The middle row and column hold the
/// straight edges.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the radius of a window at most three times scaled is a small positive length"
)]
fn outline_pixels(factor: f64, color: [f32; 4]) -> (Vec<u8>, i32, i32) {
    let radius = WINDOW_RADIUS * factor as f32;
    let corner = corner_reach(radius);
    let side = corner * 2 + 1;
    let width = outline_width(factor) as f32;
    let window = RoundedBox::new(side as f32, side as f32, radius);
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let (outer, inner) = window.coverage_inside(x as f32 + 0.5, y as f32 + 0.5, width);
            let line = (outer - inner).clamp(0.0, 1.0);
            pixels.extend_from_slice(&premultiplied(color, line.into()));
        }
    }
    (pixels, side, corner)
}

/// Side of the shadow texture: two corner patches and a two-pixel middle strip.
const SHADOW_SIDE: i32 = SHADOW_CORNER * 2 + 2;
/// Side of a shadow corner patch: the reach plus the window's corner.
const SHADOW_CORNER: i32 = SHADOW_REACH + WINDOW_CORNER;
/// How far a window's rounded corner reaches along its edges, in whole logical pixels.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a small positive length, rounded up"
)]
const WINDOW_CORNER: i32 = (WINDOW_RADIUS * SMOOTH_REACH + 0.999) as i32;

/// The drop shadow as a nine-patch texture at scale 1: ten 2-pixel rings of quadratically
/// fading black around a window with rounded corners, which covers the shadow's middle.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "ring alphas are clamped to 0..=1 before conversion to bytes, and sizes are small"
)]
fn shadow_pixels(focused: bool) -> Vec<u8> {
    let strength = if focused { 0.095 } else { 0.045 };
    let side = (SHADOW_SIDE - 2 * SHADOW_REACH) as f32;
    let window = RoundedBox::new(side, side, WINDOW_RADIUS);
    let from_window = |at: i32| (at - SHADOW_REACH) as f32 + 0.5;
    let mut pixels = Vec::with_capacity((SHADOW_SIDE * SHADOW_SIDE * 4) as usize);
    for y in 0..SHADOW_SIDE {
        for x in 0..SHADOW_SIDE {
            let distance = window.distance(from_window(x), from_window(y));
            let alpha = if distance <= 0.0 {
                0.0
            } else {
                let ring = (distance / 2.0).floor();
                strength * (1.0 - ring / 10.0).max(0.0).powi(2)
            };
            pixels.extend_from_slice(&[0, 0, 0, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8]);
        }
    }
    pixels
}

/// A patch of a nine-patch texture and where it lands, relative to the drawn rectangle.
type Patch = (Rectangle<f64, Buffer>, Rectangle<i32, Physical>);

/// The physical rectangles of a nine-patch drawn into `dst`: for each patch, its source in the
/// texture and its target relative to `dst`. `corner` is the side of a corner patch in the
/// texture, `drawn` its side in `dst`, and `middle` the width of the texture's middle strip.
///
/// Where `dst` has no room for whole corners, only their outer parts are drawn, so they meet in the
/// middle at their usual size.
fn nine_patches(
    dst: Rectangle<i32, Physical>,
    corner: i32,
    drawn: (i32, i32),
    middle: i32,
) -> [Patch; 8] {
    let (bw, bh) = (
        drawn.0.clamp(0, dst.size.w / 2),
        drawn.1.clamp(0, dst.size.h / 2),
    );
    let (iw, ih) = ((dst.size.w - bw * 2).max(0), (dst.size.h - bh * 2).max(0));
    let c = f64::from(corner);
    let shown = |length: i32, whole: i32| c * f64::from(length) / f64::from(whole.max(1));
    let (cw, ch) = (shown(bw, drawn.0), shown(bh, drawn.1));
    let side = c * 2.0 + f64::from(middle);
    let (right, bottom) = (side - cw, side - ch);
    // The middle strip is sampled at its center, so stretching it repeats one column or row.
    let (mid, mid_len) = (c + f64::from(middle) / 2.0 - 0.25, 0.5);
    let source = |x: f64, y: f64, w: f64, h: f64| Rectangle::new((x, y).into(), (w, h).into());
    let target = |x: i32, y: i32, w: i32, h: i32| Rectangle::new((x, y).into(), (w, h).into());
    [
        (source(0.0, 0.0, cw, ch), target(0, 0, bw, bh)),
        (
            source(right, 0.0, cw, ch),
            target(dst.size.w - bw, 0, bw, bh),
        ),
        (
            source(0.0, bottom, cw, ch),
            target(0, dst.size.h - bh, bw, bh),
        ),
        (
            source(right, bottom, cw, ch),
            target(dst.size.w - bw, dst.size.h - bh, bw, bh),
        ),
        (source(mid, 0.0, mid_len, ch), target(bw, 0, iw, bh)),
        (
            source(mid, bottom, mid_len, ch),
            target(bw, dst.size.h - bh, iw, bh),
        ),
        (source(0.0, mid, cw, mid_len), target(0, bh, bw, ih)),
        (
            source(right, mid, cw, mid_len),
            target(dst.size.w - bw, bh, bw, ih),
        ),
    ]
}

/// The patch that [`nine_patches`] leaves out, of a texture with one pixel between its corners of
/// `corner` pixels.
fn middle_patch(dst: Rectangle<i32, Physical>, corner: i32) -> Patch {
    let (w, h) = (
        corner.clamp(0, dst.size.w / 2),
        corner.clamp(0, dst.size.h / 2),
    );
    let middle = f64::from(corner) + 0.25;
    (
        Rectangle::new((middle, middle).into(), (0.5, 0.5).into()),
        Rectangle::new(
            (w, h).into(),
            (dst.size.w - 2 * w, dst.size.h - 2 * h).into(),
        ),
    )
}

/// Draws `patches` of `texture` into `dst`, limited to `damage`.
fn draw_patches(
    frame: &mut VulkanFrame<'_, '_>,
    texture: &VulkanTexture,
    dst: Rectangle<i32, Physical>,
    patches: &[Patch],
    damage: &[Rectangle<i32, Physical>],
) -> Result<(), floaters_vulkan::Error> {
    let mut clipped = Vec::with_capacity(damage.len());
    for (source, local) in patches {
        if local.size.w <= 0 || local.size.h <= 0 {
            continue;
        }
        clipped.clear();
        clipped.extend(damage.iter().filter_map(|rect| {
            rect.intersection(*local).map(|mut hit| {
                hit.loc -= local.loc;
                hit
            })
        }));
        if clipped.is_empty() {
            continue;
        }
        let target = Rectangle::new(dst.loc + local.loc, local.size);
        frame.render_texture_from_to(
            texture,
            *source,
            target,
            &clipped,
            &[],
            Transform::Normal,
            1.0,
        )?;
    }
    Ok(())
}

/// Draws `rects`, relative to `dst`, in `color`, limited to `damage`.
fn draw_strips(
    frame: &mut VulkanFrame<'_, '_>,
    dst: Rectangle<i32, Physical>,
    rects: &[Rectangle<i32, Physical>],
    damage: &[Rectangle<i32, Physical>],
    color: Color32F,
) -> Result<(), floaters_vulkan::Error> {
    let mut clipped = Vec::with_capacity(damage.len());
    for local in rects {
        if local.size.w <= 0 || local.size.h <= 0 {
            continue;
        }
        clipped.clear();
        clipped.extend(damage.iter().filter_map(|rect| {
            rect.intersection(*local).map(|mut hit| {
                hit.loc -= local.loc;
                hit
            })
        }));
        if !clipped.is_empty() {
            frame.draw_solid(
                Rectangle::new(dst.loc + local.loc, local.size),
                &clipped,
                color,
            )?;
        }
    }
    Ok(())
}

/// How much `dst` is scaled against the element's logical `rect`.
fn stretch(dst: Rectangle<i32, Physical>, rect: Rectangle<i32, Logical>) -> (f64, f64) {
    (
        f64::from(dst.size.w) / f64::from(rect.size.w.max(1)),
        f64::from(dst.size.h) / f64::from(rect.size.h.max(1)),
    )
}

/// The outline over a window's outermost pixels.
#[derive(Debug)]
pub(crate) struct OutlineElement {
    id: Id,
    commit: CommitCounter,
    /// The window, in logical pixels.
    rect: Rectangle<i32, Logical>,
    color: Color32F,
    /// The scale the corner texture was drawn at.
    factor: f64,
    /// The ring's nine-patch texture and corner patch side, for rounded windows.
    corners: Option<(VulkanTexture, i32)>,
}

impl Element for OutlineElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.commit
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((f64::from(self.rect.size.w), f64::from(self.rect.size.h)).into())
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.rect.to_f64().to_physical(scale).to_i32_round()
    }
    fn alpha(&self) -> f32 {
        self.color.a()
    }
    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for OutlineElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        if dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        let (sx, sy) = stretch(dst, self.rect);
        if let Some((texture, corner)) = &self.corners {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "corner patches are a few dozen pixels"
            )]
            let drawn = (
                (f64::from(*corner) * sx / self.factor).round() as i32,
                (f64::from(*corner) * sy / self.factor).round() as i32,
            );
            let patches = nine_patches(dst, *corner, drawn, 1);
            return draw_patches(frame, texture, dst, &patches, damage);
        }
        let (w, h) = (dst.size.w, dst.size.h);
        let (tw, th) = (outline_width(sx).min(w), outline_width(sy).min(h));
        let strips = [
            Rectangle::new((0, 0).into(), (w, th).into()),
            Rectangle::new((0, h - th).into(), (w, th).into()),
            Rectangle::new((0, th).into(), (tw, h - 2 * th).into()),
            Rectangle::new((w - tw, th).into(), (tw, h - 2 * th).into()),
        ];
        draw_strips(frame, dst, &strips, damage, self.color)
    }
}

/// The drop shadow around a floating window.
#[derive(Debug)]
pub(crate) struct ShadowElement {
    id: Id,
    commit: CommitCounter,
    /// The window expanded by [`SHADOW_REACH`], in logical pixels.
    rect: Rectangle<i32, Logical>,
    texture: Option<VulkanTexture>,
}

impl Element for ShadowElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.commit
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((f64::from(self.rect.size.w), f64::from(self.rect.size.h)).into())
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.rect.to_f64().to_physical(scale).to_i32_round()
    }
    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for ShadowElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        let Some(texture) = &self.texture else {
            return Ok(());
        };
        if dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        let (sx, sy) = stretch(dst, self.rect);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "corner patches are a few dozen pixels"
        )]
        let drawn = (
            (f64::from(SHADOW_CORNER) * sx).round() as i32,
            (f64::from(SHADOW_CORNER) * sy).round() as i32,
        );
        let patches = nine_patches(dst, SHADOW_CORNER, drawn, 2);
        draw_patches(frame, texture, dst, &patches, damage)
    }
}

/// A rounded frame that keeps its corners and the width of its line at any size, in the output's
/// physical pixels.
#[derive(Debug)]
pub(crate) struct FrameElement {
    /// Has to change along with `texture`.
    pub(crate) id: Id,
    pub(crate) rect: Rectangle<i32, Physical>,
    /// The frame around a single pixel, which is stretched in the middle.
    pub(crate) texture: VulkanTexture,
    /// How far its corners reach, as [`corner_reach`] gives it.
    pub(crate) corner: i32,
    /// Whether the middle shows anything.
    pub(crate) filled: bool,
    pub(crate) opacity: f32,
}

/// How many pixels a corner of `radius` pixels reaches along the edges.
#[expect(
    clippy::cast_possible_truncation,
    reason = "corners are a few dozen pixels"
)]
pub(crate) fn corner_reach(radius: f32) -> i32 {
    (radius * SMOOTH_REACH).ceil() as i32
}

impl Element for FrameElement {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((f64::from(self.rect.size.w), f64::from(self.rect.size.h)).into())
    }
    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.rect
    }
    fn alpha(&self) -> f32 {
        self.opacity
    }
    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for FrameElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        if dst.size.w <= 0 || dst.size.h <= 0 {
            return Ok(());
        }
        let drawn = (self.corner, self.corner);
        frame.draw_with_opacity(self.opacity, |frame| {
            let edges = nine_patches(dst, self.corner, drawn, 1);
            draw_patches(frame, &self.texture, dst, &edges, damage)?;
            if self.filled {
                let middle = middle_patch(dst, self.corner);
                draw_patches(frame, &self.texture, dst, &[middle], damage)?;
            }
            Ok(())
        })
    }
}

/// Client content of a floating window, cut to the window's rounded corners.
///
/// It wraps one element of the window's surface tree and knows the whole window, so it clips
/// every subsurface to the same shape wherever the element sits. The corners blend, so the
/// wrapped element is never opaque there, and it is never scanned out directly.
#[derive(Debug)]
pub(crate) struct ClippedElement {
    inner: Box<SceneElement>,
    /// The window, in logical pixels.
    window: Rectangle<i32, Logical>,
}

impl ClippedElement {
    pub(crate) fn new(inner: SceneElement, window: Rect) -> Self {
        Self {
            inner: Box::new(inner),
            window: Rectangle::new(
                (window.x(), window.y()).into(),
                (
                    i32::try_from(window.width()).expect("validated width"),
                    i32::try_from(window.height()).expect("validated height"),
                )
                    .into(),
            ),
        }
    }

    /// The parts of the window that the clip leaves whole: the window without its corner
    /// squares, as one rectangle across and one down, in logical pixels.
    fn solid(&self) -> [Rectangle<i32, Logical>; 2] {
        let r = WINDOW_CORNER
            .min(self.window.size.w / 2)
            .min(self.window.size.h / 2);
        let Rectangle { loc, size } = self.window;
        [
            Rectangle::new((loc.x + r, loc.y).into(), (size.w - 2 * r, size.h).into()),
            Rectangle::new((loc.x, loc.y + r).into(), (size.w, size.h - 2 * r).into()),
        ]
    }
}

impl Element for ClippedElement {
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
    fn location(&self, scale: Scale<f64>) -> smithay::utils::Point<i32, Physical> {
        self.inner.location(scale)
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
    #[expect(
        clippy::float_cmp,
        reason = "window snapshots are queried at exactly scale 1"
    )]
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if scale.x != 1.0 || scale.y != 1.0 {
            return OpaqueRegions::default();
        }
        let origin = self.inner.geometry(scale).loc;
        let solid = self.solid().map(|rect| {
            Rectangle::<i32, Physical>::new(
                (rect.loc.x - origin.x, rect.loc.y - origin.y).into(),
                (rect.size.w, rect.size.h).into(),
            )
        });
        self.inner
            .opaque_regions(scale)
            .iter()
            .flat_map(|region| solid.iter().filter_map(|part| region.intersection(*part)))
            .collect()
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<VulkanRenderer> for ClippedElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        let geometry = self.inner.geometry(Scale::from(1.0));
        if geometry.size.w <= 0 || geometry.size.h <= 0 {
            return Ok(());
        }
        let sx = f64::from(dst.size.w) / f64::from(geometry.size.w);
        let sy = f64::from(dst.size.h) / f64::from(geometry.size.h);
        let window = self.window;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "window corners lie within a few output sizes of the element"
        )]
        let at = |logical: i32, from: i32, scale: f64, start: i32| {
            start + (f64::from(logical - from) * scale).round() as i32
        };
        let left = at(window.loc.x, geometry.loc.x, sx, dst.loc.x);
        let top = at(window.loc.y, geometry.loc.y, sy, dst.loc.y);
        let right = at(window.loc.x + window.size.w, geometry.loc.x, sx, dst.loc.x);
        let bottom = at(window.loc.y + window.size.h, geometry.loc.y, sy, dst.loc.y);
        let clip = Rectangle::new((left, top).into(), (right - left, bottom - top).into());
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the radius is a few dozen pixels"
        )]
        let radius = (f64::from(WINDOW_RADIUS) * sx.min(sy)) as f32;
        frame.draw_with_rounded_clip(clip, radius.max(0.0), |frame| {
            self.inner.draw(frame, src, dst, damage, opaque)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outline_ring_is_a_line_wide_with_clear_corners_and_middle() {
        let color = [0.5, 0.5, 0.5, 1.0];
        for factor in [1.0, 1.5, 2.0] {
            let (pixels, side, corner) = outline_pixels(factor, color);
            let alpha = |x: i32, y: i32| pixels[usize::try_from((y * side + x) * 4 + 3).unwrap()];
            let width = outline_width(factor);
            assert_eq!(side, corner * 2 + 1);
            // The middle column is the straight edge: solid for one line, clear inside.
            assert_eq!(alpha(corner, 0), 255, "at {factor}");
            assert_eq!(alpha(corner, width - 1), 255, "at {factor}");
            assert_eq!(alpha(corner, width), 0, "at {factor}");
            assert_eq!(alpha(corner, corner), 0, "at {factor}");
            // The very corner is outside the curve.
            assert_eq!(alpha(0, 0), 0, "at {factor}");
        }
    }

    #[test]
    fn the_shadow_hugs_the_rounded_corner() {
        let pixels = shadow_pixels(true);
        let alpha =
            |x: i32, y: i32| pixels[usize::try_from((y * SHADOW_SIDE + x) * 4 + 3).unwrap()];
        // Just outside the straight edge the shadow is strongest; inside the window it is clear.
        assert!(alpha(SHADOW_CORNER, SHADOW_REACH - 1) > 0);
        assert_eq!(alpha(SHADOW_CORNER, SHADOW_REACH + 1), 0);
        // The square corner of the window, outside the curve, is shaded.
        assert!(alpha(SHADOW_REACH, SHADOW_REACH) > 0);
        // It fades out by the edge of the texture.
        assert_eq!(alpha(0, SHADOW_CORNER), 0);
    }

    #[test]
    fn corners_without_room_are_cut_in_the_middle_and_not_squeezed() {
        let patches = nine_patches(
            Rectangle::new((0, 0).into(), (60, 200).into()),
            36,
            (36, 36),
            2,
        );
        let (source, target) = patches[0];
        assert_eq!(source, Rectangle::from_size((30.0, 36.0).into()));
        assert_eq!(target, Rectangle::from_size((30, 36).into()));
        let (source, target) = patches[3];
        assert_eq!(
            source,
            Rectangle::new((44.0, 38.0).into(), (30.0, 36.0).into())
        );
        assert_eq!(target, Rectangle::new((30, 164).into(), (30, 36).into()));
    }

    #[test]
    fn nine_patches_tile_the_target() {
        let dst = Rectangle::new((10, 20).into(), (100, 50).into());
        let patches = nine_patches(dst, 15, (15, 15), 1);
        let area: i32 = patches
            .iter()
            .map(|(_, rect)| rect.size.w * rect.size.h)
            .sum();
        // Everything but the middle, which the window covers.
        assert_eq!(area, 100 * 50 - 70 * 20);
        let (_, middle) = middle_patch(dst, 15);
        assert_eq!(middle, Rectangle::new((15, 15).into(), (70, 20).into()));
    }
}
