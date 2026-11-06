//! A layer and its Wayland connection outlive their Vulkan swapchain and all submitted images.
#![allow(
    unsafe_code,
    reason = "Raw Wayland handles borrow the connection and layer retained by this module"
)]
use anyhow::{Context, Result, bail};
use floaters_vulkan::{PresentationWindow, VulkanRenderer, VulkanTexture};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{Bind, Frame, ImportMem, Renderer, Texture},
    },
    utils::{Rectangle, Transform},
};
use smithay_client_toolkit::shell::{WaylandSurface, wlr_layer::LayerSurface};
use std::{cell::Cell, ptr::NonNull, rc::Rc};
use wayland_client::{Connection, Proxy, protocol::wl_output::WlOutput};

pub(crate) struct LayerWindow {
    connection: Connection,
    pub(crate) layer: LayerSurface,
    pub(crate) size: Cell<(u32, u32)>,
}

impl HasDisplayHandle for LayerWindow {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        let pointer = NonNull::new(self.connection.backend().display_ptr().cast())
            .ok_or(HandleError::Unavailable)?;
        let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(pointer));
        // SAFETY: The owned connection retains the live wl_display for the returned borrow.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

impl HasWindowHandle for LayerWindow {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        if !self.layer.wl_surface().is_alive() {
            return Err(HandleError::Unavailable);
        }
        let pointer = NonNull::new(self.layer.wl_surface().id().as_ptr().cast())
            .ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Wayland(WaylandWindowHandle::new(pointer));
        // SAFETY: The retained LayerSurface owns the wl_surface, which this module never explicitly destroys.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

// SAFETY: The private target owns its connection and layer; all aliases only configure or commit the live surface.
unsafe impl PresentationWindow for LayerWindow {
    fn transparent(&self) -> bool {
        true
    }
    fn physical_size(&self) -> (u32, u32) {
        self.size.get()
    }
}

pub(crate) struct Surface {
    renderer: Option<VulkanRenderer>,
    texture: Option<VulkanTexture>,
    pub(crate) window: Rc<LayerWindow>,
    pub(crate) output: WlOutput,
    pub(crate) dirty: bool,
    pub(crate) taskbar_layout: Option<floaters_ipc::TaskbarLayout>,
}

impl Surface {
    pub(crate) fn new(connection: Connection, layer: LayerSurface, output: WlOutput) -> Self {
        Self {
            renderer: None,
            texture: None,
            window: Rc::new(LayerWindow {
                connection,
                layer,
                size: Cell::new((0, 0)),
            }),
            output,
            dirty: true,
            taskbar_layout: None,
        }
    }

    pub(crate) fn configure(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0
            || size.1 == 0
            || size.0 > 16_384
            || size.1 > 4096
            || u64::from(size.0) * u64::from(size.1) > 8_388_608
        {
            bail!("shell surface size exceeds 16384 by 4096 or 8 million pixels: {size:?}");
        }
        self.window.size.set(size);
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn draw(&mut self, pixels: &[u8]) -> Result<bool> {
        if self.renderer.is_none() {
            self.renderer = Some(
                VulkanRenderer::new_surface(self.window.clone())
                    .context("create shell Vulkan surface")?,
            );
        }
        let renderer = self
            .renderer
            .as_mut()
            .context("shell renderer is unavailable")?;
        let Some(mut target) = renderer.acquire_window()? else {
            return Ok(false);
        };
        let size = self.window.size.get();
        let size: smithay::utils::Size<i32, smithay::utils::Buffer> =
            (i32::try_from(size.0)?, i32::try_from(size.1)?).into();
        if self
            .texture
            .as_ref()
            .is_some_and(|texture| texture.size() == size)
        {
            renderer.update_memory(
                self.texture.as_ref().context("texture exists")?,
                pixels,
                Rectangle::from_size(size),
            )?;
        } else {
            self.texture = Some(renderer.import_memory(pixels, Fourcc::Argb8888, size, false)?);
        }
        let texture = self
            .texture
            .as_ref()
            .context("shell texture is unavailable")?;
        let mut framebuffer = renderer.bind(&mut target)?;
        let size = (size.w, size.h).into();
        let mut frame = renderer.render(&mut framebuffer, size, Transform::Normal)?;
        frame.clear([0.0; 4].into(), &[Rectangle::from_size(size)])?;
        frame.render_texture_from_to(
            texture,
            Rectangle::from_size(texture.size().to_f64()),
            Rectangle::from_size(size),
            &[Rectangle::from_size(size)],
            &[],
            Transform::Normal,
            1.0,
        )?;
        let _completion = frame.finish()?;
        self.dirty = false;
        Ok(true)
    }
}
