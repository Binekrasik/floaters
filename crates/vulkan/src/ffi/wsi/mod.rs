//! Wayland WSI ownership. Acquire never waits; each swapchain image owns its present semaphore.
pub(in crate::ffi) mod presenter;

use super::{
    Engine,
    barrier::color_range,
    device::{Device, Instance},
    flight::Flight,
    image::Image,
};
use crate::{Error, PresentationWindow};
use ash::vk;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use smithay::backend::allocator::Fourcc;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

pub(super) struct Surface {
    _instance: Rc<Instance>,
    loader: ash::khr::surface::Instance,
    raw: vk::SurfaceKHR,
    window: Rc<dyn PresentationWindow>,
}
impl Surface {
    pub(super) fn new(
        instance: Rc<Instance>,
        window: Rc<dyn PresentationWindow>,
    ) -> Result<Rc<Self>, Error> {
        let display = window
            .display_handle()
            .map_err(|_| Error::Unsupported("window display handle"))?;
        let handle = window
            .window_handle()
            .map_err(|_| Error::Unsupported("window handle"))?;
        // SAFETY: The retained window owns both handles and the retained instance enables their WSI extensions.
        let raw = unsafe {
            ash_window::create_surface(
                &instance.entry,
                &instance.raw,
                display.as_raw(),
                handle.as_raw(),
                None,
            )
        }?;
        let loader = ash::khr::surface::Instance::new(&instance.entry, &instance.raw);
        Ok(Rc::new(Self {
            _instance: instance,
            loader,
            raw,
            window,
        }))
    }
    /// Whether swapchain images for this surface accept `usage`; false if the query fails.
    pub(super) fn supports_usage(
        &self,
        physical: vk::PhysicalDevice,
        usage: vk::ImageUsageFlags,
    ) -> bool {
        // SAFETY: The surface and physical device belong to the retained instance.
        unsafe {
            self.loader
                .get_physical_device_surface_capabilities(physical, self.raw)
        }
        .is_ok_and(|capabilities| capabilities.supported_usage_flags.contains(usage))
    }
    pub(super) fn supports(&self, physical: vk::PhysicalDevice, family: u32) -> bool {
        // SAFETY: Physical device and queue family belong to the retained instance.
        unsafe {
            self.loader
                .get_physical_device_surface_support(physical, family, self.raw)
        }
        .unwrap_or(false)
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Swapchains retain this surface; the window and instance remain alive during destruction.
        unsafe { self.loader.destroy_surface(self.raw, None) };
    }
}

struct Presentation {
    fence: vk::Fence,
    pending: Cell<bool>,
    reply: RefCell<Option<presenter::Reply>>,
}
pub(super) struct Swapchain {
    device: Rc<Device>,
    surface: Rc<Surface>,
    loader: ash::khr::swapchain::Device,
    raw: vk::SwapchainKHR,
    finished: Vec<vk::Semaphore>,
    present_fences: Vec<Presentation>,
    outdated: Cell<bool>,
}
impl std::fmt::Debug for Swapchain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Swapchain")
            .field("handle", &self.raw)
            .finish_non_exhaustive()
    }
}
impl Swapchain {
    fn presentation_result(
        &self,
        present: &Presentation,
        result: Result<bool, vk::Result>,
    ) -> Result<(), Error> {
        match result {
            Ok(suboptimal) => {
                if suboptimal {
                    self.outdated.set(true);
                }
                Ok(())
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.outdated.set(true);
                Ok(())
            }
            Err(error) => {
                if matches!(
                    error,
                    vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
                ) {
                    present.pending.set(false);
                }
                Err(error.into())
            }
        }
    }
    fn poll_presentations(&self) -> Result<(), Error> {
        for present in &self.present_fences {
            let result = present
                .reply
                .borrow()
                .as_ref()
                .map(std::sync::mpsc::Receiver::try_recv);
            match result {
                Some(Ok(result)) => {
                    present.reply.borrow_mut().take();
                    self.presentation_result(present, result)?;
                }
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    return Err(Error::Unsupported("presentation worker disconnected"));
                }
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
            }
        }
        Ok(())
    }
}
impl Drop for Swapchain {
    fn drop(&mut self) {
        for present in &self.present_fences {
            if let Some(reply) = present.reply.borrow_mut().take()
                && let Ok(result) = reply.recv()
            {
                let _reported = self.presentation_result(present, result);
            }
        }
        let pending: Vec<_> = self
            .present_fences
            .iter()
            .filter(|present| present.pending.get())
            .map(|present| present.fence)
            .collect();
        if !pending.is_empty() {
            // SAFETY: Only shutdown waits; ordinary retirement polls these presentation resource-release fences.
            let _drained = unsafe { self.device.raw.wait_for_fences(&pending, true, u64::MAX) };
        }
        for present in self.present_fences.drain(..) {
            // SAFETY: All associated presentation operations completed, or the device was lost.
            unsafe { self.device.raw.destroy_fence(present.fence, None) };
        }
        for semaphore in self.finished.drain(..) {
            // SAFETY: Presentation has stopped using the image-specific semaphore.
            unsafe { self.device.raw.destroy_semaphore(semaphore, None) };
        }
        // SAFETY: All images and GPU/presentation users have released the swapchain.
        unsafe { self.loader.destroy_swapchain(self.raw, None) };
    }
}

pub(super) struct WindowState {
    chain: Rc<Swapchain>,
    images: Vec<Rc<Image>>,
    extent: vk::Extent2D,
}
impl WindowState {
    fn retired(&self) -> Result<bool, Error> {
        if self.images.iter().any(|image| Rc::strong_count(image) != 1) {
            return Ok(false);
        }
        self.chain.poll_presentations()?;
        if self
            .chain
            .present_fences
            .iter()
            .any(|present| present.reply.borrow().is_some())
        {
            return Ok(false);
        }
        for present in &self.chain.present_fences {
            if present.pending.get() {
                // SAFETY: This retained chain owns the fence and polling never blocks the event loop.
                if !unsafe { self.chain.device.raw.get_fence_status(present.fence) }? {
                    return Ok(false);
                }
                present.pending.set(false);
            }
        }
        Ok(true)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Swapchain capability selection and owned image construction share one error-cleanup scope"
    )]
    fn new(device: &Rc<Device>, old: Option<&Self>) -> Result<Self, Error> {
        let surface = device
            .surface
            .as_ref()
            .ok_or(Error::Invalid("renderer has no window"))?;
        // SAFETY: The surface and physical device belong to the live instance.
        let capabilities = unsafe {
            surface
                .loader
                .get_physical_device_surface_capabilities(device.physical, surface.raw)
        }?;
        // SAFETY: Surface formats are immutable for this query and the output is owned.
        let formats = unsafe {
            surface
                .loader
                .get_physical_device_surface_formats(device.physical, surface.raw)
        }?;
        let format = formats
            .into_iter()
            .find(|format| {
                format.format == vk::Format::B8G8R8A8_UNORM
                    && format.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .ok_or(Error::Unsupported("BGRA8 UNORM Wayland swapchain"))?;
        let (width, height) = surface.window.physical_size();
        let extent = if capabilities.current_extent.width == u32::MAX {
            vk::Extent2D {
                width: width.clamp(
                    capabilities.min_image_extent.width,
                    capabilities.max_image_extent.width,
                ),
                height: height.clamp(
                    capabilities.min_image_extent.height,
                    capabilities.max_image_extent.height,
                ),
            }
        } else {
            capabilities.current_extent
        };
        super::formats::pixel_len(extent.width, extent.height)?;
        if extent.width == 0 || extent.height == 0 {
            return Err(Error::Busy);
        }
        let count = capabilities.min_image_count.saturating_add(1).max(2);
        let count = if capabilities.max_image_count == 0 {
            count
        } else {
            count.min(capabilities.max_image_count)
        };
        if count > 16 {
            return Err(Error::Unsupported("swapchain image count exceeds 16"));
        }
        let alpha_modes = if surface.window.transparent() {
            [vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED; 3]
        } else {
            [
                vk::CompositeAlphaFlagsKHR::OPAQUE,
                vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
                vk::CompositeAlphaFlagsKHR::INHERIT,
            ]
        };
        let alpha = alpha_modes
            .into_iter()
            .find(|alpha| capabilities.supported_composite_alpha.contains(*alpha))
            .ok_or(Error::Unsupported("swapchain composite alpha"))?;
        // Graphics composition copies a blurred backdrop's sample area out of the image.
        let readable = device.window_readable
            && capabilities
                .supported_usage_flags
                .contains(vk::ImageUsageFlags::TRANSFER_SRC);
        let usage = if readable {
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC
        } else {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
        };
        let loader = ash::khr::swapchain::Device::new(&device.instance.raw, &device.raw);
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface.raw)
            .min_image_count(count)
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(capabilities.current_transform)
            .composite_alpha(alpha)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true)
            .old_swapchain(old.map_or(vk::SwapchainKHR::null(), |old| old.chain.raw));
        // SAFETY: Capabilities and format are queried for this surface; the graphics queue supports presentation.
        let raw = unsafe { loader.create_swapchain(&info, None) }?;
        let mut chain = Swapchain {
            device: Rc::clone(device),
            surface: Rc::clone(surface),
            loader,
            raw,
            finished: Vec::new(),
            present_fences: Vec::new(),
            outdated: Cell::new(false),
        };
        // SAFETY: The live swapchain owns the returned image handles.
        let handles = unsafe { chain.loader.get_swapchain_images(raw) }?;
        for _ in &handles {
            // SAFETY: An unsignaled presentation fence is exclusively owned by this image slot.
            let fence = unsafe {
                device
                    .raw
                    .create_fence(&vk::FenceCreateInfo::default(), None)
            }?;
            chain.present_fences.push(Presentation {
                fence,
                pending: Cell::new(false),
                reply: RefCell::new(None),
            });
            // SAFETY: Each binary semaphore belongs to one image and is reused only after reacquiring that image.
            chain.finished.push(unsafe {
                device
                    .raw
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }?);
        }
        let chain = Rc::new(chain);
        let mut images = Vec::with_capacity(handles.len());
        for raw in handles {
            let mut image = Image {
                device: Rc::clone(device),
                raw,
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
                width: extent.width,
                height: extent.height,
                format: Fourcc::Argb8888,
                layout: Cell::new(vk::ImageLayout::UNDEFINED),
                dma: None,
                dma_identity: None,
                age: Cell::new(0),
                renderable: true,
                readable,
                usage: if readable {
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC
                } else {
                    vk::ImageUsageFlags::COLOR_ATTACHMENT
                },
                pixels: RefCell::new(None),
                dirty: Cell::new(None),
                attachment: vk::ImageView::null(),
                swapchain: Some(Rc::clone(&chain)),
                uses: Cell::new([0; 2]),
                capture_use: Cell::new(0),
                sampler_sets: Cell::new([vk::DescriptorSet::null(); 2]),
            };
            // SAFETY: The view references a retained swapchain image using its declared format and color range.
            image.attachment = unsafe {
                device.raw.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(raw)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format.format)
                        .subresource_range(color_range()),
                    None,
                )
            }?;
            images.push(Rc::new(image));
        }
        Ok(Self {
            chain,
            images,
            extent,
        })
    }
}

pub(super) struct Acquired {
    pub(super) flight: Option<Flight>,
    pub(super) image: Rc<Image>,
    pub(super) available: vk::Semaphore,
    pub(super) finished: vk::Semaphore,
    index: u32,
    chain: Rc<Swapchain>,
}
impl Acquired {
    fn abandon(&mut self) -> Result<Option<Flight>, Error> {
        let flight = self
            .flight
            .as_ref()
            .ok_or(Error::Invalid("missing acquired flight"))?;
        // SAFETY: Only the acquisition signal can reference this reserved flight's fence and semaphore.
        if !unsafe { flight.device.raw.get_fence_status(flight.acquire_fence) }? {
            return Ok(None);
        }
        let mut flight = self.flight.take().expect("reserved acquired flight");
        let index = flight
            .semaphores
            .iter()
            .position(|semaphore| *semaphore == self.available)
            .expect("acquire semaphore belongs to reserved flight");
        let semaphore = flight.semaphores.remove(index);
        // SAFETY: The acquisition fence signaled, and this unsubmitted signal has no queue waiters.
        unsafe { flight.device.raw.destroy_semaphore(semaphore, None) };
        flight.acquire_pending = false;
        flight.recycle();
        self.chain.outdated.set(true);
        Ok(Some(flight))
    }
    fn presentation_released(&self) -> Result<bool, Error> {
        self.chain.poll_presentations()?;
        let present = self
            .chain
            .present_fences
            .get(self.index as usize)
            .ok_or(Error::Invalid("presentation fence index"))?;
        if !present.pending.get() {
            return Ok(true);
        }
        if present.reply.borrow().is_some() {
            return Ok(false);
        }
        // SAFETY: The chain retains this image's previous presentation fence.
        Ok(unsafe { self.chain.device.raw.get_fence_status(present.fence) }?)
    }
    pub(super) fn present(&self) -> Result<(), Error> {
        let present = self
            .chain
            .present_fences
            .get(self.index as usize)
            .ok_or(Error::Invalid("presentation fence index"))?;
        // SAFETY: Acquisition only exposes an image after its previous presentation fence has signaled.
        unsafe { self.chain.device.raw.reset_fences(&[present.fence]) }?;
        present.pending.set(false);
        self.chain.surface.window.pre_present_notify();
        let worker = self
            .chain
            .device
            .presenter
            .as_ref()
            .ok_or(Error::Invalid("missing presentation worker"))?;
        let reply = worker.present(self.chain.raw, self.index, self.finished, present.fence)?;
        *present.reply.borrow_mut() = Some(reply);
        present.pending.set(true);
        Ok(())
    }
}

impl Engine {
    pub(super) fn window_presented(&self) {
        if let Some(window) = &self.window {
            for image in &window.images {
                if image.age.get() > 0 {
                    image.age.set(image.age.get().saturating_add(1));
                }
            }
        }
    }
    pub(super) fn reap_windows(&mut self) -> Result<(), Error> {
        if let Some(window) = &self.window {
            window.chain.poll_presentations()?;
        }
        let mut index = 0;
        while index < self.retired_windows.len() {
            if self.retired_windows[index].retired()? {
                self.retired_windows.swap_remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }
    fn refresh_window(&mut self, width: u32, height: u32) -> Result<bool, Error> {
        if self.window.as_ref().is_none_or(|window| {
            window.extent.width != width
                || window.extent.height != height
                || window.chain.outdated.get()
        }) {
            if self.retired_windows.len() >= 4 {
                return Ok(false);
            }
            let replacement = WindowState::new(&self.device, self.window.as_ref())?;
            if let Some(old) = self.window.replace(replacement) {
                self.retired_windows.push(old);
            }
        }
        Ok(true)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Acquisition retains its signal owner through index validation and slot reservation"
    )]
    pub(crate) fn acquire_window(&mut self) -> Result<Option<Rc<Image>>, Error> {
        if self.failed {
            return Err(Error::Unsupported(
                "renderer requires recreation after submission failure",
            ));
        }
        self.reap()?;
        if self
            .device
            .presenter
            .as_ref()
            .is_some_and(presenter::Presenter::busy)
        {
            return Ok(None);
        }
        let surface = self
            .device
            .surface
            .as_ref()
            .ok_or(Error::Invalid("renderer has no window"))?;
        let (width, height) = surface.window.physical_size();
        if let Some(acquired) = &mut self.acquired {
            if acquired.image.width != width
                || acquired.image.height != height
                || acquired.chain.outdated.get()
            {
                let Some(flight) = acquired.abandon()? else {
                    return Ok(None);
                };
                self.idle[flight.lane].push(flight);
                self.acquired = None;
            } else {
                return Ok(acquired
                    .presentation_released()?
                    .then(|| Rc::clone(&acquired.image)));
            }
        }
        if width == 0 || height == 0 {
            return Ok(None);
        }
        if !self.refresh_window(width, height)? {
            return Ok(None);
        }
        let mut flight = match self.flight() {
            Ok(flight) => flight,
            Err(Error::Busy) => return Ok(None),
            Err(error) => return Err(error),
        };
        let available = match flight.semaphore() {
            Ok(available) => available,
            Err(error) => {
                self.idle[flight.lane].push(flight);
                return Err(error);
            }
        };
        let window = self
            .window
            .as_ref()
            .ok_or(Error::Invalid("missing swapchain"))?;
        // SAFETY: The flight is idle; any previous acquisition completed before its render fence signaled.
        if let Err(error) = unsafe { self.device.raw.reset_fences(&[flight.acquire_fence]) } {
            self.idle[flight.lane].push(flight);
            return Err(error.into());
        }
        flight.acquire_pending = false;
        // SAFETY: This completed flight's semaphore has no pending signal or wait; timeout zero never blocks input.
        let acquired = unsafe {
            window.chain.loader.acquire_next_image(
                window.chain.raw,
                0,
                available,
                flight.acquire_fence,
            )
        };
        let (index, _) = match acquired {
            Ok(image) => image,
            Err(vk::Result::NOT_READY | vk::Result::TIMEOUT) => {
                self.idle[flight.lane].push(flight);
                return Ok(None);
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.idle[flight.lane].push(flight);
                window.chain.outdated.set(true);
                return Ok(None);
            }
            Err(error) => {
                self.idle[flight.lane].push(flight);
                return Err(error.into());
            }
        };
        flight.acquire_pending = true;
        let slot = usize::try_from(index).map_err(|_| Error::Invalid("swapchain image index"))?;
        let image = Rc::clone(
            window
                .images
                .get(slot)
                .ok_or(Error::Invalid("swapchain image index"))?,
        );
        let finished = *window
            .chain
            .finished
            .get(slot)
            .ok_or(Error::Invalid("swapchain semaphore index"))?;
        self.acquired = Some(Acquired {
            flight: Some(flight),
            image: Rc::clone(&image),
            available,
            finished,
            index,
            chain: Rc::clone(&window.chain),
        });
        Ok(self
            .acquired
            .as_ref()
            .expect("acquired image stored")
            .presentation_released()?
            .then_some(image))
    }
}
