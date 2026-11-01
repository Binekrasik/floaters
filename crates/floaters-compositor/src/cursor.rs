//! Persistent ARGB cursor storage and output intersection, owned by the protocol thread.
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
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform},
    wayland::compositor::with_states,
};

pub(crate) struct DefaultCursor {
    pixels: MemoryBuffer,
    texture: Option<TextureBuffer<VulkanTexture>>,
}
impl Default for DefaultCursor {
    fn default() -> Self {
        let pixels = [255, 245, 240, 255].repeat(8 * 18);
        Self {
            pixels: MemoryBuffer::from_slice(&pixels, Fourcc::Argb8888, (8, 18)),
            texture: None,
        }
    }
}
impl DefaultCursor {
    pub(crate) fn element(
        &mut self,
        renderer: &mut VulkanRenderer,
        location: Point<f64, Physical>,
    ) -> Result<MemoryCursorElement, floaters_vulkan::Error> {
        if self.texture.is_none() {
            self.texture = Some(TextureBuffer::from_memory(
                renderer,
                &self.pixels,
                Fourcc::Argb8888,
                (8, 18),
                false,
                1,
                Transform::Normal,
                None,
            )?);
        }
        Ok(MemoryCursorElement {
            texture: TextureRenderElement::from_texture_buffer(
                location,
                self.texture.as_ref().expect("cursor texture initialized"),
                None,
                None,
                None,
                Kind::Cursor,
            ),
            pixels: self.pixels.clone(),
        })
    }
}

#[derive(Debug)]
pub(crate) struct MemoryCursorElement {
    texture: TextureRenderElement<VulkanTexture>,
    pixels: MemoryBuffer,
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
        self.texture.geometry(scale)
    }
    fn kind(&self) -> Kind {
        Kind::Cursor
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
    position: Point<f64, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let position = position.to_i32_round::<i32>();
    match image {
        CursorImageStatus::Hidden => None,
        CursorImageStatus::Surface(surface) => {
            let hotspot = with_states(surface, |states| {
                states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .and_then(|data| data.lock().ok())
                    .map_or(Point::from((0, 0)), |data| data.hotspot)
            });
            let mut rect = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
            rect.loc.x = rect.loc.x.checked_add(position.x.checked_sub(hotspot.x)?)?;
            rect.loc.y = rect.loc.y.checked_add(position.y.checked_sub(hotspot.y)?)?;
            rect.loc.x.checked_add(rect.size.w)?;
            rect.loc.y.checked_add(rect.size.h)?;
            Some(rect)
        }
        CursorImageStatus::Named(_) => Some(Rectangle::new(position, (8, 18).into())),
    }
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
    fn default_cursor_reuses_identity_commit_and_argb_storage() -> Result<(), floaters_vulkan::Error>
    {
        let mut renderer = VulkanRenderer::new_offscreen()?;
        let mut cursor = DefaultCursor::default();
        let first = cursor.element(&mut renderer, (10.0, 20.0).into())?;
        let moved = cursor.element(&mut renderer, (40.0, 50.0).into())?;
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
            if buffer.format() == Fourcc::Argb8888 && buffer.len() == 8 * 18 * 4)
        );
        Ok(())
    }
}
