//! Cached translucent switcher chrome beneath live, rounded window thumbnails.
use super::{
    Hit, WindowSwitcher,
    canvas::{Canvas, Shadows},
    icons::Icons,
    layout::{self, Layout},
    thumbnail::RoundedPreview,
};
use crate::{
    animations::{MotionElement, VisualRect},
    protocol::ManagedWindow,
    scene::{SceneElement, SurfaceBuffer},
};
use floaters_core::{OutputId, Rect, WindowId, WindowManager};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::element::{
            Element, Id, Kind,
            texture::{TextureBuffer, TextureRenderElement},
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Physical, Rectangle, Transform},
};
use std::collections::HashMap;

const SHADOW_MARGIN: u16 = 40;

#[derive(PartialEq, Eq)]
struct Chrome {
    layout: Layout,
    selected: WindowId,
    hover: Option<Hit>,
    metadata: Vec<(WindowId, String, String)>,
    previews: Vec<Rect>,
}

#[derive(Default)]
pub(super) struct Visuals {
    chrome: Option<Chrome>,
    texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
    preview_ids: HashMap<(WindowId, Id), Id>,
    icons: Icons,
    shadows: Shadows,
}

impl Visuals {
    pub(super) fn clear(&mut self) {
        self.chrome = None;
        self.texture = None;
        self.preview_ids.clear();
    }
    fn update(&mut self, renderer: &mut VulkanRenderer, chrome: Chrome) {
        if self.chrome.as_ref() != Some(&chrome) {
            let pixels = chrome.pixels(&mut self.icons, &mut self.shadows);
            match TextureBuffer::from_memory(
                renderer,
                &pixels,
                Fourcc::Argb8888,
                (
                    i32::try_from(chrome.layout.panel.width()).expect("bounded panel")
                        + i32::from(SHADOW_MARGIN) * 2,
                    i32::try_from(chrome.layout.panel.height()).expect("bounded panel")
                        + i32::from(SHADOW_MARGIN) * 2,
                ),
                false,
                1,
                Transform::Normal,
                None,
            ) {
                Ok(texture) => {
                    self.texture = Some(texture);
                    self.chrome = Some(chrome);
                }
                Err(error) => tracing::warn!(?error, "upload Alt+Tab panel"),
            }
        }
    }
}

impl WindowSwitcher {
    pub(crate) fn backdrop(
        &self,
        policy: &WindowManager,
        output: OutputId,
        origin: (i32, i32),
    ) -> Option<(Rectangle<i32, Physical>, f32)> {
        if self.session.as_ref()?.output != output {
            return None;
        }
        let panel = self.layout(policy)?.panel;
        Some((
            Rectangle::new(
                (
                    panel.x().checked_sub(origin.0)?,
                    panel.y().checked_sub(origin.1)?,
                )
                    .into(),
                (
                    i32::try_from(panel.width()).ok()?,
                    i32::try_from(panel.height()).ok()?,
                )
                    .into(),
            ),
            layout::PANEL_RADIUS,
        ))
    }

    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        policy: &WindowManager,
        windows: &mut HashMap<WindowId, ManagedWindow>,
        output: OutputId,
        origin: (i32, i32),
    ) -> (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>) {
        let mut elements = Vec::new();
        let mut surfaces = Vec::new();
        let mut buffers = Vec::new();
        let Some(session) = &self.session else {
            return (elements, surfaces, buffers);
        };
        if session.output != output {
            return (elements, surfaces, buffers);
        }
        let Some(layout) = self.layout(policy) else {
            return (elements, surfaces, buffers);
        };
        let metadata = layout
            .cards
            .iter()
            .filter_map(|card| {
                let (title, app_id) = windows.get(&card.id)?.surface.metadata();
                Some((card.id, title, app_id))
            })
            .collect();
        let mut previous_ids = std::mem::take(&mut self.visuals.preview_ids);
        let mut previews = Vec::new();
        for card in &layout.cards {
            let Some(window) = policy.window(card.id) else {
                continue;
            };
            let Some(managed) = windows.get_mut(&card.id) else {
                continue;
            };
            let generated;
            let snapshot = if managed.snapshot.rect.is_some() && policy.is_visible(card.id) {
                &managed.snapshot
            } else {
                generated =
                    crate::scene::window_snapshot(renderer, managed, window, None, false, None);
                &generated
            };
            let source = snapshot.rect.expect("live snapshot bounds");
            let target = fit(source, card.preview)
                .rounded_rect()
                .expect("preview fits inside the panel");
            previews.push(target);
            let crop = Rectangle::new(
                (target.x() - origin.0, target.y() - origin.1).into(),
                (
                    i32::try_from(target.width()).expect("bounded preview width"),
                    i32::try_from(target.height()).expect("bounded preview height"),
                )
                    .into(),
            );
            for element in &snapshot.elements {
                let key = (card.id, element.id().clone());
                let id = previous_ids.remove(&key).unwrap_or_else(Id::new);
                self.visuals.preview_ids.insert(key, id.clone());
                let element =
                    MotionElement::new(std::rc::Rc::clone(element), source, target.into(), origin)
                        .with_id(id);
                if let Some(element) = RoundedPreview::new(element, crop) {
                    elements.push(element.into());
                }
            }
            buffers.extend(snapshot.buffers.iter().cloned());
            surfaces.push(managed.surface.wl_surface().clone());
        }
        self.visuals.update(
            renderer,
            Chrome {
                layout,
                selected: session.selected,
                hover: session.hover,
                metadata,
                previews,
            },
        );
        let Some(chrome) = &self.visuals.chrome else {
            return (elements, surfaces, buffers);
        };
        if let Some(texture) = &self.visuals.texture {
            elements.push(
                TextureRenderElement::from_texture_buffer(
                    (
                        f64::from(chrome.layout.panel.x() - origin.0 - i32::from(SHADOW_MARGIN)),
                        f64::from(chrome.layout.panel.y() - origin.1 - i32::from(SHADOW_MARGIN)),
                    ),
                    texture,
                    None,
                    None,
                    None,
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        (elements, surfaces, buffers)
    }
}

fn fit(source: Rect, target: Rect) -> VisualRect {
    let scale = (f64::from(target.width()) / f64::from(source.width()))
        .min(f64::from(target.height()) / f64::from(source.height()));
    let w = f64::from(source.width()) * scale;
    let h = f64::from(source.height()) * scale;
    VisualRect {
        x: f64::from(target.x()) + (f64::from(target.width()) - w) / 2.0,
        y: f64::from(target.y()) + (f64::from(target.height()) - h) / 2.0,
        w,
        h,
        opacity: 1.0,
    }
}

impl Chrome {
    fn pixels(&self, icons: &mut Icons, shadows: &mut Shadows) -> Vec<u8> {
        let panel = self.layout.panel;
        let (width, height) = (panel.width(), panel.height());
        let raster_width = width + u32::from(SHADOW_MARGIN) * 2;
        let raster_height = height + u32::from(SHADOW_MARGIN) * 2;
        let mut canvas = Canvas::new(raster_width, raster_height);
        let bounds = local(panel, panel);
        canvas.shadow(bounds, SHADOW_MARGIN, 10, shadows);
        canvas.rounded_rect(bounds, layout::PANEL_RADIUS, Some([32, 32, 32, 64]));
        let mut border = Canvas::new(raster_width, raster_height);
        border.rounded_rect(bounds, layout::PANEL_RADIUS, Some([96, 96, 96, 128]));
        if let Some(inner) = inset(bounds) {
            border.rounded_rect(inner, layout::PANEL_RADIUS - 1.0, None);
        }
        canvas.overlay(&border);
        for card in &self.layout.cards {
            let rect = local(card.rect, panel);
            let (x, y) = (rect.x(), rect.y());
            if self.selected == card.id {
                canvas.rounded_rect(rect, 5.0, Some([255, 255, 255, 38]));
            }
            let close_x = card.close.x() - panel.x() + i32::from(SHADOW_MARGIN);
            let close_y = card.close.y() - panel.y() + i32::from(SHADOW_MARGIN);
            if let Some((_, title, app_id)) = self.metadata.iter().find(|(id, _, _)| *id == card.id)
            {
                canvas.blit(
                    x + layout::CARD_PADDING + 3,
                    y + layout::CARD_PADDING + 3,
                    layout::ICON_SIZE,
                    layout::ICON_SIZE,
                    icons.get(app_id),
                );
                let title = if title.is_empty() {
                    if app_id.is_empty() {
                        "Untitled window"
                    } else {
                        app_id
                    }
                } else {
                    title
                };
                let title_x = x + layout::CARD_PADDING + 39;
                canvas.text(
                    title,
                    title_x,
                    y + layout::CARD_PADDING,
                    u32::try_from((close_x - title_x - 8).max(0))
                        .expect("bounded title width")
                        .min(layout::TITLE_WIDTH),
                );
            }
            canvas.close_button(close_x, close_y, self.hover == Some(Hit::Close(card.id)));
        }
        for preview in &self.previews {
            canvas.shadow(local(*preview, panel), 5, 4, shadows);
        }
        if let Some(page) = &self.layout.page {
            canvas.text(
                page,
                i32::try_from(width.saturating_sub(100) / 2).expect("bounded panel")
                    + i32::from(SHADOW_MARGIN),
                i32::try_from(height).expect("bounded panel")
                    - layout::PADDING
                    - layout::PAGE_HEIGHT
                    + i32::from(SHADOW_MARGIN),
                100,
            );
        }
        canvas.into_bgra()
    }
}

/// The rectangle without its outer 1 px border, or `None` when nothing remains inside it.
fn inset(rect: Rect) -> Option<Rect> {
    Rect::new(
        rect.x() + 1,
        rect.y() + 1,
        rect.width().checked_sub(2).filter(|w| *w > 0)?,
        rect.height().checked_sub(2).filter(|h| *h > 0)?,
    )
    .ok()
}

fn local(rect: Rect, panel: Rect) -> Rect {
    Rect::new(
        rect.x() - panel.x() + i32::from(SHADOW_MARGIN),
        rect.y() - panel.y() + i32::from(SHADOW_MARGIN),
        rect.width(),
        rect.height(),
    )
    .expect("rectangle inside bounded panel")
}
