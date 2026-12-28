//! Server-side title bars, drawn like `ThornyUI`'s built-in client title bar.
//!
//! A title bar is a `ThornyUI` scene rendered on the CPU by its software renderer, so the type,
//! glyphs and anti-aliasing match what a `ThornyUI` application draws for itself: the window's
//! icon and title from the left edge, minimize, maximize and close buttons 46 logical pixels
//! wide at the right. A floating window's title bar has rounded top corners. Colors come from the dark `ThornyUI` theme, except the fill, which the
//! `[decorations]` settings choose.
//!
//! Window icons load on a worker thread; until one arrives the title bar draws without it.
use crate::input::actions::Action;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::{Arc, mpsc},
};
use thornyui::{
    Bounds, FontWeight, Glyph, Glyphs, Image, Rgba, Scene, TextStyle, TextSystem, Theme,
    ThemeOptions, controls,
    geometry::{coordinate, physical_side},
    software::{ChannelOrder, render_into},
    theme::{LINE_HEIGHT, TEXT_CONTROL},
};

/// Width of each window button, in logical pixels.
pub(crate) const BUTTON_WIDTH: i32 = 46;
/// Radius of a floating window's corners, in logical pixels: `ThornyUI`'s window radius.
pub(crate) const WINDOW_RADIUS: f32 = 10.0;
/// Space between the bar's left edge and the icon.
const EDGE: f32 = 12.0;
/// Space between the icon and the title, and between the title and the buttons.
const GAP: f32 = 8.0;
/// Side of the window icon.
const ICON: u32 = 16;
/// Side of a button glyph.
const GLYPH: u32 = 20;

/// Everything a title bar shows.
#[derive(Clone, Debug)]
pub(crate) struct TitleBar<'a> {
    pub(crate) title: &'a str,
    /// Logical size.
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Physical pixels per logical pixel.
    pub(crate) scale: f64,
    pub(crate) focused: bool,
    pub(crate) hover: Option<Action>,
    pub(crate) maximized: bool,
    /// Whether the top corners are rounded, as on a floating window.
    pub(crate) rounded: bool,
    /// The bar's opaque fill.
    pub(crate) fill: [f32; 4],
    pub(crate) icon: Option<Arc<Image>>,
}

/// The physical size of a title bar `width` × `height` logical pixels drawn at `scale`.
///
/// The height rounds up: the window's content starts that many pixels below the bar's top edge
/// or one fewer, depending on where the window sits, and covers the spare row.
pub(crate) fn physical_size(width: u32, height: u32, scale: f64) -> (u32, u32) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "title bars are at most 4096 logical pixels wide and scales at most 3"
    )]
    let whole = |length: f64| length.max(1.0) as u32;
    (
        whole((f64::from(width) * scale).round()),
        // A product that is whole but for float error must not gain a row.
        whole((f64::from(height) * scale - 1e-6).ceil()),
    )
}

/// Draws `bar` into premultiplied BGRA pixels of [`physical_size`].
pub(crate) fn pixels(bar: &TitleBar<'_>) -> Vec<u8> {
    paint(bar.width, bar.height, bar.scale, |painter, scene| {
        painter.build(scene, bar);
    })
}

/// Premultiplied BGRA pixels of [`physical_size`] for a picture of `width` × `height` logical
/// pixels at `scale`, drawn by `build` with the typeface, glyphs and theme of title bars.
pub(crate) fn paint(
    width: u32,
    height: u32,
    scale: f64,
    build: impl FnOnce(&mut Painter, &mut Scene),
) -> Vec<u8> {
    paint_pixels(physical_size(width, height, scale), scale, build)
}

/// Like [`paint`] for a picture of `size` physical pixels.
pub(crate) fn paint_pixels(
    size: (u32, u32),
    scale: f64,
    build: impl FnOnce(&mut Painter, &mut Scene),
) -> Vec<u8> {
    PAINTER.with_borrow_mut(|painter| painter.paint(size, scale, build))
}

/// Runs `use_text` with the typeface and shaping caches of title bars, for laying out what
/// [`paint`] draws later. `use_text` must not call back into this module.
pub(crate) fn with_text<R>(use_text: impl FnOnce(&mut TextSystem) -> R) -> R {
    PAINTER.with_borrow_mut(|painter| use_text(painter.text()))
}

/// The window icon for `spec` at `physical` pixels, or `None` while it loads. A spec lists
/// candidates separated by [`floaters_desktop::icons::CANDIDATE_SEP`].
pub(crate) fn icon(spec: &str, physical: u32) -> Option<Arc<Image>> {
    if spec.is_empty() {
        return None;
    }
    PAINTER.with_borrow_mut(|painter| painter.icon(spec, physical))
}

/// The physical side of a window icon at `scale`.
pub(crate) fn icon_pixels(scale: f64) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "scales are at most 3, well inside f32"
    )]
    let scale = scale as f32;
    physical_side(coordinate(ICON), scale)
}

/// Starts the icon worker. Loaded icons are stored for [`icon`] and `loaded` runs on the event
/// loop, which should redraw title bars.
pub(crate) fn start_icon_loader(
    handle: &smithay::reexports::calloop::LoopHandle<'static, crate::state::State>,
    loaded: fn(&mut crate::state::State),
) {
    use smithay::reexports::calloop::channel;
    let (requests, receive_requests) = mpsc::channel::<(String, u32)>();
    let (results, receive_results) = channel::channel::<(String, u32, Arc<Image>)>();
    let inserted = handle.insert_source(receive_results, move |event, (), state| {
        if let channel::Event::Msg((spec, size, image)) = event {
            PAINTER.with_borrow_mut(|painter| {
                painter.pending.remove(&(spec.clone(), size));
                painter.icons.insert((spec, size), image);
            });
            loaded(state);
        }
    });
    if let Err(error) = inserted {
        tracing::warn!(error = %error.error, "receive window icons");
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("window icons".into())
        .spawn(move || {
            while let Ok((spec, size)) = receive_requests.recv() {
                let image = floaters_desktop::icons::load(&spec, size);
                if results.send((spec, size, image)).is_err() {
                    break;
                }
            }
        });
    match spawned {
        Ok(_) => PAINTER.with_borrow_mut(|painter| painter.requests = Some(requests)),
        Err(error) => tracing::warn!(%error, "start the window icon loader"),
    }
}

thread_local! {
    static PAINTER: RefCell<Painter> = RefCell::new(Painter::default());
}

/// The text, glyph and icon caches of everything the event loop draws like a title bar.
pub(crate) struct Painter {
    theme: Theme,
    /// Created for the first title, since it loads the bundled typeface.
    text: Option<TextSystem>,
    glyphs: Glyphs,
    icons: HashMap<(String, u32), Arc<Image>>,
    pending: HashSet<(String, u32)>,
    requests: Option<mpsc::Sender<(String, u32)>>,
}

impl Default for Painter {
    fn default() -> Self {
        Self {
            theme: Theme::new(ThemeOptions::default()),
            text: None,
            glyphs: Glyphs::new(),
            icons: HashMap::new(),
            pending: HashSet::new(),
            requests: None,
        }
    }
}

/// Most icons kept; past it the cache starts over, and visible title bars load theirs again.
const MAX_ICONS: usize = 256;

impl Painter {
    fn icon(&mut self, spec: &str, physical: u32) -> Option<Arc<Image>> {
        let key = (floaters_desktop::icons::key(spec), physical);
        if let Some(image) = self.icons.get(&key) {
            return Some(Arc::clone(image));
        }
        let requests = self.requests.as_ref()?;
        if self.pending.len() < MAX_ICONS && !self.pending.contains(&key) {
            if self.icons.len() >= MAX_ICONS {
                self.icons.clear();
            }
            if requests.send(key.clone()).is_ok() {
                self.pending.insert(key);
            }
        }
        None
    }

    /// The typeface and shaping caches.
    pub(crate) fn text(&mut self) -> &mut TextSystem {
        self.text.get_or_insert_with(TextSystem::new)
    }

    /// The colors to draw with.
    pub(crate) fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Draws `glyph` centred in `cell`.
    pub(crate) fn glyph(&mut self, scene: &mut Scene, glyph: Glyph, cell: Bounds, color: Rgba) {
        controls::glyph(scene, &mut self.glyphs, glyph, cell, GLYPH, color);
    }

    /// Draws one line of text vertically centred in `room`, from its left edge or `centred`,
    /// ending in an ellipsis where it doesn't fit.
    pub(crate) fn line(
        &mut self,
        scene: &mut Scene,
        line: &str,
        room: Bounds,
        size: f32,
        centred: bool,
        color: Rgba,
    ) {
        let line = thornyui::text::single_line(line);
        if room.width <= 0.0 || line.is_empty() {
            return;
        }
        let text = self.text();
        let style = TextStyle {
            line_height: LINE_HEIGHT,
            ..TextStyle::single_line(size, FontWeight::SEMIBOLD)
        };
        let layout = text.layout_text(&line, &style, Some(room.width), scene.scale());
        let indent = if centred {
            ((room.width - layout.width()) / 2.0).max(0.0)
        } else {
            0.0
        };
        let y = room.y + (room.height - layout.line_height()) / 2.0;
        scene.push_clip(room);
        scene.text_layout(&layout, room.x + indent, y, color);
        scene.pop_clip();
    }

    fn paint(
        &mut self,
        (width, height): (u32, u32),
        scale: f64,
        build: impl FnOnce(&mut Self, &mut Scene),
    ) -> Vec<u8> {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "scales are at most 3, well inside f32"
        )]
        let mut scene = Scene::new(scale as f32);
        build(self, &mut scene);
        let mut out = vec![0; width as usize * height as usize * 4];
        if !render_into(
            &scene,
            width,
            height,
            Rgba::TRANSPARENT,
            &mut out,
            ChannelOrder::Bgra,
        ) {
            tracing::warn!(width, height, "draw a title bar");
        }
        if let Some(text) = &mut self.text {
            text.end_frame();
        }
        out
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "title bar sizes are far below f32's exact integer range"
    )]
    fn build(&mut self, scene: &mut Scene, bar: &TitleBar<'_>) {
        let theme = &self.theme;
        let (width, height) = (bar.width as f32, bar.height as f32);
        let clipped = bar.rounded;
        // Where the bitmap ends, which at a fractional scale can be past the bar's logical size.
        let (pixel_width, _) = physical_size(bar.width, bar.height, bar.scale);
        let right = width.max(pixel_width as f32 / scene.scale());
        if clipped {
            // Extending the clip past the bottom keeps the lower corners square.
            scene.push_rounded_clip(
                Bounds::new(0.0, 0.0, right, height + 2.0 * WINDOW_RADIUS),
                WINDOW_RADIUS,
            );
        }
        let [red, green, blue, alpha] = bar.fill;
        // Fills run a pixel past the bar, so the bitmap's last row and column are solid instead of
        // blending with whatever is behind the window.
        scene.fill(
            Bounds::new(0.0, 0.0, width + 1.0, height + 1.0),
            Rgba {
                red,
                green,
                blue,
                alpha,
            },
        );

        let foreground = |active: bool| {
            if active {
                theme.text_primary
            } else {
                theme.text_muted
            }
        };
        let button = BUTTON_WIDTH as f32;
        let buttons = [
            (Action::Minimize, Glyph::Minimize),
            (
                Action::Maximize,
                if bar.maximized {
                    Glyph::Restore
                } else {
                    Glyph::Maximize
                },
            ),
            (Action::Close, Glyph::Close),
        ];
        let first = width - button * 3.0;
        for (index, (action, glyph)) in buttons.into_iter().enumerate() {
            let cell = Bounds::new(first + button * index as f32, 0.0, button, height);
            let hovered = bar.hover == Some(action);
            let close = action == Action::Close;
            if hovered {
                let spill = if close { 1.0 } else { 0.0 };
                scene.fill(
                    Bounds::new(cell.x, 0.0, button + spill, height + 1.0),
                    if close {
                        theme.destructive
                    } else {
                        theme.hover
                    },
                );
            }
            let color = if close && hovered {
                thornyui::rgba(0xffff_ffff)
            } else {
                foreground(bar.focused || hovered)
            };
            controls::glyph(scene, &mut self.glyphs, glyph, cell, GLYPH, color);
        }

        let mut x = EDGE;
        if let Some(icon) = &bar.icon {
            controls::app_icon(scene, icon, Bounds::new(x, 0.0, ICON as f32, height), ICON);
            x += ICON as f32 + GAP;
        }
        let end = first - GAP;
        self.line(
            scene,
            bar.title,
            Bounds::new(x, 0.0, end - x, height),
            TEXT_CONTROL,
            false,
            foreground(bar.focused),
        );
        if clipped {
            scene.pop_clip();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(rounded: bool, hover: Option<Action>) -> TitleBar<'static> {
        TitleBar {
            title: "Title",
            width: 300,
            height: 32,
            scale: 1.5,
            focused: true,
            hover,
            maximized: false,
            rounded,
            fill: [0.141, 0.141, 0.141, 1.0],
            icon: None,
        }
    }

    fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let at = (y * width + x) as usize * 4;
        pixels[at..at + 4].try_into().expect("four channels")
    }

    #[test]
    fn floating_bars_round_their_top_corners_only() {
        let (width, height) = physical_size(300, 32, 1.5);
        assert_eq!((width, height), (450, 48));
        let rounded = pixels(&bar(true, None));
        assert_eq!(rounded.len(), 450 * 48 * 4);
        assert_eq!(pixel(&rounded, width, 0, 0)[3], 0);
        assert_eq!(pixel(&rounded, width, width - 1, 0)[3], 0);
        assert_eq!(pixel(&rounded, width, 0, height - 2)[3], 255);
        assert_eq!(pixel(&rounded, width, 20, 20)[3], 255);
        let square = pixels(&bar(false, None));
        assert_eq!(pixel(&square, width, 0, 0)[3], 255);
    }

    #[test]
    fn bars_reach_the_content_with_solid_pixels_at_every_scale() {
        let title = crate::scene::TITLE_HEIGHT;
        for units in 120..=360_u16 {
            let scale = crate::config::schema::Scale::from_units(units).expect("valid scale");
            let placement = crate::outputs::layout::ScenePlacement {
                origin: (0, 0),
                scale,
                offset: (0, 0),
            };
            let bar = TitleBar {
                title: "",
                width: 301,
                height: title.unsigned_abs(),
                scale: scale.factor(),
                ..bar(false, Some(Action::Close))
            };
            let (width, height) = physical_size(bar.width, bar.height, bar.scale);
            let tallest = (0..120)
                .map(|y| {
                    let rect = smithay::utils::Rectangle::<i32, smithay::utils::Logical>::new(
                        (0, y).into(),
                        (301, title).into(),
                    );
                    placement.rect(rect).size.h.unsigned_abs()
                })
                .max();
            assert_eq!(tallest, Some(height), "at {units}/120");
            let pixels = pixels(&bar);
            for (x, y) in [(5, height - 1), (width - 1, height - 1), (width - 1, 5)] {
                assert_eq!(
                    pixel(&pixels, width, x, y)[3],
                    255,
                    "({x}, {y}) at {units}/120"
                );
            }
            // The hovered button covers the edge rows too.
            assert_eq!(
                pixel(&pixels, width, width - 1, height - 1),
                [0, 0, 255, 255],
                "at {units}/120"
            );
        }
    }

    #[test]
    fn a_hovered_close_button_fills_its_cell_red_to_the_bottom_edge() {
        let (width, height) = physical_size(300, 32, 1.5);
        let pixels = pixels(&bar(false, Some(Action::Close)));
        // BGRA: the destructive fill is pure red.
        assert_eq!(pixel(&pixels, width, width - 5, 3), [0, 0, 255, 255]);
        assert_eq!(
            pixel(&pixels, width, width - 5, height - 1),
            [0, 0, 255, 255]
        );
        let left = width - 3 * 69;
        assert_ne!(pixel(&pixels, width, left + 3, 3), [0, 0, 255, 255]);
    }

    #[test]
    fn the_title_draws_light_text_after_the_icon_space() {
        let (width, height) = physical_size(300, 32, 1.0);
        let pixels = pixels(&TitleBar {
            scale: 1.0,
            ..bar(false, None)
        });
        let bright = (12..120)
            .flat_map(|x| (0..height).map(move |y| (x, y)))
            .filter(|&(x, y)| pixel(&pixels, width, x, y)[1] > 200)
            .count();
        assert!(bright > 20, "{bright} bright title pixels");
    }
}
