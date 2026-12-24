//! The overview's render elements.
//!
//! Windows on their cards aren't drawn here: the scene draws them as always, at the place
//! [`Overview::place`] gives. This adds what is behind them: the workspace strip, the cards'
//! headers and highlights, and the material over the desktop. A strip that stays up while the
//! overview closes goes in front of the windows instead.
use super::{
    HEADER_HEIGHT, Hit, Overview,
    layout::{LABEL_HEIGHT, Slot, between},
    material::{Area, Material},
};
use crate::{
    animation::{MotionElement, VisualRect, WorkspaceSlide},
    config::schema::Scale,
    outputs::layout::ScenePlacement,
    overlays::switcher::thumbnail::{RoundedClip, RoundedPreview},
    protocols::layers::Layer,
    scene::{
        SceneElement, SurfaceBuffer,
        blur::{BackdropKey, Backdrops},
        retain_buffers, surface_elements, window_snapshot,
    },
    state::ManagedWindow,
    window::title_bar::{self, Painter},
};
use floaters_core::{OutputId, Rect, WindowId, WindowManager, WorkspaceId};
use floaters_ui::acrylic::DARK_EDGE;
use floaters_vulkan::{BlurSettings, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::element::{
            Element, Id, Kind,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            texture::{TextureBuffer, TextureRenderElement},
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Physical, Rectangle, Transform},
};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::Instant,
};
use thornyui::{Bounds, Glyph, Image, Quad, Rgba, Scene, rgba, theme};

/// Fill of a miniature without a wallpaper.
const MINIATURE_FILL: [f32; 4] = [0.14, 0.14, 0.14, 1.0];
const CARD_RADIUS: f32 = 10.0;
const MINIATURE_RADIUS: f32 = 6.0;
/// Width of the outline around the selected card and the current workspace.
const OUTLINE: f32 = 2.0;

/// Everything on the desktop that the overview shows on one output.
pub(crate) struct View<'a> {
    pub(crate) policy: &'a WindowManager,
    pub(crate) windows: &'a mut HashMap<WindowId, ManagedWindow>,
    pub(crate) layers: &'a [Layer],
    pub(crate) slide: &'a WorkspaceSlide,
    pub(crate) output: OutputId,
    pub(crate) placement: ScenePlacement,
    /// How the desktop behind the material blurs, or `None` with blur turned off.
    pub(crate) blur: Option<BlurSettings>,
    pub(crate) now: Instant,
}
impl View<'_> {
    /// `rect` relative to the output's corner, its edges on whole logical pixels.
    fn local(&self, rect: VisualRect) -> Rectangle<i32, Physical> {
        let (x, y) = (
            rect.x - f64::from(self.placement.origin.0),
            rect.y - f64::from(self.placement.origin.1),
        );
        Rectangle::<f64, Physical>::from_extremities((x, y), (x + rect.w, y + rect.h))
            .to_i32_round()
    }
}

/// Elements front to back, with the surfaces they show and the
/// guards of those surfaces' buffers.
type Layered = (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>);

/// Which picture of an output a texture holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Part {
    Header(WindowId),
    Highlight(WindowId),
    Label(WorkspaceId),
    /// The outline around the current workspace's miniature.
    Current,
    /// The highlight over the miniature being pointed at.
    Pointed,
    Button,
}

/// What a picture shows; a change draws it again.
#[derive(Clone, Debug, PartialEq)]
enum Picture {
    Header {
        title: String,
        icon: Option<Icon>,
        /// Whether the close button shows, and whether it is pointed at.
        close: Option<bool>,
    },
    Highlight {
        /// The color of the outline around the selected card.
        outline: Option<Rgba>,
        pointed: bool,
    },
    Label {
        number: usize,
    },
    Current {
        outline: Rgba,
    },
    Pointed,
    Button {
        pointed: bool,
    },
}

#[derive(Clone, Debug)]
struct Icon(Arc<Image>);
impl PartialEq for Icon {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

struct Painted {
    picture: Picture,
    /// Logical size it was drawn for.
    size: (u32, u32),
    scale: Scale,
    texture: TextureBuffer<VulkanTexture>,
    pixels: (u32, u32),
}

/// What an element of a miniature belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Owner {
    Window(WindowId),
    Wallpaper(WorkspaceId),
    Fill(WorkspaceId),
}

#[derive(Default)]
struct OutputVisuals {
    pictures: HashMap<Part, Painted>,
    /// Parts the last frame drew; the others' textures are dropped.
    drawn: HashSet<Part>,
    /// Miniatures show the same surfaces as the desktop, so their elements need their own IDs,
    /// which stay the same from frame to frame for damage tracking.
    miniature_ids: HashMap<(Owner, Id), Id>,
    material: Option<Material>,
    strip_edge: SolidColorBuffer,
    miniature_fill: SolidColorBuffer,
}

#[derive(Default)]
pub(super) struct Visuals {
    outputs: HashMap<OutputId, OutputVisuals>,
}

/// A whole logical length of at least one pixel.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "lengths on an output are far below u32::MAX and clamped positive"
)]
fn whole(length: f64) -> u32 {
    length.round().clamp(1.0, 16_384.0) as u32
}

#[expect(
    clippy::cast_precision_loss,
    reason = "picture sizes are far below f32's exact integer range"
)]
fn paint(picture: &Picture, (width, height): (u32, u32), painter: &mut Painter, scene: &mut Scene) {
    let theme = painter.theme().clone();
    let all = Bounds::new(0.0, 0.0, width as f32, height as f32);
    match picture {
        Picture::Header { title, icon, close } => {
            let side = all.height;
            let mut x = 4.0;
            if let Some(Icon(icon)) = icon {
                const ICON: u32 = 16;
                thornyui::controls::app_icon(
                    scene,
                    icon,
                    Bounds::new(x, 0.0, ICON as f32, side),
                    ICON,
                );
                x += ICON as f32 + 8.0;
            }
            let end = all.width - side;
            painter.line(
                scene,
                title,
                Bounds::new(x, 0.0, end - 4.0 - x, side),
                theme::TEXT_CONTROL,
                false,
                theme.text_primary,
            );
            if let Some(pointed) = close {
                let cell = Bounds::new(end, 0.0, side, side);
                if *pointed {
                    scene.quad(Quad::filled(cell, theme.destructive).rounded(MINIATURE_RADIUS));
                }
                painter.glyph(scene, Glyph::Close, cell, theme.text_primary);
            }
        }
        Picture::Highlight { outline, pointed } => {
            let fill = if *pointed {
                theme.selected
            } else {
                theme.hover
            };
            let mut quad = Quad::filled(all, fill).rounded(CARD_RADIUS);
            if let Some(color) = outline {
                quad = quad.border(OUTLINE, *color);
            }
            scene.quad(quad);
        }
        Picture::Label { number } => painter.line(
            scene,
            &format!("Workspace {number}"),
            all,
            theme::TEXT_CAPTION,
            true,
            theme.text_primary,
        ),
        Picture::Current { outline } => scene.quad(
            Quad::filled(all, Rgba::TRANSPARENT)
                .rounded(MINIATURE_RADIUS + OUTLINE)
                .border(OUTLINE, *outline),
        ),
        Picture::Pointed => scene.quad(Quad::filled(all, theme.selected).rounded(MINIATURE_RADIUS)),
        Picture::Button { pointed } => {
            let fill = if *pointed {
                theme.selected
            } else {
                theme.hover
            };
            scene.quad(Quad::filled(all, fill).rounded(MINIATURE_RADIUS));
            painter.glyph(scene, Glyph::Plus, all, theme.text_primary);
        }
    }
}

impl OutputVisuals {
    /// Covers `region` of the output with the material at `opacity`, over the blurred desktop.
    #[expect(
        clippy::too_many_arguments,
        reason = "one area of the material and the lists it is added to"
    )]
    fn push_material(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &View<'_>,
        backdrops: &mut Backdrops,
        area: Area,
        region: Rectangle<i32, Physical>,
        opacity: f32,
        elements: &mut Vec<SceneElement>,
    ) {
        if let Some(material) =
            Material::at_scale(&mut self.material, renderer, view.placement.scale)
        {
            material.cover(renderer, area, region, opacity, elements);
        }
        let key = match area {
            Area::Backdrop => BackdropKey::Overview,
            Area::Strip => BackdropKey::OverviewStrip,
        };
        if let Some(settings) = view.blur {
            elements.extend(
                backdrops
                    .element(key, region, 0.0, settings, opacity)
                    .map(SceneElement::from),
            );
        }
    }

    /// `picture` stretched over `rect` at `opacity`, drawn again only when it, its scale or
    /// `size`, the logical size to draw it for, changed.
    #[expect(
        clippy::too_many_arguments,
        reason = "one picture's content and where and how it shows"
    )]
    fn picture(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &View<'_>,
        part: Part,
        picture: Picture,
        rect: VisualRect,
        size: (f64, f64),
        opacity: f64,
    ) -> Option<SceneElement> {
        let size = (whole(size.0), whole(size.1));
        let scale = view.placement.scale;
        let current = self.pictures.get(&part).is_some_and(|painted| {
            painted.picture == picture && painted.size == size && painted.scale == scale
        });
        if !current {
            let pixels = title_bar::physical_size(size.0, size.1, scale.factor());
            let data = title_bar::paint(size.0, size.1, scale.factor(), |painter, scene| {
                paint(&picture, size, painter, scene);
            });
            match TextureBuffer::from_memory(
                renderer,
                &data,
                Fourcc::Argb8888,
                (i32::try_from(pixels.0).ok()?, i32::try_from(pixels.1).ok()?),
                false,
                1,
                Transform::Normal,
                None,
            ) {
                Ok(texture) => {
                    let painted = Painted {
                        picture,
                        size,
                        scale,
                        texture,
                        pixels,
                    };
                    self.pictures.insert(part, painted);
                }
                Err(error) => {
                    tracing::warn!(?error, "upload a picture of the overview");
                    return None;
                }
            }
        }
        self.drawn.insert(part);
        let painted = self.pictures.get(&part)?;
        let local = view.local(rect);
        #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
        let opacity = opacity.clamp(0.0, 1.0) as f32;
        Some(
            TextureRenderElement::from_texture_buffer(
                local.loc.to_f64(),
                &painted.texture,
                Some(opacity),
                Some(Rectangle::from_size(
                    (f64::from(painted.pixels.0), f64::from(painted.pixels.1)).into(),
                )),
                Some((local.size.w, local.size.h).into()),
                Kind::Unspecified,
            )
            .into(),
        )
    }

    /// Draws `elements`, laid out for `source` on the desktop, at `target` in a miniature whose
    /// card is `card`.
    #[expect(
        clippy::too_many_arguments,
        reason = "one picture's source, target and clip, and the lists it is added to"
    )]
    fn push_miniature<'a>(
        &mut self,
        view: &View<'_>,
        owner: Owner,
        elements: impl Iterator<Item = &'a Rc<SceneElement>>,
        source: Rect,
        target: VisualRect,
        card: Rectangle<i32, Physical>,
        next_ids: &mut HashMap<(Owner, Id), Id>,
        out: &mut Vec<SceneElement>,
    ) {
        let clip = RoundedClip {
            region: view.placement.rect(card),
            #[expect(clippy::cast_possible_truncation, reason = "scales are at most 3")]
            radius: MINIATURE_RADIUS * view.placement.scale.factor() as f32,
        };
        for element in elements {
            let key = (owner, element.id().clone());
            let id = self.miniature_ids.remove(&key).unwrap_or_else(Id::new);
            next_ids.insert(key, id.clone());
            let element =
                MotionElement::new(Rc::clone(element), source, target, view.placement.origin)
                    .with_id(id);
            if let Some(element) = RoundedPreview::new(element, card) {
                out.push(element.clipped_to(clip).into());
            }
        }
    }
}

/// `rect` on the desktop area `from`, scaled into `card`.
fn scaled_into(card: VisualRect, from: Rect, rect: Rect) -> VisualRect {
    let (from, rect) = (VisualRect::from(from), VisualRect::from(rect));
    let scale = card.w / from.w;
    VisualRect {
        x: card.x + (rect.x - from.x) * scale,
        y: card.y + (rect.y - from.y) * scale,
        w: rect.w * scale,
        h: rect.h * scale,
        opacity: 1.0,
    }
}

impl Overview {
    /// What the overview draws in front of the windows and panels of `view`, which is only a
    /// strip that stays while the rest closes.
    pub(crate) fn front_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &mut View<'_>,
        backdrops: &mut Backdrops,
    ) -> Layered {
        let mut layered = Layered::default();
        let visuals = self.visuals.outputs.entry(view.output).or_default();
        visuals.drawn.clear();
        if self.strip_is_held(view.now) {
            self.with_visuals(view.output, |overview, visuals| {
                overview.push_strip(renderer, visuals, view, backdrops, &mut layered);
            });
        }
        layered
    }

    /// What the overview draws behind the windows of `view` and in front of the desktop. Call
    /// after [`Self::front_elements`].
    pub(crate) fn back_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &mut View<'_>,
        backdrops: &mut Backdrops,
    ) -> Layered {
        let mut layered = Layered::default();
        let progress = self.progress(view.now);
        self.with_visuals(view.output, |overview, visuals| {
            if progress > 0.0 {
                if !overview.strip_is_held(view.now) {
                    overview.push_strip(renderer, visuals, view, backdrops, &mut layered);
                }
                let elements = &mut layered.0;
                overview.push_headers(renderer, visuals, view, progress, elements);
                overview.push_highlights(renderer, visuals, view, progress, elements);
                if let Some(bounds) = view.policy.output_bounds(view.output) {
                    let all = view.local(bounds.into());
                    #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
                    let opacity = progress as f32;
                    visuals.push_material(
                        renderer,
                        view,
                        backdrops,
                        Area::Backdrop,
                        all,
                        opacity,
                        elements,
                    );
                }
            }
            let OutputVisuals {
                pictures, drawn, ..
            } = visuals;
            pictures.retain(|part, _| drawn.contains(part));
        });
        layered
    }

    /// Runs `draw` with the textures of `output`, which it may change while it reads the rest.
    fn with_visuals(&mut self, output: OutputId, draw: impl FnOnce(&Self, &mut OutputVisuals)) {
        let mut visuals = self.visuals.outputs.remove(&output).unwrap_or_default();
        draw(self, &mut visuals);
        self.visuals.outputs.insert(output, visuals);
    }

    fn push_highlights(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &View<'_>,
        progress: f64,
        elements: &mut Vec<SceneElement>,
    ) {
        let pointed = self.hover.and_then(Hit::window);
        for (id, slot, _) in self.visible_cards(view) {
            let selected = self.selected == Some(id);
            if !selected && pointed != Some(id) {
                continue;
            }
            let picture = Picture::Highlight {
                outline: selected.then_some(self.accent.color),
                pointed: pointed == Some(id),
            };
            elements.extend(visuals.picture(
                renderer,
                view,
                Part::Highlight(id),
                picture,
                slot.frame,
                (slot.frame.w, slot.frame.h),
                progress,
            ));
        }
    }

    /// The cards of `view`'s output whose workspace is in view, moved along with it, and the
    /// width their final slot has.
    fn visible_cards(&self, view: &View<'_>) -> Vec<(WindowId, Slot, f64)> {
        let width = view
            .policy
            .output_bounds(view.output)
            .map_or(0.0, |bounds| f64::from(bounds.width()));
        self.order
            .iter()
            .filter_map(|id| {
                let card = self.cards.get(id)?;
                if card.output != view.output {
                    return None;
                }
                let shift = view.slide.displacement(card.workspace, view.now)? * width;
                let mut slot = card.slot(view.now);
                slot.frame.x += shift;
                slot.preview.x += shift;
                Some((*id, slot, card.slot.header().w))
            })
            .collect()
    }

    fn push_headers(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &View<'_>,
        progress: f64,
        elements: &mut Vec<SceneElement>,
    ) {
        for (id, slot, width) in self.visible_cards(view) {
            let Some(managed) = view.windows.get(&id) else {
                continue;
            };
            let close = match self.hover {
                Some(Hit::Close(pointed)) if pointed == id => Some(true),
                Some(Hit::Window(pointed)) if pointed == id => Some(false),
                _ => None,
            };
            let picture = Picture::Header {
                title: managed.surface.metadata().0,
                icon: crate::scene::title_bar_icon(managed).map(Icon),
                close,
            };
            // Drawn at its final width, so gliding cards don't draw their text every frame.
            let header = VisualRect {
                w: width,
                ..slot.header()
            };
            elements.extend(visuals.picture(
                renderer,
                view,
                Part::Header(id),
                picture,
                header,
                (width, HEADER_HEIGHT),
                progress,
            ));
        }
    }

    fn push_strip(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &mut View<'_>,
        backdrops: &mut Backdrops,
        layered: &mut Layered,
    ) {
        let (Some(strip), Some(bounds)) = (
            self.strips.get(&view.output),
            view.policy.output_bounds(view.output),
        ) else {
            return;
        };
        let now = view.now;
        let progress = self.strip_progress(now);
        let area = strip.strip.area(progress);
        let output = VisualRect::from(bounds);
        let shows = |card: VisualRect| card.x < output.x + output.w && card.x + card.w > output.x;
        let cards: Vec<_> = strip
            .miniatures
            .iter()
            .map(|(id, place)| (*id, strip.miniature(place, progress, now)))
            .collect();
        let button = strip.button(progress, now);

        layered
            .0
            .extend(self.current_outline(renderer, visuals, view, &cards, button));
        if shows(button) {
            let picture = Picture::Button {
                pointed: self.hover == Some(Hit::NewWorkspace),
            };
            layered.0.extend(visuals.picture(
                renderer,
                view,
                Part::Button,
                picture,
                button,
                (button.w, button.h),
                1.0,
            ));
        }
        let mut next_ids = HashMap::new();
        for (index, (workspace, card)) in cards.iter().enumerate() {
            if !shows(*card) {
                continue;
            }
            let label = VisualRect {
                y: card.y + card.h,
                h: LABEL_HEIGHT,
                ..*card
            };
            let picture = Picture::Label { number: index + 1 };
            layered.0.extend(visuals.picture(
                renderer,
                view,
                Part::Label(*workspace),
                picture,
                label,
                (label.w, label.h),
                1.0,
            ));
            if self.hover == Some(Hit::Workspace(*workspace)) {
                layered.0.extend(visuals.picture(
                    renderer,
                    view,
                    Part::Pointed,
                    Picture::Pointed,
                    *card,
                    (card.w, card.h),
                    1.0,
                ));
            }
            push_workspace(
                renderer,
                visuals,
                view,
                *workspace,
                *card,
                bounds,
                &mut next_ids,
                layered,
            );
        }
        visuals.miniature_ids = next_ids;
        let output = view.local(output);
        let Some(area) = view.local(area).intersection(output) else {
            return;
        };
        visuals
            .strip_edge
            .update((area.size.w, 1), premultiplied(rgba(DARK_EDGE)));
        layered
            .0
            .push(solid(&visuals.strip_edge, (area.loc.x, area.loc.y)));
        visuals.push_material(
            renderer,
            view,
            backdrops,
            Area::Strip,
            area,
            1.0,
            &mut layered.0,
        );
    }

    /// The outline around the miniature of the current workspace in `cards`. It follows the view over
    /// the workspaces, onto the `button` for a new one while a swipe heads there.
    fn current_outline(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &View<'_>,
        cards: &[(WorkspaceId, VisualRect)],
        button: VisualRect,
    ) -> Option<SceneElement> {
        let index = cards
            .iter()
            .position(|(id, _)| *id == view.policy.workspace())?;
        let place = f64::from(u32::try_from(index).ok()?) + view.slide.offset(view.now);
        let current = along(cards, button, place)?;
        let around = f64::from(OUTLINE);
        let outline = VisualRect {
            x: current.x - around,
            y: current.y - around,
            w: current.w + 2.0 * around,
            h: current.h + 2.0 * around,
            opacity: 1.0,
        };
        visuals.picture(
            renderer,
            view,
            Part::Current,
            Picture::Current {
                outline: self.accent.color,
            },
            outline,
            (outline.w, outline.h),
            1.0,
        )
    }
}

/// The rectangle at the fractional index `place` along `cards` and then `button`.
fn along(
    cards: &[(WorkspaceId, VisualRect)],
    button: VisualRect,
    place: f64,
) -> Option<VisualRect> {
    let stops: Vec<_> = cards
        .iter()
        .map(|(_, card)| *card)
        .chain([button])
        .collect();
    let last = f64::from(u32::try_from(stops.len() - 1).ok()?);
    let place = place.clamp(0.0, last);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to the stops' indices"
    )]
    let index = place.floor() as usize;
    let from = *stops.get(index)?;
    let to = *stops.get(index + 1).unwrap_or(&from);
    Some(between(from, to, place - place.floor()))
}

fn premultiplied(color: Rgba) -> [f32; 4] {
    let Rgba {
        red,
        green,
        blue,
        alpha,
    } = color;
    [red * alpha, green * alpha, blue * alpha, alpha]
}

fn solid(buffer: &SolidColorBuffer, at: (i32, i32)) -> SceneElement {
    SolidColorRenderElement::from_buffer(buffer, at, 1.0, 1.0, Kind::Unspecified).into()
}

/// Appends the miniature of `workspace` as it shows on the output at `bounds`, front to back:
/// its windows, the wallpaper and a plain fill.
#[expect(
    clippy::too_many_arguments,
    reason = "one miniature's content and place, and the lists it is added to"
)]
fn push_workspace(
    renderer: &mut VulkanRenderer,
    visuals: &mut OutputVisuals,
    view: &mut View<'_>,
    workspace: WorkspaceId,
    card: VisualRect,
    bounds: Rect,
    next_ids: &mut HashMap<(Owner, Id), Id>,
    (elements, surfaces, guards): &mut Layered,
) {
    let clip = view.local(card);
    let policy = view.policy;
    for window in policy.windows().rev().filter(|window| {
        window.workspace() == workspace
            && !window.minimized()
            && (window.output() == view.output || window.geometry().overlaps_by(bounds, 1))
    }) {
        let Some(managed) = view.windows.get_mut(&window.id()) else {
            continue;
        };
        let generated;
        let snapshot = if managed.snapshot.rect.is_some() && policy.is_visible(window.id()) {
            &managed.snapshot
        } else {
            generated = window_snapshot(renderer, managed, window, None, false, None, false);
            &generated
        };
        let Some(source) = snapshot.rect else {
            continue;
        };
        guards.extend(snapshot.buffers.iter().cloned());
        let shown: Vec<_> = snapshot.elements.iter().map(Rc::clone).collect();
        surfaces.push(managed.surface.wl_surface().clone());
        visuals.push_miniature(
            view,
            Owner::Window(window.id()),
            shown.iter(),
            source,
            scaled_into(card, bounds, source),
            clip,
            next_ids,
            elements,
        );
    }
    let layers = view.layers;
    for kind in crate::protocols::layers::layer_kinds(false) {
        for entry in layers.iter().rev().filter(|entry| {
            entry.output == view.output && entry.layer_kind == kind && entry.is_interactive()
        }) {
            let surface = entry.surface.wl_surface();
            let shown: Vec<_> = surface_elements(
                renderer,
                surface,
                entry.location,
                (1.0, 1.0),
                Kind::Unspecified,
            )
            .into_iter()
            .map(Rc::new)
            .collect();
            retain_buffers(surface, guards);
            visuals.push_miniature(
                view,
                Owner::Wallpaper(workspace),
                shown.iter(),
                bounds,
                card,
                clip,
                next_ids,
                elements,
            );
        }
    }
    let size = (
        i32::try_from(bounds.width()).unwrap_or(i32::MAX),
        i32::try_from(bounds.height()).unwrap_or(i32::MAX),
    );
    visuals.miniature_fill.update(size, MINIATURE_FILL);
    let fill = Rc::new(solid(&visuals.miniature_fill, (bounds.x(), bounds.y())));
    visuals.push_miniature(
        view,
        Owner::Fill(workspace),
        std::iter::once(&fill),
        bounds,
        card,
        clip,
        next_ids,
        elements,
    );
}
