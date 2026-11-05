//! Cached rounded switcher chrome masks live, aspect-preserving window thumbnails.
use super::{
    Hit, WindowSwitcher,
    canvas::Canvas,
    icons::Icons,
    layout::{self, Layout},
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
            utils::CropRenderElement,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Rectangle, Transform},
};
use std::collections::HashMap;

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
}

impl Visuals {
    pub(super) fn clear(&mut self) {
        self.chrome = None;
        self.texture = None;
        self.preview_ids.clear();
    }
    fn update(&mut self, renderer: &mut VulkanRenderer, chrome: Chrome) {
        if self.chrome.as_ref() != Some(&chrome) {
            let pixels = chrome.pixels(&mut self.icons);
            match TextureBuffer::from_memory(
                renderer,
                &pixels,
                Fourcc::Argb8888,
                (
                    i32::try_from(chrome.layout.panel.width()).expect("bounded panel"),
                    i32::try_from(chrome.layout.panel.height()).expect("bounded panel"),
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
        let mut previews = Vec::new();
        let mut previous_ids = std::mem::take(&mut self.visuals.preview_ids);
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
                if let Some(element) = CropRenderElement::from_element(element, 1.0, crop) {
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
            // Chrome is above the previews so its rounded cutouts mask their corners.
            elements.insert(
                0,
                TextureRenderElement::from_texture_buffer(
                    (
                        f64::from(chrome.layout.panel.x() - origin.0),
                        f64::from(chrome.layout.panel.y() - origin.1),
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
    fn pixels(&self, icons: &mut Icons) -> Vec<u8> {
        let panel = self.layout.panel;
        let (width, height) = (panel.width(), panel.height());
        let mut canvas = Canvas::new(width, height);
        canvas.rounded_rect(local(panel, panel), 15.0, Some([80, 80, 80, 255]));
        if let Ok(inner) = Rect::new(1, 1, width.saturating_sub(2), height.saturating_sub(2)) {
            canvas.rounded_rect(inner, 14.0, Some([32, 32, 32, 255]));
        }
        for card in &self.layout.cards {
            let rect = local(card.rect, panel);
            let (x, y) = (rect.x(), rect.y());
            let selected = self.selected == card.id;
            let hovered =
                matches!(self.hover, Some(Hit::Window(id) | Hit::Close(id)) if id == card.id);
            if selected || hovered {
                canvas.rounded_rect(rect, 5.0, Some([43, 43, 43, 255]));
            }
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
                canvas.text(
                    title,
                    x + 49,
                    y + layout::CARD_PADDING,
                    rect.width().saturating_sub(94).min(240),
                );
            }
            let close_x = card.close.x() - panel.x();
            let close_y = card.close.y() - panel.y();
            canvas.close_button(close_x, close_y, self.hover == Some(Hit::Close(card.id)));
        }
        for preview in &self.previews {
            canvas.rounded_rect(local(*preview, panel), 4.0, None);
        }
        if let Some(page) = &self.layout.page {
            canvas.text(
                page,
                i32::try_from(width.saturating_sub(100) / 2).expect("bounded panel"),
                i32::try_from(height).expect("bounded panel")
                    - layout::PADDING
                    - layout::PAGE_HEIGHT,
                100,
            );
        }
        canvas.into_bgra()
    }
}

fn local(rect: Rect, panel: Rect) -> Rect {
    Rect::new(
        rect.x() - panel.x(),
        rect.y() - panel.y(),
        rect.width(),
        rect.height(),
    )
    .expect("rectangle inside bounded panel")
}
