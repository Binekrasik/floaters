//! Themed ARGB cursors and pointer-attached surface bounds, owned by the protocol thread.
mod settings;
mod theme;

pub(crate) use settings::Settings;

use floaters_vulkan::{VulkanRenderer, VulkanTexture};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Element, Id, Kind, RenderElement, UnderlyingStorage,
                memory::MemoryBuffer,
                texture::{TextureBuffer, TextureRenderElement},
            },
            utils::CommitCounter,
        },
    },
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
    wayland::compositor::with_states,
};
use std::{collections::HashMap, sync::Arc, time::Duration};

/// Immutable premultiplied ARGB8888 cursor bitmap shared cheaply with the background SHM capture
/// worker thread when hardware cursor planes are active.
#[derive(Clone)]
pub(crate) struct CursorBitmap {
    pub(crate) pixels: Arc<[u8]>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) hotspot: (i32, i32),
}

pub(crate) struct ThemedCursor {
    pub(crate) settings: Settings,
    cursors: HashMap<CursorIcon, Vec<CursorFrame>>,
    current: CursorIcon,
    frame: usize,
    /// The theme at the sizes scaled outputs need, by scale in 1/120 units.
    scaled_themes: HashMap<u16, theme::Theme>,
    /// Cursors loaded from [`Self::scaled_themes`] on first use; an empty list draws the
    /// unscaled frames stretched.
    scaled: HashMap<(u16, CursorIcon), Vec<CursorFrame>>,
}
struct CursorFrame {
    pixels: MemoryBuffer,
    bitmap: Arc<[u8]>,
    texture: Option<TextureBuffer<VulkanTexture>>,
    size: smithay::utils::Size<i32, Buffer>,
    hotspot: Point<i32, Logical>,
    delay: Duration,
}
impl Default for ThemedCursor {
    fn default() -> Self {
        use CursorIcon::{
            Alias, AllResize, AllScroll, Cell, ColResize, ContextMenu, Copy, Crosshair, Default,
            DndAsk, EResize, EwResize, Grab, Grabbing, Help, Move, NResize, NeResize, NeswResize,
            NoDrop, NotAllowed, NsResize, NwResize, NwseResize, Pointer, Progress, RowResize,
            SResize, SeResize, SwResize, Text, VerticalText, WResize, Wait, ZoomIn, ZoomOut,
        };
        let settings = Settings::desktop();
        let theme = theme::Theme::new(&settings);
        let mut cursors: HashMap<_, Vec<_>> = [
            Default,
            ContextMenu,
            Help,
            Pointer,
            Progress,
            Wait,
            Cell,
            Crosshair,
            Text,
            VerticalText,
            Alias,
            Copy,
            Move,
            NoDrop,
            NotAllowed,
            Grab,
            Grabbing,
            EResize,
            NResize,
            NeResize,
            NwResize,
            SResize,
            SeResize,
            SwResize,
            WResize,
            EwResize,
            NsResize,
            NeswResize,
            NwseResize,
            ColResize,
            RowResize,
            AllScroll,
            ZoomIn,
            ZoomOut,
            DndAsk,
            AllResize,
        ]
        .into_iter()
        .map(|icon| {
            let frames = theme
                .load(icon)
                .unwrap_or_default()
                .into_iter()
                .map(CursorFrame::from_image)
                .collect();
            (icon, frames)
        })
        .collect();
        let default = cursors.entry(Default).or_default();
        if default.is_empty() {
            tracing::warn!("cursor theme has no default pointer; using built-in arrow");
            default.push(CursorFrame::fallback());
        }
        Self {
            settings,
            cursors,
            current: CursorIcon::Default,
            frame: 0,
            scaled_themes: HashMap::new(),
            scaled: HashMap::new(),
        }
    }
}
impl ThemedCursor {
    pub(crate) fn builtin() -> Self {
        Self {
            settings: Settings::builtin(),
            cursors: HashMap::from([(CursorIcon::Default, vec![CursorFrame::fallback()])]),
            current: CursorIcon::Default,
            frame: 0,
            scaled_themes: HashMap::new(),
            scaled: HashMap::new(),
        }
    }
    pub(crate) fn set_x11_cursor(&self, wm: &mut smithay::xwayland::X11Wm) -> anyhow::Result<()> {
        let frame = self
            .cursors
            .get(&CursorIcon::Default)
            .and_then(|frames| frames.first())
            .expect("default cursor is always loaded");
        wm.set_cursor(
            &frame.pixels,
            (u16::try_from(frame.size.w)?, u16::try_from(frame.size.h)?).into(),
            (
                u16::try_from(frame.hotspot.x)?,
                u16::try_from(frame.hotspot.y)?,
            )
                .into(),
        )?;
        Ok(())
    }

    pub(crate) fn select(&mut self, icon: CursorIcon) {
        if self.current == icon {
            return;
        }
        self.current = icon;
        self.frame = 0;
    }

    fn frames(&self) -> &[CursorFrame] {
        self.cursors
            .get(&self.current)
            .filter(|frames| !frames.is_empty())
            .unwrap_or_else(|| {
                self.cursors
                    .get(&CursorIcon::Default)
                    .expect("default cursor is always loaded")
            })
    }

    fn frame(&self) -> &CursorFrame {
        self.frames()
            .get(self.frame)
            .expect("frame index belongs to selected cursor")
    }

    pub(crate) fn frame_delay(&self) -> Option<Duration> {
        (self.frames().len() > 1).then(|| self.frame().delay)
    }

    pub(crate) fn advance(&mut self) {
        self.frame = (self.frame + 1) % self.frames().len();
    }

    /// The current cursor frame's pixel dimensions and hotspot offset.
    pub(crate) fn current_size_and_hotspot(&self) -> ((u32, u32), (i32, i32)) {
        let frame = self.frame();
        (
            (
                u32::try_from(frame.size.w).unwrap_or(1).max(1),
                u32::try_from(frame.size.h).unwrap_or(1).max(1),
            ),
            (frame.hotspot.x, frame.hotspot.y),
        )
    }

    /// Cheap `Arc`-cloned ARGB8888 bitmap of the active themed cursor frame for off-thread SHM
    /// cursor compositing.
    pub(crate) fn current_bitmap(&self) -> Option<CursorBitmap> {
        let frame = self.frame();
        let width = u32::try_from(frame.size.w).ok().filter(|&w| w > 0)?;
        let height = u32::try_from(frame.size.h).ok().filter(|&h| h > 0)?;
        Some(CursorBitmap {
            pixels: Arc::clone(&frame.bitmap),
            width,
            height,
            hotspot: (frame.hotspot.x, frame.hotspot.y),
        })
    }

    fn bounds(&self, position: Point<i32, Logical>) -> Option<Rectangle<i32, Logical>> {
        let frame = self.frame();
        let location = (
            position.x.checked_sub(frame.hotspot.x)?,
            position.y.checked_sub(frame.hotspot.y)?,
        );
        Some(Rectangle::new(
            location.into(),
            frame.size.to_logical(1, Transform::Normal),
        ))
    }

    /// The current frame with its hotspot at the scene-local `location` of an output with
    /// `placement`. A scaled output draws the theme's image for its scale at the image's own
    /// pixel size, with the hotspot on a whole physical pixel, as a [`MemoryCursorElement`]
    /// already in physical pixels.
    pub(crate) fn element(
        &mut self,
        renderer: &mut VulkanRenderer,
        location: Point<f64, Physical>,
        placement: crate::outputs::layout::ScenePlacement,
    ) -> Result<MemoryCursorElement, floaters_vulkan::Error> {
        let key = if self
            .cursors
            .get(&self.current)
            .is_some_and(|frames| !frames.is_empty())
        {
            self.current
        } else {
            CursorIcon::Default
        };
        if placement.scale != crate::config::schema::Scale::ONE
            && let Some(element) = self.scaled_element(renderer, key, location, placement)?
        {
            return Ok(element);
        }
        let frame = self
            .cursors
            .get_mut(&key)
            .and_then(|frames| frames.get_mut(self.frame))
            .expect("selected cursor frame exists");
        if frame.texture.is_none() {
            frame.texture = Some(TextureBuffer::from_memory(
                renderer,
                &frame.pixels,
                Fourcc::Argb8888,
                frame.size,
                false,
                1,
                Transform::Normal,
                None,
            )?);
        }
        Ok(MemoryCursorElement {
            texture: TextureRenderElement::from_texture_buffer(
                location - frame.hotspot.to_f64().to_physical(1.0),
                frame.texture.as_ref().expect("cursor texture initialized"),
                None,
                None,
                None,
                Kind::Cursor,
            ),
            pixels: frame.pixels.clone(),
            physical: false,
        })
    }
}

impl ThemedCursor {
    fn scaled_element(
        &mut self,
        renderer: &mut VulkanRenderer,
        key: CursorIcon,
        location: Point<f64, Physical>,
        placement: crate::outputs::layout::ScenePlacement,
    ) -> Result<Option<MemoryCursorElement>, floaters_vulkan::Error> {
        let units = placement.scale.units();
        if !self.scaled.contains_key(&(units, key)) {
            let settings = &self.settings;
            let theme = self.scaled_themes.entry(units).or_insert_with(|| {
                let size = u32::try_from(u64::from(settings.size) * u64::from(units) / 120)
                    .unwrap_or(settings.size);
                theme::Theme::new(&settings.with_size(size))
            });
            let frames = theme
                .load(key)
                .unwrap_or_default()
                .into_iter()
                .map(CursorFrame::from_image)
                .collect();
            self.scaled.insert((units, key), frames);
        }
        let frame_index = self.frame;
        let Some(frames) = self
            .scaled
            .get_mut(&(units, key))
            .filter(|frames| !frames.is_empty())
        else {
            return Ok(None);
        };
        let index = frame_index % frames.len();
        let frame = &mut frames[index];
        if frame.texture.is_none() {
            frame.texture = Some(TextureBuffer::from_memory(
                renderer,
                &frame.pixels,
                Fourcc::Argb8888,
                frame.size,
                false,
                1,
                Transform::Normal,
                None,
            )?);
        }
        let factor = placement.scale.factor();
        let (x, y) = (
            (location.x * factor).round() + f64::from(placement.offset.0),
            (location.y * factor).round() + f64::from(placement.offset.1),
        );
        Ok(Some(MemoryCursorElement {
            texture: TextureRenderElement::from_texture_buffer(
                Point::<f64, Physical>::from((x, y)) - frame.hotspot.to_f64().to_physical(1.0),
                frame.texture.as_ref().expect("cursor texture initialized"),
                None,
                None,
                None,
                Kind::Cursor,
            ),
            pixels: frame.pixels.clone(),
            physical: true,
        }))
    }
}

impl CursorFrame {
    fn from_image(image: xcursor::parser::Image) -> Self {
        let size = (
            i32::try_from(image.width).expect("bounded cursor width"),
            i32::try_from(image.height).expect("bounded cursor height"),
        )
            .into();
        let mut pixels = image.pixels_rgba;
        for pixel in pixels.as_chunks_mut::<4>().0 {
            *pixel = u32::from_le_bytes(*pixel).to_ne_bytes();
        }
        let bitmap: Arc<[u8]> = Arc::from(pixels.as_slice());
        Self {
            pixels: MemoryBuffer::from_slice(&pixels, Fourcc::Argb8888, size),
            bitmap,
            texture: None,
            size,
            hotspot: (
                i32::try_from(image.xhot).expect("bounded hotspot"),
                i32::try_from(image.yhot).expect("bounded hotspot"),
            )
                .into(),
            delay: Duration::from_millis(u64::from(image.delay.max(1))),
        }
    }

    fn fallback() -> Self {
        let mut pixels = vec![0u8; 16 * 24 * 4];
        for y in 0usize..22 {
            for x in 0..=(y / 2).min(10) {
                let color = if x == 0 || x == y / 2 || y == 21 {
                    0xff00_0000u32
                } else {
                    0xffff_ffff
                };
                pixels[(y * 16 + x) * 4..(y * 16 + x + 1) * 4]
                    .copy_from_slice(&color.to_ne_bytes());
            }
        }
        let bitmap: Arc<[u8]> = Arc::from(pixels.as_slice());
        Self {
            pixels: MemoryBuffer::from_slice(&pixels, Fourcc::Argb8888, (16, 24)),
            bitmap,
            texture: None,
            size: (16, 24).into(),
            hotspot: (0, 0).into(),
            delay: Duration::ZERO,
        }
    }
}

pub(crate) struct DragIcon {
    pub(crate) surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    pub(crate) offset: Point<i32, Logical>,
}

impl DragIcon {
    pub(crate) fn location(
        &self,
        pointer: Point<f64, Logical>,
        origin: (i32, i32),
    ) -> Option<Point<i32, Logical>> {
        let pointer = pointer.to_i32_round::<i32>();
        Some(
            (
                pointer
                    .x
                    .checked_add(self.offset.x)?
                    .checked_sub(origin.0)?,
                pointer
                    .y
                    .checked_add(self.offset.y)?
                    .checked_sub(origin.1)?,
            )
                .into(),
        )
    }

    pub(crate) fn bounds(&self, pointer: Point<f64, Logical>) -> Option<Rectangle<i32, Logical>> {
        surface_bounds(&self.surface, self.location(pointer, (0, 0))?)
    }
}

fn surface_bounds(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    location: Point<i32, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let mut rect = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
    rect.loc.x = rect.loc.x.checked_add(location.x)?;
    rect.loc.y = rect.loc.y.checked_add(location.y)?;
    rect.loc.x.checked_add(rect.size.w)?;
    rect.loc.y.checked_add(rect.size.h)?;
    Some(rect)
}

#[derive(Debug)]
pub(crate) struct MemoryCursorElement {
    texture: TextureRenderElement<VulkanTexture>,
    pixels: MemoryBuffer,
    /// Whether the element is placed in an output's physical pixels and draws 1:1 whatever
    /// scale the damage tracker passes; [`crate::scene::scaled::wrap`] leaves it alone.
    physical: bool,
}

impl MemoryCursorElement {
    pub(crate) const fn is_physical(&self) -> bool {
        self.physical
    }
}
impl Element for MemoryCursorElement {
    fn id(&self) -> &Id {
        self.texture.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.texture.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.texture.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.texture
            .geometry(if self.physical { 1.0.into() } else { scale })
    }
    fn kind(&self) -> Kind {
        // The cursor plane path runs only on unscaled outputs and builds its own element.
        if self.physical {
            Kind::Unspecified
        } else {
            Kind::Cursor
        }
    }
}
impl RenderElement<VulkanRenderer> for MemoryCursorElement {
    fn draw(
        &self,
        frame: &mut floaters_vulkan::VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
    ) -> Result<(), floaters_vulkan::Error> {
        <TextureRenderElement<VulkanTexture> as RenderElement<VulkanRenderer>>::draw(
            &self.texture,
            frame,
            src,
            dst,
            damage,
            opaque,
        )
    }
    fn underlying_storage(&self, _: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        Some(UnderlyingStorage::Memory(&self.pixels))
    }
}

pub(crate) fn bounds(
    image: &CursorImageStatus,
    theme: &ThemedCursor,
    position: Point<f64, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let position = position.to_i32_round::<i32>();
    match image {
        CursorImageStatus::Hidden => None,
        CursorImageStatus::Surface(surface) => surface_cursor_bounds(surface, position),
        CursorImageStatus::Named(_) => theme.bounds(position),
    }
}

/// The hotspot a client set for its cursor `surface`.
pub(crate) fn hotspot(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Point<i32, Logical> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<CursorImageSurfaceData>()
            .and_then(|data| data.lock().ok())
            .map_or(Point::from((0, 0)), |data| data.hotspot)
    })
}

/// Bounds of the cursor `surface` with its hotspot at `position`.
pub(crate) fn surface_cursor_bounds(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    position: Point<i32, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let hotspot = hotspot(surface);
    surface_bounds(
        surface,
        (
            position.x.checked_sub(hotspot.x)?,
            position.y.checked_sub(hotspot.y)?,
        )
            .into(),
    )
}

pub(crate) fn affects(
    output: Rectangle<i32, Logical>,
    old: Option<Rectangle<i32, Logical>>,
    new: Option<Rectangle<i32, Logical>>,
) -> bool {
    old.into_iter().chain(new).any(|cursor| {
        cursor.size.w > 0
            && cursor.size.h > 0
            && i64::from(cursor.loc.x) < i64::from(output.loc.x) + i64::from(output.size.w)
            && i64::from(output.loc.x) < i64::from(cursor.loc.x) + i64::from(cursor.size.w)
            && i64::from(cursor.loc.y) < i64::from(output.loc.y) + i64::from(output.size.h)
            && i64::from(output.loc.y) < i64::from(cursor.loc.y) + i64::from(cursor.size.h)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animation_tracks_frame_geometry_hotspots_and_fallback() {
        let mut cursor = ThemedCursor::default();
        let mut first = CursorFrame::fallback();
        first.hotspot = (3, 5).into();
        first.delay = Duration::from_millis(30);
        let mut second = CursorFrame::fallback();
        second.hotspot = (7, 9).into();
        second.delay = Duration::from_millis(70);
        cursor.cursors.insert(CursorIcon::Wait, vec![first, second]);
        cursor.select(CursorIcon::Wait);
        assert_eq!(cursor.frame_delay(), Some(Duration::from_millis(30)));
        assert_eq!(
            cursor.bounds((100, 100).into()).unwrap().loc,
            (97, 95).into()
        );
        cursor.advance();
        assert_eq!(cursor.frame_delay(), Some(Duration::from_millis(70)));
        assert_eq!(
            cursor.bounds((100, 100).into()).unwrap().loc,
            (93, 91).into()
        );
        cursor.advance();
        assert_eq!(cursor.frame, 0);
        cursor.cursors.insert(CursorIcon::Help, Vec::new());
        cursor.select(CursorIcon::Help);
        assert_eq!(
            cursor.frame().size,
            cursor.cursors[&CursorIcon::Default][0].size
        );
    }

    #[test]
    fn damage_covers_hotspot_overlap_and_departed_output() {
        let left = Rectangle::new((0, 0).into(), (100, 100).into());
        let right = Rectangle::new((100, 0).into(), (100, 100).into());
        let unrelated = Rectangle::new((200, 0).into(), (100, 100).into());
        let old = Some(Rectangle::new((95, 20).into(), (16, 16).into()));
        let new = Some(Rectangle::new((130, 20).into(), (16, 16).into()));
        assert!(affects(left, old, new));
        assert!(affects(right, old, new));
        assert!(!affects(unrelated, old, new));
        assert!(affects(left, old, None));
        assert!(!affects(right, None, None));
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;
    #[test]
    #[ignore = "requires a Vulkan device with exportable synchronization"]
    fn cursor_theme_reuses_identity_commit_and_argb_storage() -> Result<(), floaters_vulkan::Error>
    {
        let mut renderer = VulkanRenderer::new_offscreen()?;
        let mut cursor = ThemedCursor::default();
        let first = cursor.element(
            &mut renderer,
            (10.0, 20.0).into(),
            crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
        )?;
        let moved = cursor.element(
            &mut renderer,
            (40.0, 50.0).into(),
            crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
        )?;
        assert_eq!(first.id(), moved.id());
        assert_eq!(first.current_commit(), moved.current_commit());
        assert_eq!(
            first.geometry(1.0.into()).size,
            moved.geometry(1.0.into()).size
        );
        assert_ne!(
            first.geometry(1.0.into()).loc,
            moved.geometry(1.0.into()).loc
        );
        assert!(
            matches!(moved.underlying_storage(&mut renderer), Some(UnderlyingStorage::Memory(buffer))
            if buffer.format() == Fourcc::Argb8888 && !buffer.is_empty())
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan device with exportable synchronization"]
    fn scaled_theme_cursor_draws_its_image_one_to_one_on_a_whole_pixel()
    -> Result<(), floaters_vulkan::Error> {
        let mut renderer = VulkanRenderer::new_offscreen()?;
        let mut cursor = ThemedCursor::default();
        let placement = crate::outputs::layout::ScenePlacement {
            origin: (0, 0),
            scale: crate::config::schema::Scale::from_units(180).expect("valid scale"),
            offset: (5, 7),
        };
        let element = cursor.element(&mut renderer, (10.3, 20.6).into(), placement)?;
        if !element.is_physical() {
            // The theme has no image for the scale; the stretched cursor is wrapped instead.
            return Ok(());
        }
        let frame = &cursor.scaled[&(180, CursorIcon::Default)][0];
        for scale in [1.0, 1.5, 2.0] {
            let geometry = element.geometry(scale.into());
            assert_eq!(
                geometry.size,
                frame.size.to_logical(1, Transform::Normal).to_physical(1)
            );
            assert_eq!(
                geometry.loc,
                Point::from((15 + 5 - frame.hotspot.x, 31 + 7 - frame.hotspot.y))
            );
        }
        let wrapped = crate::scene::scaled::wrap(vec![element.into()], placement);
        assert!(matches!(
            wrapped[..],
            [crate::scene::SceneElement::Cursor(_)]
        ));
        Ok(())
    }
}
