//! The overview's render elements.
//!
//! Windows on their cards aren't drawn here: the scene draws them as always, at the place
//! [`Overview::place`] gives. This adds the cards with their headers behind them, and in front of
//! them the workspace strip and a workspace that is carried. The cards and the strip blur what is
//! behind them.
use super::{
    HEADER_HEIGHT, Hit, LEGIBLE_ZOOM, Landing, Overview,
    card_outline::{CARD_RADIUS, CardOutlines, Look},
    covered::Covered,
    hand::Pose,
    layout::{LABEL_HEIGHT, Slot, Strip, between},
    material::{Area, Material},
    strip::{CarriedMiniature, StripView},
};
use crate::{
    animation::{MotionElement, VisualRect, WorkspaceSlide},
    outputs::layout::ScenePlacement,
    overlays::switcher::thumbnail::{RoundedClip, RoundedPreview},
    protocols::layers::Layer,
    scene::{
        SceneElement, SurfaceBuffer,
        blur::{BackdropKey, Backdrops},
        retain_buffers,
        scaled::in_pixels,
        surface_elements, window_snapshot,
    },
    state::ManagedWindow,
    window::title_bar::{self, Painter},
};
use floaters_core::{OutputId, Rect, WindowId, WindowManager, WorkspaceId};
use floaters_ui::acrylic::DARK_EDGE;
use floaters_vulkan::{BlurSettings, MAX_BACKDROPS, VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem as _,
            element::{
                Element, Id, Kind,
                solid::{SolidColorBuffer, SolidColorRenderElement},
                texture::{TextureBuffer, TextureRenderElement},
            },
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Rectangle, Size, Transform},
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
const MINIATURE_RADIUS: f32 = 6.0;
/// Width of the outline around the selected card and the current workspace.
pub(super) const OUTLINE: f32 = 2.0;

/// With more cards than this, none blurs what is behind it: cards that small hardly show it, and
/// the renderer accepts only so many backdrops. Leaves some for the strip, panels and prompts.
const MAX_BLURRED_CARDS: usize = MAX_BACKDROPS - 8;

/// Headers painted in one frame at most, as text takes a while: about 1.5 ms for this many. Others wait
/// for the next frames, or show stretched until then when only their size changed.
const HEADERS_PER_FRAME: usize = 16;

/// Windows that a miniature shows at most, the ones in front. It is too small to tell more apart.
const MINIATURE_WINDOWS: usize = 64;

/// Everything on the desktop that the overview shows on one output.
pub(crate) struct View<'a> {
    pub(crate) policy: &'a WindowManager,
    pub(crate) windows: &'a mut HashMap<WindowId, ManagedWindow>,
    pub(crate) layers: &'a [Layer],
    pub(crate) slide: &'a WorkspaceSlide,
    pub(crate) output: OutputId,
    pub(crate) placement: ScenePlacement,
    /// How the desktop behind cards and strips blurs, or `None` with blur turned off.
    pub(crate) blur: Option<BlurSettings>,
    pub(crate) now: Instant,
}
impl View<'_> {
    /// `rect` in the output's physical pixels, between them where it falls.
    fn physical(&self, rect: VisualRect) -> VisualRect {
        let placement = &self.placement;
        let scale = placement.scale.factor();
        let along = |at: f64, origin: i32, offset: i32| {
            (at - f64::from(origin)) * scale + f64::from(offset)
        };
        VisualRect {
            x: along(rect.x, placement.origin.0, placement.offset.0),
            y: along(rect.y, placement.origin.1, placement.offset.1),
            w: rect.w * scale,
            h: rect.h * scale,
            ..rect
        }
    }

    /// The physical pixels that `rect` is drawn on. Its size is rounded by itself, so it stays the
    /// same while `rect` moves, and pictures drawn for that size stay sharp.
    fn pixels(&self, rect: VisualRect) -> Rectangle<i32, Physical> {
        let VisualRect { x, y, w, h, .. } = self.physical(rect);
        Rectangle::<f64, Physical>::new((x, y).into(), (w.max(1.0), h.max(1.0)).into())
            .to_i32_round()
    }

    /// The physical pixels of something `width` × `height` logical pixels large.
    fn size(&self, (width, height): (f64, f64)) -> Size<i32, Physical> {
        self.pixels(VisualRect {
            x: 0.0,
            y: 0.0,
            w: width,
            h: height,
            opacity: 1.0,
        })
        .size
    }

    /// How to paint a picture `size` logical pixels large that is shown magnified by `zoom`.
    fn resolution(&self, size: (f64, f64), zoom: f64) -> Resolution {
        Resolution {
            size: self.size((size.0 * zoom, size.1 * zoom)),
            scale: self.placement.scale.factor() * zoom,
        }
    }

    /// How to paint a picture that takes `size` physical pixels.
    fn unscaled(&self, size: Size<i32, Physical>) -> Resolution {
        Resolution {
            size,
            scale: self.placement.scale.factor(),
        }
    }
}

/// The physical size a picture is painted at, and the pixels to each of its logical ones.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Resolution {
    size: Size<i32, Physical>,
    scale: f64,
}

/// Elements front to back, with the surfaces they show and the
/// guards of those surfaces' buffers.
type Layered = (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>);

/// The overview on one output.
#[derive(Default)]
pub(crate) struct Layers {
    /// What is behind the windows and in front of the desktop.
    pub(crate) cards: Vec<SceneElement>,
    /// The workspace strip, which is in front of the windows.
    pub(crate) strip: Layered,
    /// The workspace in hand, which is in front of the strip.
    pub(crate) in_hand: Layered,
}

/// Which picture of an output a texture holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Part {
    Header(WindowId),
    /// The name of a workspace, or of one that is still to be created.
    Label(Option<WorkspaceId>),
    /// The outline around the current workspace's miniature.
    Current,
    /// The highlight over the miniature being pointed at.
    Pointed,
    Button,
    /// The edge around the workspace in hand.
    Carried,
    /// The button that turns into the workspace in hand.
    Morphing,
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
    Carried,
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
    resolution: Resolution,
    /// The frame it was painted in, as [`OutputVisuals::frame`] counts them.
    frame: u64,
    /// Holds the picture from the row `top` on, and others painted in the same frame.
    texture: TextureBuffer<VulkanTexture>,
    top: i32,
}

/// What an element of a miniature belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Owner {
    Window(WindowId),
    /// `None` belongs to a workspace that is still to be created, here and below.
    Wallpaper(Option<WorkspaceId>),
    Fill(Option<WorkspaceId>),
}

#[derive(Default)]
struct OutputVisuals {
    pictures: HashMap<Part, Painted>,
    card_outlines: CardOutlines,
    /// Counts the frames drawn.
    frame: u64,
    /// Whether some headers had to wait for the next one.
    headers_wait: bool,
    /// Parts the last frame drew; the others' textures are dropped.
    drawn: HashSet<Part>,
    /// Miniatures show the same surfaces as the desktop, so their elements need their own IDs,
    /// which stay the same from frame to frame for damage tracking.
    miniature_ids: HashMap<(Owner, Id), Id>,
    /// The ones this frame used, which the next frame reuses.
    next_miniature_ids: HashMap<(Owner, Id), Id>,
    material: Option<Material>,
    strip_edge: SolidColorBuffer,
    miniature_fill: SolidColorBuffer,
}

#[derive(Default)]
pub(super) struct Visuals {
    outputs: HashMap<OutputId, OutputVisuals>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "picture sizes are far below f32's exact integer range"
)]
fn paint(picture: &Picture, pixels: Size<i32, Physical>, painter: &mut Painter, scene: &mut Scene) {
    let theme = painter.theme().clone();
    let scale = scene.scale();
    let all = Bounds::new(0.0, 0.0, pixels.w as f32 / scale, pixels.h as f32 / scale);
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
        Picture::Label { number } => painter.line(
            scene,
            &format!("Workspace {number}"),
            all,
            theme::TEXT_CAPTION,
            true,
            theme.text_primary,
        ),
        Picture::Current { outline } => {
            let radius = MINIATURE_RADIUS + scene.line_width(OUTLINE);
            scene.quad(
                Quad::filled(all, Rgba::TRANSPARENT)
                    .rounded(radius)
                    .border(OUTLINE, *outline),
            );
        }
        Picture::Pointed => scene.quad(target(all, theme.selected)),
        Picture::Button { pointed } => {
            let fill = if *pointed {
                theme.selected
            } else {
                theme.hover
            };
            scene.quad(target(all, fill));
            painter.glyph(scene, Glyph::Plus, all, theme.text_primary);
        }
        Picture::Carried => scene.quad(
            Quad::filled(all, Rgba::TRANSPARENT)
                .rounded(MINIATURE_RADIUS)
                .border(1.0, rgba(DARK_EDGE)),
        ),
    }
}

/// The highlight of a miniature or the button.
fn target(all: Bounds, fill: Rgba) -> Quad {
    Quad::filled(all, fill).rounded(MINIATURE_RADIUS)
}

/// Paints `picture` and returns its pixels.
fn pixels_of(picture: &Picture, Resolution { size, scale }: Resolution) -> Option<Vec<u8>> {
    let pixels = (u32::try_from(size.w).ok()?, u32::try_from(size.h).ok()?);
    Some(title_bar::paint_pixels(pixels, scale, |painter, scene| {
        paint(picture, size, painter, scene);
    }))
}

impl OutputVisuals {
    /// Covers `region` of the output with the material at `opacity`, over the blurred desktop.
    /// `region` and `radius` are in physical pixels. Without `blur` the desktop shows through as
    /// it is.
    #[expect(
        clippy::too_many_arguments,
        reason = "one area of the material and the lists it is added to"
    )]
    fn push_material(
        &mut self,
        renderer: &mut VulkanRenderer,
        blur: Option<BlurSettings>,
        backdrops: &mut Backdrops,
        area: Area,
        region: Rectangle<i32, Physical>,
        radius: f32,
        opacity: f32,
        elements: &mut Vec<SceneElement>,
    ) {
        if let Some(material) = Material::ready(&mut self.material, renderer) {
            material.cover(renderer, area, region, radius, opacity, elements);
        }
        let key = match area {
            Area::Card(id) => BackdropKey::OverviewCard(id),
            Area::Strip => BackdropKey::OverviewStrip,
        };
        if let Some(settings) = blur {
            elements.extend(
                backdrops
                    .element_in_pixels(key, region, radius, settings, opacity)
                    .map(SceneElement::from),
            );
        }
    }

    /// Covers `area`, in physical pixels, with the strip's own background, edged along the top.
    fn push_panel(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &View<'_>,
        backdrops: &mut Backdrops,
        area: Rectangle<i32, Physical>,
        elements: &mut Vec<SceneElement>,
    ) {
        let line = view.placement.line(1.0);
        self.strip_edge
            .update((area.size.w, line), premultiplied(rgba(DARK_EDGE)));
        let edge = solid(&self.strip_edge, (area.loc.x, area.loc.y));
        elements.push(in_pixels(edge));
        self.push_material(
            renderer,
            view.blur,
            backdrops,
            Area::Strip,
            area,
            0.0,
            1.0,
            elements,
        );
    }

    /// `picture` stretched over `place` at `opacity`, painted again only when it or `resolution`,
    /// which it is painted for, changed.
    fn picture(
        &mut self,
        renderer: &mut VulkanRenderer,
        part: Part,
        picture: Picture,
        place: Rectangle<i32, Physical>,
        resolution: Resolution,
        opacity: f64,
    ) -> Option<SceneElement> {
        let current = self
            .pictures
            .get(&part)
            .is_some_and(|painted| painted.picture == picture && painted.resolution == resolution);
        if !current {
            self.paint_together(renderer, vec![(part, picture, resolution)]);
        }
        self.show(part, place, opacity)
    }

    /// Paints `pictures` below each other into one texture. Uploading one for each of them takes longer.
    /// They stay as they were, with a line in the log, when that fails.
    fn paint_together(
        &mut self,
        renderer: &mut VulkanRenderer,
        pictures: Vec<(Part, Picture, Resolution)>,
    ) {
        // Keeps a picture out of its neighbours where they are stretched.
        const GAP: i32 = 1;
        let width = pictures.iter().map(|(.., at)| at.size.w).max().unwrap_or(0);
        let Ok(columns) = usize::try_from(width) else {
            return;
        };
        let mut pixels = Vec::new();
        let mut tops = Vec::with_capacity(pictures.len());
        let mut height = 0;
        for (_, picture, resolution) in &pictures {
            let Some(rows) = pixels_of(picture, *resolution) else {
                return;
            };
            tops.push(height);
            height += resolution.size.h + GAP;
            let row = rows.len() / usize::try_from(resolution.size.h).unwrap_or(1).max(1);
            for row in rows.chunks_exact(row.max(1)) {
                pixels.extend_from_slice(row);
                pixels.resize(pixels.len().next_multiple_of(columns * 4), 0);
            }
            pixels.resize(pixels.len() + columns * 4, 0);
        }
        if pixels.is_empty() {
            return;
        }
        let texture = renderer
            .import_memory(&pixels, Fourcc::Argb8888, (width, height).into(), false)
            .inspect_err(|error| tracing::warn!(?error, "upload pictures of the overview"));
        let Ok(texture) = texture else {
            return;
        };
        for ((part, picture, resolution), top) in pictures.into_iter().zip(tops) {
            let painted = Painted {
                picture,
                resolution,
                frame: self.frame,
                texture: TextureBuffer::from_texture(
                    renderer,
                    texture.clone(),
                    1,
                    Transform::Normal,
                    None,
                ),
                top,
            };
            self.pictures.insert(part, painted);
        }
    }

    /// The picture of `part` as it was last painted, if it was, stretched over `place` at `opacity`.
    fn show(
        &mut self,
        part: Part,
        place: Rectangle<i32, Physical>,
        opacity: f64,
    ) -> Option<SceneElement> {
        self.drawn.insert(part);
        let painted = self.pictures.get(&part)?;
        #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
        let opacity = opacity.clamp(0.0, 1.0) as f32;
        let (width, height) = (painted.resolution.size.w, painted.resolution.size.h);
        let source =
            Rectangle::<i32, Logical>::new((0, painted.top).into(), (width, height).into());
        let shown = TextureRenderElement::from_texture_buffer(
            place.loc.to_f64(),
            &painted.texture,
            Some(opacity),
            Some(source.to_f64()),
            Some((place.size.w, place.size.h).into()),
            Kind::Unspecified,
        );
        Some(in_pixels(shown.into()))
    }

    /// The name below the miniature at `card` of a workspace with its place in the row.
    fn label(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &View<'_>,
        (workspace, number): (Option<WorkspaceId>, usize),
        card: VisualRect,
        opacity: f64,
    ) -> Option<SceneElement> {
        let bounds = view.policy.output_bounds(view.output)?;
        let width = Strip::new(bounds.into()).miniature.0;
        let place = VisualRect {
            y: card.y + card.h,
            h: LABEL_HEIGHT * card.w / width,
            ..card
        };
        self.picture(
            renderer,
            Part::Label(workspace),
            Picture::Label { number },
            view.pixels(place),
            view.resolution((width, LABEL_HEIGHT), 1.0),
            opacity,
        )
    }

    /// Draws `elements`, laid out for `source` on the desktop, at `target` in a miniature whose
    /// card is `card`, at the card's opacity.
    #[expect(
        clippy::too_many_arguments,
        reason = "one picture's source, target and clip, and the list it is added to"
    )]
    fn push_miniature<'a>(
        &mut self,
        view: &View<'_>,
        owner: Owner,
        elements: impl Iterator<Item = &'a Rc<SceneElement>>,
        source: Rect,
        target: VisualRect,
        card: VisualRect,
        out: &mut Vec<SceneElement>,
    ) {
        let opacity = card.opacity;
        let card = view.pixels(card);
        let target = view.physical(target);
        let clip = RoundedClip {
            region: card,
            radius: view.placement.length(MINIATURE_RADIUS),
        };
        for element in elements {
            let key = (owner, element.id().clone());
            let id = self.miniature_ids.remove(&key).unwrap_or_else(Id::new);
            self.next_miniature_ids.insert(key, id.clone());
            let element =
                MotionElement::new(Rc::clone(element), source, target, (0, 0)).with_id(id);
            if let Some(element) = RoundedPreview::new(element, card) {
                let element = element.clipped_to(clip).with_opacity(opacity);
                out.push(in_pixels(element.into()));
            }
        }
    }
}

fn overlap(a: VisualRect, b: VisualRect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// The smallest rectangle around `rect` and `card`, at the card's opacity.
fn around(rect: VisualRect, card: VisualRect) -> VisualRect {
    let (x, y) = (rect.x.min(card.x), rect.y.min(card.y));
    VisualRect {
        x,
        y,
        w: (rect.x + rect.w).max(card.x + card.w) - x,
        h: (rect.y + rect.h).max(card.y + card.h) - y,
        opacity: card.opacity,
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

/// A card as one frame shows it.
struct ShownCard {
    window: WindowId,
    slot: Slot,
    /// The slot it glides to, whose size its header is painted for.
    settled: Slot,
    /// From its slot on the plane to where the view, a press and the sliding workspaces put it.
    pose: Pose,
    /// How much the view magnifies it.
    zoom: f64,
    /// Whether it is large enough for its header.
    legible: bool,
}

impl Overview {
    /// What the overview draws around the windows of `view`.
    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        view: &mut View<'_>,
        backdrops: &mut Backdrops,
    ) -> Layers {
        let mut layers = Layers::default();
        self.with_visuals(view.output, |overview, visuals| {
            visuals.drawn.clear();
            visuals.frame += 1;
            let carried = overview.carried_miniature(view.now);
            overview.push_strip(
                renderer,
                visuals,
                view,
                backdrops,
                carried.as_ref(),
                &mut layers,
            );
            if let Some(carried) = &carried {
                push_carried(renderer, visuals, view, carried, &mut layers.in_hand);
            }
            overview.push_cards(renderer, visuals, view, backdrops, &mut layers.cards);
            let OutputVisuals {
                pictures, drawn, ..
            } = visuals;
            pictures.retain(|part, _| drawn.contains(part));
            visuals.card_outlines.end_frame();
            visuals.miniature_ids = std::mem::take(&mut visuals.next_miniature_ids);
        });
        layers
    }

    /// Runs `draw` with the textures of `output`, which it may change while it reads the rest.
    fn with_visuals(&mut self, output: OutputId, draw: impl FnOnce(&Self, &mut OutputVisuals)) {
        let mut visuals = self.visuals.outputs.remove(&output).unwrap_or_default();
        draw(self, &mut visuals);
        self.visuals.outputs.insert(output, visuals);
    }

    /// Whether headers of the last frame are still to be painted, or painted sharper.
    pub(super) fn has_waiting_headers(&self) -> bool {
        self.visuals
            .outputs
            .values()
            .any(|visuals| visuals.headers_wait)
    }

    /// The cards that are in view on `view`'s output.
    fn shown_cards(&self, view: &View<'_>) -> Vec<ShownCard> {
        let Some(bounds) = view.policy.output_bounds(view.output) else {
            return Vec::new();
        };
        self.order
            .iter()
            .filter_map(|id| {
                let card = self.cards.get(id)?;
                if card.output != view.output {
                    return None;
                }
                let displacement = view.slide.displacement(card.workspace, view.now)?;
                let zoom = self.canvas_of(card)?.zoom(view.now);
                let pose = self
                    .pose(*id, card, view.now)?
                    .shifted(displacement * f64::from(bounds.width()));
                let slot = card.slot(view.now);
                overlap(pose.apply(slot.frame), bounds.into()).then_some(ShownCard {
                    window: *id,
                    slot,
                    settled: card.slot,
                    pose,
                    zoom,
                    legible: zoom >= LEGIBLE_ZOOM,
                })
            })
            .collect()
    }

    /// Whether the card of `window` is pointed at, and then whether its close button is.
    fn pointed(&self, window: WindowId) -> Option<bool> {
        match self.hover {
            Some(Hit::Close(pointed)) if pointed == window => Some(true),
            Some(Hit::Window(pointed)) if pointed == window => Some(false),
            _ => None,
        }
    }

    /// Paints the headers of `cards` that are new, changed or shown at another size. When too many are,
    /// the ones painted longest ago come first, and those that only changed their size wait.
    fn paint_headers(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &View<'_>,
        cards: &[ShownCard],
    ) {
        let mut changed = Vec::new();
        let mut waiting = Vec::new();
        for card in cards.iter().filter(|card| card.legible) {
            let Some(managed) = view.windows.get(&card.window) else {
                continue;
            };
            let part = Part::Header(card.window);
            let header = Picture::Header {
                title: managed.surface.metadata().0,
                icon: crate::scene::title_bar_icon(managed).map(Icon),
                close: self.pointed(card.window),
            };
            let resolution = view.resolution((card.settled.header().w, HEADER_HEIGHT), card.zoom);
            let painted = visuals.pictures.get(&part);
            if painted.is_some_and(|painted| painted.picture != header) {
                changed.push((part, header, resolution));
            } else if painted.is_none_or(|painted| painted.resolution != resolution) {
                let frame = painted.map(|painted| painted.frame);
                waiting.push((frame, (part, header, resolution)));
            }
        }
        // Stable, so that the first cards come first among equals.
        waiting.sort_by_key(|(frame, _)| *frame);
        visuals.headers_wait = waiting.len() > HEADERS_PER_FRAME;
        let next = waiting.into_iter().take(HEADERS_PER_FRAME);
        changed.extend(next.map(|(_, header)| header));
        visuals.paint_together(renderer, changed);
    }

    /// Every card, front to back: its header, its outline and its material. Cards don't overlap,
    /// so the order among them doesn't matter.
    fn push_cards(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &View<'_>,
        backdrops: &mut Backdrops,
        elements: &mut Vec<SceneElement>,
    ) {
        let progress = self.progress(view.now);
        let cards = self.shown_cards(view);
        let blur = view.blur.filter(|_| cards.len() <= MAX_BLURRED_CARDS);
        self.paint_headers(renderer, visuals, view, &cards);
        for card in cards {
            let id = card.window;
            if !view.windows.contains_key(&id) {
                continue;
            }
            // Of a card in hand only the window is left.
            let lift = self
                .hand
                .filter(|_| self.in_hand() == Some(id))
                .map_or(0.0, |hand| hand.lift(view.now));
            let shown = progress * (1.0 - lift);
            if card.legible {
                let place = view.pixels(card.pose.apply(card.slot.header()));
                elements.extend(visuals.show(Part::Header(id), place, shown));
            }
            let frame = view.pixels(card.pose.apply(card.slot.frame));
            #[expect(
                clippy::cast_possible_truncation,
                reason = "opacities and corner radii are f32"
            )]
            let (radius, opacity) = (
                view.placement.length(CARD_RADIUS) * card.pose.scale() as f32,
                shown as f32,
            );
            let look = Look {
                selected: (self.selected == Some(id)).then_some(self.accent.0),
                pointed: self.pointed(id).is_some(),
                scale: view.placement.scale.factor() * card.zoom,
            };
            elements.extend(
                visuals
                    .card_outlines
                    .element(renderer, id, look, frame, opacity),
            );
            visuals.push_material(
                renderer,
                blur,
                backdrops,
                Area::Card(id),
                frame,
                radius,
                opacity,
                elements,
            );
        }
    }

    /// The strip with the workspaces that are in it. The one in hand, `carried`, only gets its
    /// outline if it is the current one.
    fn push_strip(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &mut View<'_>,
        backdrops: &mut Backdrops,
        carried: Option<&CarriedMiniature>,
        layers: &mut Layers,
    ) {
        let (Some(strip), Some(bounds)) = (
            self.strips.get(&view.output),
            view.policy.output_bounds(view.output),
        ) else {
            return;
        };
        let now = view.now;
        let progress = self.raised(strip, now);
        let area = strip.strip.area(progress);
        let output = VisualRect::from(bounds);
        let pushed = |hit, rect| self.pushed(hit, rect, now);
        let carried = carried.filter(|carried| carried.output == view.output);
        let in_hand = carried.and_then(|carried| carried.workspace);
        let cards: Vec<_> = strip
            .miniatures
            .iter()
            .map(|miniature| {
                let id = miniature.workspace;
                let card = match carried {
                    Some(carried) if in_hand == Some(id) => carried.rect,
                    _ => {
                        let sliding = strip.shown(miniature, progress, now);
                        pushed(Hit::Workspace(id), sliding).apply(sliding)
                    }
                };
                (miniature, card)
            })
            .collect();
        let button = strip.button(progress, now);
        let button = pushed(Hit::NewWorkspace, button).apply(button);
        let (miniature_width, miniature_height) = strip.strip.miniature;

        let places = self.outline_places(strip, carried, now);
        let offset = self.outline.offset(view.slide.offset(now), now);
        let outline = self.current_outline(renderer, visuals, view, &places, button, offset);
        if in_hand == Some(view.policy.workspace()) && offset.abs() < f64::EPSILON {
            layers.in_hand.0.extend(outline);
        } else {
            layers.strip.0.extend(outline);
        }
        let layered = &mut layers.strip;
        if overlap(button, output) {
            let pointed = self.hover == Some(Hit::NewWorkspace);
            layered.0.extend(visuals.picture(
                renderer,
                Part::Button,
                Picture::Button { pointed },
                view.pixels(button),
                view.resolution((strip.strip.button_width(), miniature_height), 1.0),
                1.0,
            ));
        }
        for (miniature, card) in cards {
            let workspace = miniature.workspace;
            if in_hand == Some(workspace) || !overlap(card, output) {
                continue;
            }
            layered.0.extend(visuals.label(
                renderer,
                view,
                (Some(workspace), miniature.number),
                card,
                1.0,
            ));
            if self.hover == Some(Hit::Workspace(workspace)) && !miniature.leaves {
                layered.0.extend(visuals.picture(
                    renderer,
                    Part::Pointed,
                    Picture::Pointed,
                    view.pixels(card),
                    view.resolution((miniature_width, miniature_height), 1.0),
                    1.0,
                ));
            }
            push_workspace(
                renderer,
                visuals,
                view,
                Some(workspace),
                card,
                (view.output, bounds),
                self.landing
                    .as_ref()
                    .filter(|landing| landing.output == view.output)
                    .map(|landing| (landing, strip.place(miniature, progress, now))),
                layered,
            );
        }
        if let Some(area) = view.pixels(area).intersection(view.pixels(output)) {
            visuals.push_panel(renderer, view, backdrops, area, &mut layered.0);
        }
    }

    /// Where the outline can be: around each place in the row, whether its workspace has arrived there
    /// or not, or around the workspace in hand.
    fn outline_places(
        &self,
        strip: &StripView,
        carried: Option<&CarriedMiniature>,
        now: Instant,
    ) -> Vec<(WorkspaceId, VisualRect)> {
        let progress = self.raised(strip, now);
        let in_hand = self.hand.and_then(|hand| hand.workspace());
        strip
            .miniatures
            .iter()
            .filter(|miniature| !miniature.leaves)
            .map(|miniature| {
                let id = miniature.workspace;
                let place = match carried {
                    Some(carried) if carried.workspace == Some(id) => carried.rect,
                    // The other outputs' strips take it out for as long as it is carried.
                    None if in_hand == Some(id) => strip.shown(miniature, progress, now),
                    _ => {
                        let place = strip.place(miniature, progress, now);
                        self.pushed(Hit::Workspace(id), place, now).apply(place)
                    }
                };
                (id, place)
            })
            .collect()
    }

    /// The outline around the current workspace in `cards`, or `offset` workspaces to the right of
    /// it, which is the `button` for a new one while a swipe heads there.
    fn current_outline(
        &self,
        renderer: &mut VulkanRenderer,
        visuals: &mut OutputVisuals,
        view: &View<'_>,
        cards: &[(WorkspaceId, VisualRect)],
        button: VisualRect,
        offset: f64,
    ) -> Option<SceneElement> {
        let index = cards
            .iter()
            .position(|(id, _)| *id == view.policy.workspace())?;
        let place = f64::from(u32::try_from(index).ok()?) + offset;
        let current = along(cards, button, place)?;
        // Measured from the miniature's pixels, so it touches every side of it.
        let around = view.placement.line(OUTLINE);
        let mut outline = view.pixels(current);
        outline.loc -= (around, around).into();
        outline.size += (2 * around, 2 * around).into();
        visuals.picture(
            renderer,
            Part::Current,
            Picture::Current {
                outline: self.accent.0,
            },
            outline,
            view.unscaled(outline.size),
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

/// Appends the workspace in hand, front to back: its edge, the button it still is in part, its name
/// as it settles in the strip, and its miniature.
fn push_carried(
    renderer: &mut VulkanRenderer,
    visuals: &mut OutputVisuals,
    view: &mut View<'_>,
    carried: &CarriedMiniature,
    layered: &mut Layered,
) {
    let (Some(bounds), Some(source)) = (
        view.policy.output_bounds(view.output),
        view.policy.output_bounds(carried.output),
    ) else {
        return;
    };
    let card = carried.rect;
    if !overlap(card, bounds.into()) {
        return;
    }
    let opacity = f64::from(card.opacity);
    let place = view.pixels(card);
    layered.0.extend(visuals.picture(
        renderer,
        Part::Carried,
        Picture::Carried,
        place,
        view.unscaled(place.size),
        opacity * carried.lift * carried.shape,
    ));
    if carried.shape < 1.0 {
        layered.0.extend(visuals.picture(
            renderer,
            Part::Morphing,
            Picture::Button { pointed: false },
            place,
            view.unscaled(place.size),
            opacity * (1.0 - carried.shape),
        ));
    }
    if carried.workspace.is_some() && carried.lift < 1.0 {
        layered.0.extend(visuals.label(
            renderer,
            view,
            (carried.workspace, carried.number),
            card,
            opacity * (1.0 - carried.lift),
        ));
    }
    #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
    let card = VisualRect {
        opacity: (opacity * carried.shape) as f32,
        ..card
    };
    push_workspace(
        renderer,
        visuals,
        view,
        carried.workspace,
        card,
        (carried.output, source),
        None,
        layered,
    );
}

/// `rect` on an output of scale 1, which miniatures are drawn from.
fn physical(rect: Rect) -> Rectangle<i32, Physical> {
    let length = |length: u32| i32::try_from(length).unwrap_or(i32::MAX);
    Rectangle::new(
        (rect.x(), rect.y()).into(),
        (length(rect.width()), length(rect.height())).into(),
    )
}

/// Appends the miniature of `workspace`, or of an empty one, as it shows on `output` with its
/// `bounds`, front to back: its windows, the wallpaper and a plain fill. A `landing` window is still on its way to the resting place
/// given with it. They fill the height of `card`, and one that is too narrow crops their sides.
#[expect(
    clippy::too_many_arguments,
    reason = "draws one workspace of one output from every kind of state"
)]
fn push_workspace(
    renderer: &mut VulkanRenderer,
    visuals: &mut OutputVisuals,
    view: &mut View<'_>,
    workspace: Option<WorkspaceId>,
    card: VisualRect,
    (output, bounds): (OutputId, Rect),
    landing: Option<(&Landing, VisualRect)>,
    (elements, surfaces, guards): &mut Layered,
) {
    let width = card.h * f64::from(bounds.width()) / f64::from(bounds.height());
    let whole = VisualRect {
        x: card.x + (card.w - width) / 2.0,
        w: width,
        opacity: 1.0,
        ..card
    };
    let policy = view.policy;
    let mut covered = Covered::new(bounds);
    let mut left = MINIATURE_WINDOWS;
    for window in policy.windows().rev().filter(|window| {
        Some(window.workspace()) == workspace
            && !window.minimized()
            && (window.output() == output || window.geometry().overlaps_by(bounds, 1))
    }) {
        let place = physical(window.geometry());
        if left == 0 {
            break;
        }
        let landing = landing.filter(|(landing, _)| landing.window == window.id());
        if landing.is_none() && covered.hides(place) {
            continue;
        }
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
        left -= 1;
        // One that lands isn't in front of what is at its place yet.
        if landing.is_none() {
            covered.veil(place);
        }
        for element in snapshot.elements.iter().filter(|_| landing.is_none()) {
            let at = element.geometry(1.0.into()).loc;
            for mut region in element.opaque_regions(1.0.into()) {
                region.loc += at;
                covered.cover(region);
            }
        }
        guards.extend(snapshot.buffers.iter().cloned());
        let shown: Vec<_> = snapshot.elements.iter().map(Rc::clone).collect();
        surfaces.push(managed.surface.wl_surface().clone());
        let (place, clip) = match landing {
            // It stays in view while its workspace slides in beneath it.
            Some((landing, rest)) => {
                let landed = landing.landed.sample(view.now);
                let place = between(landing.from, scaled_into(rest, bounds, source), landed);
                (place, around(place, card))
            }
            None => (scaled_into(whole, bounds, source), card),
        };
        visuals.push_miniature(
            view,
            Owner::Window(window.id()),
            shown.iter(),
            source,
            place,
            clip,
            elements,
        );
    }
    push_background(
        renderer,
        visuals,
        view,
        (workspace, whole, card),
        (output, bounds),
        (elements, guards),
    );
}

/// Appends what is behind the windows of `workspace`, the wallpaper and a plain fill. It fills the
/// miniature `whole` as far as that is on its `card`.
fn push_background(
    renderer: &mut VulkanRenderer,
    visuals: &mut OutputVisuals,
    view: &View<'_>,
    (workspace, whole, card): (Option<WorkspaceId>, VisualRect, VisualRect),
    (output, bounds): (OutputId, Rect),
    (elements, guards): (&mut Vec<SceneElement>, &mut Vec<SurfaceBuffer>),
) {
    let layers = view.layers;
    for kind in crate::protocols::layers::layer_kinds(false) {
        for entry in layers.iter().rev().filter(|entry| {
            entry.output == output && entry.layer_kind == kind && entry.is_interactive()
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
                whole,
                card,
                elements,
            );
        }
    }
    let size = physical(bounds).size.to_logical(1);
    visuals.miniature_fill.update(size, MINIATURE_FILL);
    let fill = Rc::new(solid(&visuals.miniature_fill, (bounds.x(), bounds.y())));
    visuals.push_miniature(
        view,
        Owner::Fill(workspace),
        std::iter::once(&fill),
        bounds,
        whole,
        card,
        elements,
    );
}
