//! Cached opaque switcher chrome and live, aspect-preserving window thumbnails.
use super::{Hit, WindowSwitcher, icons::Icons, layout::Layout};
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
    fn update(
        &mut self,
        renderer: &mut VulkanRenderer,
        font: Option<&ab_glyph::FontArc>,
        chrome: Chrome,
    ) {
        if self.chrome.as_ref() != Some(&chrome) {
            let pixels = chrome.pixels(font, &mut self.icons);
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
        font: Option<&ab_glyph::FontArc>,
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
        let chrome = Chrome {
            layout,
            selected: session.selected,
            hover: session.hover,
            metadata,
        };
        self.visuals.update(renderer, font, chrome);
        let Some(chrome) = &self.visuals.chrome else {
            return (elements, surfaces, buffers);
        };
        let mut previous_ids = std::mem::take(&mut self.visuals.preview_ids);
        for card in &chrome.layout.cards {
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
            let target = fit(source, card.preview);
            let crop = Rectangle::new(
                (
                    target.x - f64::from(origin.0),
                    target.y - f64::from(origin.1),
                )
                    .into(),
                (target.w, target.h).into(),
            )
            .to_i32_round::<i32>();
            for element in &snapshot.elements {
                let key = (card.id, element.id().clone());
                let id = previous_ids.remove(&key).unwrap_or_else(Id::new);
                self.visuals.preview_ids.insert(key, id.clone());
                let element =
                    MotionElement::new(std::rc::Rc::clone(element), source, target, origin)
                        .with_id(id);
                if let Some(element) = CropRenderElement::from_element(element, 1.0, crop) {
                    elements.push(element.into());
                }
            }
            buffers.extend(snapshot.buffers.iter().cloned());
            surfaces.push(managed.surface.wl_surface().clone());
        }
        if let Some(texture) = &self.visuals.texture {
            elements.push(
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
    fn pixels(&self, font: Option<&ab_glyph::FontArc>, icons: &mut Icons) -> Vec<u8> {
        let width = usize::try_from(self.layout.panel.width()).expect("bounded panel");
        let height = usize::try_from(self.layout.panel.height()).expect("bounded panel");
        let mut canvas = Canvas {
            width,
            height,
            pixels: [32, 32, 32, 255].repeat(width * height),
        };
        let title_padding =
            usize::try_from(super::layout::TITLE_PADDING).expect("fixed title padding");
        for card in &self.layout.cards {
            let x =
                usize::try_from(card.rect.x() - self.layout.panel.x()).expect("card inside panel");
            let y =
                usize::try_from(card.rect.y() - self.layout.panel.y()).expect("card inside panel");
            let w = usize::try_from(card.rect.width()).expect("bounded card");
            let h = usize::try_from(card.rect.height()).expect("bounded card");
            let selected = self.selected == card.id;
            let hovered =
                matches!(self.hover, Some(Hit::Window(id) | Hit::Close(id)) if id == card.id);
            canvas.fill(
                x,
                y,
                w,
                h,
                if selected {
                    [244, 244, 244, 255]
                } else {
                    [100, 100, 100, 255]
                },
            );
            canvas.fill(
                x + 2,
                y + 2,
                w.saturating_sub(4),
                h.saturating_sub(4),
                if selected || hovered {
                    [64, 64, 64, 255]
                } else {
                    [40, 40, 40, 255]
                },
            );
            if let Some((_, title, app_id)) = self.metadata.iter().find(|(id, _, _)| *id == card.id)
            {
                canvas.blit(
                    x + 8 + title_padding,
                    y + 6 + title_padding,
                    24,
                    24,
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
                    font,
                    title,
                    x + 26 + title_padding,
                    y + 2 + title_padding,
                    w.saturating_sub(58 + title_padding * 2),
                );
            }
            let close_x = usize::try_from(card.close.x() - self.layout.panel.x())
                .expect("close inside panel");
            let close_y = usize::try_from(card.close.y() - self.layout.panel.y())
                .expect("close inside panel");
            canvas.close_button(close_x, close_y, self.hover == Some(Hit::Close(card.id)));
        }
        if let Some(page) = &self.layout.page {
            canvas.text(
                font,
                page,
                width.saturating_sub(100) / 2,
                height.saturating_sub(
                    usize::try_from(super::layout::PADDING + super::layout::PAGE_HEIGHT)
                        .expect("fixed footer height"),
                ),
                100,
            );
        }
        canvas.pixels
    }
}

struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}
impl Canvas {
    fn close_button(&mut self, x: usize, y: usize, hovered: bool) {
        if hovered {
            self.fill(x, y, 30, 30, [35, 35, 232, 255]);
        }
        for d in 0..10 {
            self.fill(x + 10 + d, y + 10 + d, 1, 1, [245, 245, 245, 255]);
            self.fill(x + 19 - d, y + 10 + d, 1, 1, [245, 245, 245, 255]);
        }
    }

    fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, color: [u8; 4]) {
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                let offset = (row * self.width + column) * 4;
                self.pixels[offset..offset + 4].copy_from_slice(&color);
            }
        }
    }
    fn blit(&mut self, x: usize, y: usize, width: usize, height: usize, pixels: &[u8]) {
        for row in 0..height.min(self.height.saturating_sub(y)) {
            for column in 0..width.min(self.width.saturating_sub(x)) {
                let source = (row * width + column) * 4;
                let target = ((row + y) * self.width + x + column) * 4;
                let alpha = u16::from(pixels[source + 3]);
                for channel in 0..3 {
                    self.pixels[target + channel] = u8::try_from(
                        u16::from(pixels[source + channel])
                            + u16::from(self.pixels[target + channel]) * (255 - alpha) / 255,
                    )
                    .expect("premultiplied color");
                }
            }
        }
    }
    fn text(
        &mut self,
        font: Option<&ab_glyph::FontArc>,
        text: &str,
        x: usize,
        y: usize,
        width: usize,
    ) {
        let line = crate::text::title_pixels(font, text, width + 132, true);
        let mut cropped = Vec::with_capacity(width * 32 * 4);
        for row in 0..32 {
            cropped.extend_from_slice(
                &line[row * (width + 132) * 4..(row * (width + 132) + width) * 4],
            );
        }
        self.blit(x, y, width, 32, &cropped);
    }
}
