//! Rectangle screenshots: Super+Shift+S freezes every output, a drag selects a rectangle on one
//! of them, and the selection goes to the clipboard as a PNG and to `~/Pictures/Screenshots`.
//!
//! The first frame each output draws after the shortcut renders its desktop without cursors into
//! an offscreen buffer and reads it back, so the selection is cut from exactly what was frozen.
//! Until the selection ends, outputs show their frozen picture dimmed outside the selection, and
//! no client receives pointer or keyboard input. Keyboard focus stays where it was, so popups that
//! close when they lose it, such as Start, stay in the picture, and the Alt+Tab switcher stays
//! open when the shortcut comes while it shows. A click without a drag takes the whole output,
//! and Escape or the right button cancels. Encoding and saving run on a worker thread; the
//! clipboard offer starts once the PNG exists.
use crate::state::State;
use anyhow::{Context as _, Result};
use floaters_core::{OutputId, Rect};
use smithay::{
    backend::renderer::element::{
        Kind,
        solid::{SolidColorBuffer, SolidColorRenderElement},
        texture::TextureBuffer,
    },
    reexports::calloop::channel,
    utils::{Logical, Point},
    wayland::selection::SelectionTarget,
    xwayland::xwm::XwmId,
};
use std::{
    collections::HashMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The only type the screenshot offers on the clipboard.
const PNG: &str = "image/png";
/// How dark the frozen picture gets outside the selection.
const DIM: [f32; 4] = [0.0, 0.0, 0.0, 0.45];
const BORDER: [f32; 4] = [1.0, 1.0, 1.0, 0.9];
const BORDER_WIDTH: i32 = 2;
/// A selection narrower or shorter than this is a click, which takes the whole output.
const CLICK: i32 = 4;

/// Who owns the clipboard when the compositor itself set it.
#[derive(Clone)]
pub(crate) enum SelectionOwner {
    /// An X11 client's selection, served through Xwayland.
    X11(XwmId),
    /// A screenshot, served from memory.
    Image(Arc<[u8]>),
}

/// One output's frozen picture.
pub(crate) struct Frozen {
    /// The picture to draw; `None` when rendering it failed, and the live desktop shows instead.
    texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
    /// The picture's pixels, premultiplied BGRA rows of `width` pixels.
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    /// The output's logical size, which the picture's `width` by `height` pixels cover.
    logical: (i32, i32),
    /// The dimmed bands around the selection: above, below, left and right.
    dims: [SolidColorBuffer; 4],
    /// The selection's outline: top, bottom, left and right.
    borders: [SolidColorBuffer; 4],
}

impl Frozen {
    pub(crate) fn new(
        texture: Option<TextureBuffer<floaters_vulkan::VulkanTexture>>,
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        logical: (i32, i32),
    ) -> Self {
        Self {
            texture,
            pixels,
            width,
            height,
            logical,
            dims: Default::default(),
            borders: Default::default(),
        }
    }
}

/// A screenshot in progress.
#[derive(Default)]
pub(crate) struct Screenshot {
    frozen: HashMap<OutputId, Frozen>,
    /// The output and global point where the drag started.
    anchor: Option<(OutputId, Point<f64, Logical>)>,
}

impl Screenshot {
    /// Whether `output` still needs its picture frozen.
    pub(crate) fn needs_frame(&self, output: OutputId) -> bool {
        !self.frozen.contains_key(&output)
    }

    pub(crate) fn freeze(&mut self, output: OutputId, frozen: Frozen) {
        self.frozen.insert(output, frozen);
    }

    /// The selection in global coordinates while a drag runs on `output`, or `None`.
    fn selection(&self, pointer: Point<f64, Logical>, bounds: Rect) -> Option<Rect> {
        let (_, anchor) = self.anchor?;
        Some(span(anchor, pointer, bounds))
    }

    /// Front-to-back overlay elements of `output`: the outline, the dimmed bands and the frozen
    /// picture. `None` when the picture failed, so the caller draws the live desktop beneath.
    pub(crate) fn elements(
        &mut self,
        output: OutputId,
        bounds: Rect,
        pointer: Point<f64, Logical>,
        origin: (i32, i32),
    ) -> (Vec<crate::scene::SceneElement>, bool) {
        let dragging_here = self.anchor.is_some_and(|(anchor, _)| anchor == output);
        let selection = self
            .selection(pointer, bounds)
            .filter(|_| dragging_here)
            .map(|rect| {
                Rect::new(
                    rect.x() - bounds.x(),
                    rect.y() - bounds.y(),
                    rect.width(),
                    rect.height(),
                )
                .unwrap_or(rect)
            });
        let Some(frozen) = self.frozen.get_mut(&output) else {
            return (Vec::new(), false);
        };
        let (width, height) = (
            i32::try_from(bounds.width()).unwrap_or(i32::MAX),
            i32::try_from(bounds.height()).unwrap_or(i32::MAX),
        );
        let (bands, outline) = match selection {
            Some(rect) => {
                let (x, y) = (rect.x(), rect.y());
                let (w, h) = (
                    i32::try_from(rect.width()).unwrap_or(0),
                    i32::try_from(rect.height()).unwrap_or(0),
                );
                (
                    [
                        (0, 0, width, y),
                        (0, y + h, width, height - y - h),
                        (0, y, x, h),
                        (x + w, y, width - x - w, h),
                    ],
                    [
                        (x, y, w, BORDER_WIDTH),
                        (x, y + h - BORDER_WIDTH, w, BORDER_WIDTH),
                        (x, y, BORDER_WIDTH, h),
                        (x + w - BORDER_WIDTH, y, BORDER_WIDTH, h),
                    ],
                )
            }
            None => (
                [
                    (0, 0, width, height),
                    (0, 0, 0, 0),
                    (0, 0, 0, 0),
                    (0, 0, 0, 0),
                ],
                [(0, 0, 0, 0); 4],
            ),
        };
        let mut elements = Vec::new();
        for (buffers, rects, color) in [
            (&mut frozen.borders, outline, BORDER),
            (&mut frozen.dims, bands, DIM),
        ] {
            for (buffer, (x, y, w, h)) in buffers.iter_mut().zip(rects) {
                if w <= 0 || h <= 0 {
                    continue;
                }
                buffer.update((w, h), color);
                elements.push(
                    SolidColorRenderElement::from_buffer(
                        buffer,
                        (x + bounds.x() - origin.0, y + bounds.y() - origin.1),
                        1.0,
                        1.0,
                        Kind::Unspecified,
                    )
                    .into(),
                );
            }
        }
        let Some(texture) = &frozen.texture else {
            return (elements, false);
        };
        elements.push(
            crate::scene::texture_in(
                (
                    f64::from(bounds.x() - origin.0),
                    f64::from(bounds.y() - origin.1),
                ),
                texture,
                (
                    i32::try_from(frozen.width).unwrap_or(i32::MAX),
                    i32::try_from(frozen.height).unwrap_or(i32::MAX),
                ),
                frozen.logical,
                Kind::Unspecified,
            )
            .into(),
        );
        (elements, true)
    }

    /// The selected pixels of `output` as straight RGBA rows, `rect` being output-local in
    /// logical pixels. A scaled output's picture has more pixels than logical ones, and the
    /// crop keeps them all.
    fn crop(&self, output: OutputId, rect: Rect) -> Option<(Vec<u8>, u32, u32)> {
        let frozen = self.frozen.get(&output)?;
        // Logical edge `edge` of a side `logical` long, in a picture `pixels` wide.
        let physical = |edge: i64, pixels: u32, logical: i32| -> Option<u32> {
            let logical = i64::from(logical);
            if logical <= 0 {
                return None;
            }
            u32::try_from(edge * i64::from(pixels) / logical).ok()
        };
        let left = physical(i64::from(rect.x()), frozen.width, frozen.logical.0)?;
        let top = physical(i64::from(rect.y()), frozen.height, frozen.logical.1)?;
        let right = physical(
            i64::from(rect.x()) + i64::from(rect.width()),
            frozen.width,
            frozen.logical.0,
        )?;
        let bottom = physical(
            i64::from(rect.y()) + i64::from(rect.height()),
            frozen.height,
            frozen.logical.1,
        )?;
        let (x, y) = (left, top);
        let width = right.checked_sub(left)?.min(frozen.width.checked_sub(x)?);
        let height = bottom.checked_sub(top)?.min(frozen.height.checked_sub(y)?);
        if width == 0 || height == 0 {
            return None;
        }
        let stride = usize::try_from(frozen.width).ok()? * 4;
        let mut pixels = Vec::with_capacity(usize::try_from(width * height).ok()? * 4);
        for row in y..y + height {
            let start = usize::try_from(row).ok()? * stride + usize::try_from(x).ok()? * 4;
            let line = frozen
                .pixels
                .get(start..start + usize::try_from(width).ok()? * 4)?;
            for [blue, green, red, _] in line.as_chunks::<4>().0 {
                // B, G, R, A in memory; the desktop is opaque, so premultiplied equals straight.
                pixels.extend_from_slice(&[*red, *green, *blue, 255]);
            }
        }
        Some((pixels, width, height))
    }
}

/// The rectangle between `a` and `b`, both clamped to `bounds`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "points are clamped to output bounds, which fit i32"
)]
fn span(a: Point<f64, Logical>, b: Point<f64, Logical>, bounds: Rect) -> Rect {
    let clamp_x =
        |x: f64| (x.floor() as i32).clamp(bounds.x(), bounds.x() + bounds.width().cast_signed());
    let clamp_y =
        |y: f64| (y.floor() as i32).clamp(bounds.y(), bounds.y() + bounds.height().cast_signed());
    let (ax, bx) = (clamp_x(a.x), clamp_x(b.x));
    let (ay, by) = (clamp_y(a.y), clamp_y(b.y));
    Rect::new(ax.min(bx), ay.min(by), ax.abs_diff(bx), ay.abs_diff(by)).unwrap_or(bounds)
}

/// Where screenshots are saved: `~/Pictures/Screenshots`.
fn directory() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(Path::new(&home).join("Pictures").join("Screenshots"))
}

/// A new file in `directory` named after the local time, numbered when the name is taken.
fn create_file(directory: &Path) -> Result<(std::fs::File, PathBuf)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let stamp = chrono::Local::now().format("Screenshot %Y-%m-%d %H-%M-%S");
    for attempt in 1..=100 {
        let name = if attempt == 1 {
            format!("{stamp}.png")
        } else {
            format!("{stamp} ({attempt}).png")
        };
        let path = directory.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
        }
    }
    anyhow::bail!("a hundred screenshots already carry this second's name")
}

/// Encodes straight RGBA `pixels` as a PNG and saves it, returning the PNG and its path.
fn encode_and_save(pixels: Vec<u8>, width: u32, height: u32) -> Result<(Arc<[u8]>, PathBuf)> {
    let size = resvg::tiny_skia::IntSize::from_wh(width, height).context("screenshot size")?;
    let png: Arc<[u8]> = resvg::tiny_skia::Pixmap::from_vec(pixels, size)
        .context("screenshot pixel buffer")?
        .encode_png()
        .context("encode the screenshot")?
        .into();
    let directory = directory().context("HOME is not set")?;
    let (mut file, path) = create_file(&directory)?;
    file.write_all(&png)?;
    file.sync_all()?;
    Ok((png, path))
}

impl State {
    /// Freezes the outputs for a rectangle screenshot.
    pub(crate) fn start_screenshot(&mut self) {
        if self.screenshot.is_some()
            || self.is_locked()
            || self.secure.is_active()
            || self.confirm.is_some()
            || self.recovery_prompt.is_some()
        {
            return;
        }
        self.cancel_pointer_input();
        self.screenshot = Some(Screenshot::default());
        self.cursor_override = Some(smithay::input::pointer::CursorIcon::Crosshair);
        self.update_cursor();
        self.request_redraw();
    }

    /// Ends the screenshot without taking a picture.
    pub(crate) fn cancel_screenshot(&mut self) {
        if self.screenshot.take().is_some() {
            self.motion(self.pointer_location, self.clock.now().as_millis());
            self.request_redraw();
        }
    }

    /// Redraws the selection after the pointer moved.
    pub(crate) fn screenshot_motion(&mut self) {
        if self
            .screenshot
            .as_ref()
            .is_some_and(|shot| shot.anchor.is_some())
        {
            self.request_redraw();
        }
    }

    /// Handles a button while a screenshot runs; `false` when none does.
    pub(crate) fn screenshot_button(
        &mut self,
        button: u32,
        state: smithay::backend::input::ButtonState,
    ) -> bool {
        use smithay::backend::input::ButtonState;
        const LEFT: u32 = 0x110;
        if self.screenshot.is_none() {
            return false;
        }
        match (button, state) {
            (LEFT, ButtonState::Pressed) => {
                let pointer = self.pointer_location;
                let anchor = self
                    .output_areas()
                    .into_iter()
                    .find(|(_, area)| area.contains(pointer.x, pointer.y))
                    .map(|(output, _)| (output, pointer));
                if let Some(shot) = &mut self.screenshot {
                    shot.anchor = anchor;
                }
                self.request_redraw();
            }
            (LEFT, ButtonState::Released) => {
                // Ignore releasing a button that was already held before the screenshot began.
                if self
                    .screenshot
                    .as_ref()
                    .is_some_and(|shot| shot.anchor.is_some())
                {
                    self.finish_screenshot();
                }
            }
            (_, ButtonState::Pressed) => self.cancel_screenshot(),
            (_, ButtonState::Released) => {}
        }
        true
    }

    /// Cuts the selection from the frozen picture, then saves and copies it in the background.
    fn finish_screenshot(&mut self) {
        let Some(shot) = self.screenshot.take() else {
            return;
        };
        self.motion(self.pointer_location, self.clock.now().as_millis());
        self.request_redraw();
        let Some((output, anchor)) = shot.anchor else {
            return;
        };
        let Some(bounds) = self.policy.output_bounds(output) else {
            return;
        };
        let selected = span(anchor, self.pointer_location, bounds);
        let selected =
            if selected.width().cast_signed() < CLICK || selected.height().cast_signed() < CLICK {
                bounds
            } else {
                selected
            };
        let local = Rect::new(
            selected.x() - bounds.x(),
            selected.y() - bounds.y(),
            selected.width(),
            selected.height(),
        );
        let Some((pixels, width, height)) = local.ok().and_then(|rect| shot.crop(output, rect))
        else {
            tracing::warn!("screenshot: the output's picture was not frozen");
            return;
        };
        let (sender, receiver) = channel::channel::<Result<(Arc<[u8]>, PathBuf)>>();
        let inserted = self.handle.insert_source(receiver, |event, (), state| {
            if let channel::Event::Msg(result) = event {
                match result {
                    Ok((png, path)) => {
                        tracing::info!(path = %path.display(), "saved a screenshot");
                        state.copy_image(png);
                    }
                    Err(error) => tracing::warn!(%error, "save the screenshot"),
                }
            }
        });
        if let Err(error) = inserted {
            tracing::warn!(error = %error.error, "receive the encoded screenshot");
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("screenshot".into())
            .spawn(move || {
                let _ = sender.send(encode_and_save(pixels, width, height));
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "start the screenshot encoder");
        }
    }

    /// Offers `png` on the clipboard to Wayland and X11 clients.
    fn copy_image(&mut self, png: Arc<[u8]>) {
        smithay::wayland::selection::data_device::set_data_device_selection(
            &self.display,
            &self.seat,
            vec![PNG.to_owned()],
            SelectionOwner::Image(png),
        );
        if let Some(wm) = &mut self.xwayland.wm
            && let Err(error) =
                wm.new_selection(SelectionTarget::Clipboard, Some(vec![PNG.to_owned()]))
        {
            tracing::debug!(?error, "offer the screenshot to X11");
        }
    }
}

/// Writes a compositor-owned clipboard `png` to `fd` on a worker thread when `mime_type` asks
/// for it; a slow reader can't stall the compositor.
pub(crate) fn send_image(png: &Arc<[u8]>, mime_type: &str, fd: std::os::fd::OwnedFd) {
    if mime_type != PNG {
        return;
    }
    let png = Arc::clone(png);
    let spawned = std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            if let Err(error) = std::fs::File::from(fd).write_all(&png) {
                tracing::debug!(%error, "send the screenshot to a pasting client");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "start the clipboard writer");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_spans_its_corners_inside_the_output() {
        let bounds = Rect::new(100, 0, 1000, 800).unwrap();
        let point = |x: f64, y: f64| Point::<f64, Logical>::from((x, y));
        assert_eq!(
            span(point(500.4, 300.9), point(200.0, 100.0), bounds),
            Rect::new(200, 100, 300, 200).unwrap()
        );
        assert_eq!(
            span(point(50.0, -20.0), point(1500.0, 900.0), bounds),
            bounds,
            "corners outside the output stop at its edges"
        );
    }

    #[test]
    fn crops_turn_bgra_rows_into_rgba() {
        let mut shot = Screenshot::default();
        // A 3 by 2 picture whose pixels are B = column, G = row, R = 9.
        let pixels = (0..2u8)
            .flat_map(|row| (0..3u8).flat_map(move |column| [column, row, 9, 255]))
            .collect();
        shot.freeze(OutputId(1), Frozen::new(None, pixels, 3, 2, (3, 2)));
        let (rgba, width, height) = shot
            .crop(OutputId(1), Rect::new(1, 1, 5, 5).unwrap())
            .unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(rgba, [9, 1, 1, 255, 9, 1, 2, 255]);
        assert!(
            shot.crop(OutputId(2), Rect::new(0, 0, 1, 1).unwrap())
                .is_none()
        );
        // At scale 2 a logical pixel holds two by two picture pixels.
        let pixels = (0..4u8)
            .flat_map(|row| (0..4u8).flat_map(move |column| [column, row, 9, 255]))
            .collect();
        shot.freeze(OutputId(3), Frozen::new(None, pixels, 4, 4, (2, 2)));
        let (rgba, width, height) = shot
            .crop(OutputId(3), Rect::new(1, 0, 1, 1).unwrap())
            .unwrap();
        assert_eq!((width, height), (2, 2));
        assert_eq!(&rgba[..4], [9, 0, 2, 255]);
    }

    #[test]
    fn releasing_an_already_held_primary_button_does_not_dismiss_screenshot() -> Result<()> {
        use smithay::{
            backend::input::ButtonState,
            reexports::{calloop::EventLoop, wayland_server::Display},
        };

        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let bounds = Rect::new(0, 0, 800, 600).unwrap();
        state.policy.add_output(OutputId(1), bounds)?;
        state.test_output_area = Some((OutputId(1), bounds));
        state.pointer_location = (100.0, 100.0).into();

        // Hold primary button before triggering the screenshot tool.
        state.button(0x110, ButtonState::Pressed, 1);
        state.start_screenshot();
        assert!(state.screenshot.is_some());

        // Releasing that already-held button must keep the screenshot tool active.
        state.button(0x110, ButtonState::Released, 2);
        assert!(state.screenshot.is_some());

        // A fresh press and release finishes the screenshot.
        state.button(0x110, ButtonState::Pressed, 3);
        assert!(
            state
                .screenshot
                .as_ref()
                .is_some_and(|shot| shot.anchor.is_some())
        );
        state.button(0x110, ButtonState::Released, 4);
        assert!(state.screenshot.is_none());
        Ok(())
    }
}
