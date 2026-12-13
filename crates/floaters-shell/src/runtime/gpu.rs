//! GPU presentation via `thornyui::Renderer` (wgpu) with CPU `wl_shm` fallback.
//!
//! One wgpu device serves every shell layer surface. Raw Wayland display and surface pointers are
//! isolated in this module: `Display` holds a cloned `Connection` so `wl_display` outlives the
//! wgpu instance, and each surface drops its [`Target`] before destroying its `WlSurface`.
#![expect(
    unsafe_code,
    reason = "wgpu takes Wayland surfaces as raw display and surface pointers"
)]
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, RawDisplayHandle, RawWindowHandle,
    WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use std::{
    collections::HashMap,
    ffi::c_void,
    fmt,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use thornyui::{
    Renderer, Rgba, Scene,
    software::{ChannelOrder, render_into},
    wgpu,
};
use wayland_client::{
    Connection, Proxy,
    protocol::{
        wl_shm,
        wl_surface::{self, WlSurface},
    },
};

/// How many device losses trigger a permanent fallback to CPU rendering.
const MAX_RESETS: u32 = 3;
/// The most CPU shared-memory buffers a surface rotates between.
const MAX_SHM_BUFFERS: usize = 3;

#[derive(Debug)]
pub(super) enum GpuError {
    Surface(wgpu::CreateSurfaceError),
    Adapter(wgpu::RequestAdapterError),
    Device(wgpu::RequestDeviceError),
    NoSurfaceFormat,
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Surface(error) => write!(f, "no wgpu surface: {error}"),
            Self::Adapter(error) => write!(f, "no graphics adapter: {error}"),
            Self::Device(error) => write!(f, "no graphics device: {error}"),
            Self::NoSurfaceFormat => f.write_str("the surface supports no texture format"),
        }
    }
}

#[derive(Debug)]
struct Display {
    connection: Connection,
}

impl Display {
    fn raw(&self) -> Option<RawDisplayHandle> {
        let display = NonNull::new(self.connection.backend().display_ptr().cast::<c_void>())?;
        Some(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
            display,
        )))
    }
}

impl HasDisplayHandle for Display {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let raw = self.raw().ok_or(HandleError::Unavailable)?;
        // SAFETY: the display stays connected while `self.connection` exists, which is at least
        // as long as the returned borrow of `self`.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

struct Device {
    renderers: HashMap<wgpu::TextureFormat, Renderer>,
    logical: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::Adapter,
    lost: Arc<AtomicBool>,
}

/// What [`Gpu::present`] did with a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Presented {
    Yes,
    Retry,
    No,
    Lost,
}

/// One surface's wgpu swapchain and configuration.
pub(super) struct Target {
    surface: wgpu::Surface<'static>,
    window: RawWindowHandle,
    config: wgpu::SurfaceConfiguration,
    configured: bool,
    view_format: wgpu::TextureFormat,
}

pub(super) struct Gpu {
    device: Option<Device>,
    resets: u32,
    unusable: bool,
    display: Option<RawDisplayHandle>,
    connection: Connection,
    instance: wgpu::Instance,
    gl_fallback: bool,
}

impl Gpu {
    pub(super) fn new(connection: &Connection) -> Self {
        let chosen = std::env::var_os("WGPU_BACKEND").is_some()
            || std::env::var_os("WGPU_ADAPTER_NAME").is_some();
        let backends = if chosen {
            wgpu::Backends::all()
        } else {
            wgpu::Backends::PRIMARY
        };
        Self {
            device: None,
            resets: 0,
            unusable: false,
            display: Display {
                connection: connection.clone(),
            }
            .raw(),
            connection: connection.clone(),
            instance: instance(connection, backends),
            gl_fallback: !chosen,
        }
    }

    pub(super) const fn is_unusable(&self) -> bool {
        self.unusable
    }

    pub(super) fn give_up(&mut self) {
        self.unusable = true;
        self.device = None;
    }

    pub(super) fn reset(&mut self) {
        self.device = None;
        self.resets += 1;
        if self.resets >= MAX_RESETS {
            eprintln!("floaters-shell: graphics device lost {MAX_RESETS} times; drawing with CPU");
            self.unusable = true;
        }
    }

    /// Creates a wgpu surface for `surface` sized `(width, height)` physical pixels.
    ///
    /// The caller must drop the returned [`Target`] before destroying `surface`.
    pub(super) fn create_target(
        &mut self,
        surface: &WlSurface,
        (width, height): (u32, u32),
    ) -> Result<Target, GpuError> {
        let pointer = NonNull::new(surface.id().as_ptr().cast::<c_void>())
            .ok_or(GpuError::NoSurfaceFormat)?;
        let window = RawWindowHandle::Wayland(WaylandWindowHandle::new(pointer));
        let wgpu_surface = if self.device.is_none() {
            let (wgpu_surface, adapter) = self.select_adapter(window)?;
            self.device = Some(Self::open_device(adapter)?);
            wgpu_surface
        } else {
            self.surface(window)?
        };
        let Some(device) = self.device.as_mut() else {
            return Err(GpuError::NoSurfaceFormat);
        };
        let capabilities = wgpu_surface.get_capabilities(&device.adapter);
        let format = surface_format(&capabilities.formats).ok_or(GpuError::NoSurfaceFormat)?;
        let present_mode = if capabilities
            .present_modes
            .contains(&wgpu::PresentMode::Mailbox)
        {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let alpha_mode = alpha_mode(&capabilities.alpha_modes);
        let view_formats = device
            .adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS);
        let view_format = if view_formats {
            format.remove_srgb_suffix()
        } else {
            format
        };
        device
            .renderers
            .entry(view_format)
            .or_insert_with(|| Renderer::new(&device.logical, view_format));
        let mut target = Target {
            surface: wgpu_surface,
            window,
            config: wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: width.max(1),
                height: height.max(1),
                present_mode,
                desired_maximum_frame_latency: 2,
                alpha_mode,
                view_formats: if view_format == format {
                    Vec::new()
                } else {
                    vec![view_format]
                },
                color_space: wgpu::SurfaceColorSpace::Auto,
            },
            configured: false,
            view_format,
        };
        self.resize(&mut target, (width, height));
        Ok(target)
    }

    fn surface(&self, window: RawWindowHandle) -> Result<wgpu::Surface<'static>, GpuError> {
        create_surface(&self.instance, self.display, window)
    }

    fn select_adapter(
        &mut self,
        window: RawWindowHandle,
    ) -> Result<(wgpu::Surface<'static>, wgpu::Adapter), GpuError> {
        let primary = self.surface(window).and_then(|surface| {
            let adapter = pollster::block_on(wgpu::util::initialize_adapter_from_env_or_default(
                &self.instance,
                Some(&surface),
            ))
            .map_err(GpuError::Adapter)?;
            Ok((surface, adapter))
        });
        let software =
            |adapter: &wgpu::Adapter| adapter.get_info().device_type == wgpu::DeviceType::Cpu;
        if !self.gl_fallback
            || primary
                .as_ref()
                .is_ok_and(|(_, adapter)| !software(adapter))
        {
            return primary;
        }
        self.gl_fallback = false;
        let gl = instance(&self.connection, wgpu::Backends::GL);
        let gl_found = create_surface(&gl, self.display, window).and_then(|surface| {
            let adapter = pollster::block_on(gl.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::from_env().unwrap_or_default(),
                compatible_surface: Some(&surface),
                ..wgpu::RequestAdapterOptions::default()
            }))
            .map_err(GpuError::Adapter)?;
            Ok((surface, adapter))
        });
        match (primary, gl_found) {
            (Ok(primary), Ok((_, gl_adapter))) if software(&gl_adapter) => Ok(primary),
            (_, Ok(gl_found)) => {
                self.instance = gl;
                Ok(gl_found)
            }
            (Ok(primary), Err(_)) => Ok(primary),
            (Err(error), Err(_)) => Err(error),
        }
    }

    fn open_device(adapter: wgpu::Adapter) -> Result<Device, GpuError> {
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("floaters-shell"),
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..wgpu::DeviceDescriptor::default()
        }))
        .map_err(GpuError::Device)?;
        let lost = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&lost);
        device.set_device_lost_callback(move |reason, message| {
            eprintln!("floaters-shell: graphics device lost ({reason:?}): {message}");
            flag.store(true, Ordering::Relaxed);
        });
        device.on_uncaptured_error(Arc::new(|error| {
            eprintln!("floaters-shell: graphics device error: {error}");
        }));
        Ok(Device {
            renderers: HashMap::new(),
            logical: device,
            queue,
            adapter,
            lost,
        })
    }

    pub(super) fn resize(&self, target: &mut Target, (width, height): (u32, u32)) {
        let Some(device) = &self.device else {
            return;
        };
        if width == 0 || height == 0 {
            target.configured = false;
            return;
        }
        let max = device.logical.limits().max_texture_dimension_2d;
        let (width, height) = (width.min(max), height.min(max));
        if target.configured && target.config.width == width && target.config.height == height {
            return;
        }
        target.config.width = width;
        target.config.height = height;
        target.surface.configure(&device.logical, &target.config);
        target.configured = true;
    }

    fn recreate(&self, target: &mut Target) {
        let Some(device) = &self.device else {
            return;
        };
        match self.surface(target.window) {
            Ok(surface) => {
                target.surface = surface;
                target.surface.configure(&device.logical, &target.config);
                target.configured = true;
            }
            Err(error) => eprintln!("floaters-shell: recreate surface: {error}"),
        }
    }

    pub(super) fn present(&mut self, target: &mut Target, scene: &Scene, clear: Rgba) -> Presented {
        if !target.configured {
            return Presented::No;
        }
        let Some(device) = &self.device else {
            return Presented::No;
        };
        if device.lost.load(Ordering::Relaxed) {
            return Presented::Lost;
        }
        let (frame, suboptimal) = match target.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Presented::Retry;
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                target.surface.configure(&device.logical, &target.config);
                return Presented::Retry;
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.recreate(target);
                return Presented::Retry;
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                eprintln!("floaters-shell: surface rejected frame");
                return Presented::No;
            }
        };
        let Some(device) = self.device.as_mut() else {
            return Presented::No;
        };
        let Some(renderer) = device.renderers.get_mut(&target.view_format) else {
            return Presented::No;
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(target.view_format),
            ..wgpu::TextureViewDescriptor::default()
        });
        renderer.render(
            &device.logical,
            &device.queue,
            &view,
            target.config.width,
            target.config.height,
            scene,
            Some(clear),
        );
        device.queue.present(frame);
        if suboptimal {
            target.surface.configure(&device.logical, &target.config);
        }
        Presented::Yes
    }
}

fn instance(connection: &Connection, backends: wgpu::Backends) -> wgpu::Instance {
    let mut descriptor = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(Display {
        connection: connection.clone(),
    }));
    descriptor.backends = backends;
    descriptor.flags.remove(wgpu::InstanceFlags::VALIDATION);
    wgpu::Instance::new(descriptor.with_env())
}

fn create_surface(
    instance: &wgpu::Instance,
    display: Option<RawDisplayHandle>,
    window: RawWindowHandle,
) -> Result<wgpu::Surface<'static>, GpuError> {
    // SAFETY: `Display` holds a cloned `Connection` so `wl_display` outlives `instance`, and
    // callers drop every `Target` before destroying its `wl_surface`.
    unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: display,
            raw_window_handle: window,
        })
    }
    .map_err(GpuError::Surface)
}

fn surface_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    use wgpu::TextureFormat::{Bgra8Unorm, Bgra8UnormSrgb, Rgba8Unorm, Rgba8UnormSrgb};
    [Bgra8Unorm, Rgba8Unorm, Bgra8UnormSrgb, Rgba8UnormSrgb]
        .into_iter()
        .find(|format| formats.contains(format))
        .or_else(|| formats.first().copied())
}

fn alpha_mode(modes: &[wgpu::CompositeAlphaMode]) -> wgpu::CompositeAlphaMode {
    use wgpu::CompositeAlphaMode::{Auto, Inherit, Opaque, PostMultiplied, PreMultiplied};
    [PreMultiplied, Inherit, PostMultiplied, Opaque]
        .into_iter()
        .find(|mode| modes.contains(mode))
        .or_else(|| modes.first().copied())
        .unwrap_or(Auto)
}

/// CPU shared-memory buffers for a surface when the GPU is unavailable.
pub(super) struct SoftwareBuffers {
    pool: SlotPool,
    slots: Vec<Buffer>,
    size: (u32, u32),
}

/// Draws `scene` into a free shared-memory buffer and commits it to `surface`.
pub(super) fn present_software(
    buffers: &mut Option<SoftwareBuffers>,
    shm: &Shm,
    surface: &WlSurface,
    physical: (u32, u32),
    scene: &Scene,
    clear: Rgba,
) -> bool {
    let (Ok(width), Ok(height)) = (i32::try_from(physical.0), i32::try_from(physical.1)) else {
        return false;
    };
    let Some(stride) = width.checked_mul(4) else {
        return false;
    };
    let Some(len) = usize::try_from(stride)
        .ok()
        .zip(usize::try_from(height).ok())
        .and_then(|(stride, height)| stride.checked_mul(height))
    else {
        return false;
    };
    if buffers
        .as_ref()
        .is_none_or(|current| current.size != physical)
    {
        *buffers = match SlotPool::new(len, shm) {
            Ok(pool) => Some(SoftwareBuffers {
                pool,
                slots: Vec::new(),
                size: physical,
            }),
            Err(error) => {
                eprintln!("floaters-shell: allocate shared memory: {error}");
                return false;
            }
        };
    }
    let Some(state) = buffers.as_mut() else {
        return false;
    };
    let free = state
        .slots
        .iter()
        .position(|buffer| buffer.canvas(&mut state.pool).is_some());
    let index = match free {
        Some(index) => index,
        None if state.slots.len() < MAX_SHM_BUFFERS => {
            match state
                .pool
                .create_buffer(width, height, stride, wl_shm::Format::Argb8888)
            {
                Ok((buffer, _)) => {
                    state.slots.push(buffer);
                    state.slots.len() - 1
                }
                Err(error) => {
                    eprintln!("floaters-shell: create shared memory buffer: {error}");
                    return false;
                }
            }
        }
        None => return false,
    };
    let Some(buffer) = state.slots.get(index) else {
        return false;
    };
    let Some(canvas) = buffer.canvas(&mut state.pool) else {
        return false;
    };
    if !render_into(
        scene,
        physical.0,
        physical.1,
        clear,
        canvas,
        ChannelOrder::Bgra,
    ) {
        return false;
    }
    if buffer.attach_to(surface).is_err() {
        return false;
    }
    surface.damage_buffer(0, 0, width, height);
    surface.commit();
    true
}

/// Draws a single drag-icon frame into a shared-memory buffer and commits it with `offset`.
pub(super) fn present_drag_icon(
    shm: &Shm,
    surface: &WlSurface,
    physical: (u32, u32),
    offset: (i32, i32),
    scene: &Scene,
) -> Option<SoftwareBuffers> {
    let (Ok(width), Ok(height)) = (i32::try_from(physical.0), i32::try_from(physical.1)) else {
        return None;
    };
    let stride = width.checked_mul(4)?;
    let len = usize::try_from(stride)
        .ok()
        .zip(usize::try_from(height).ok())
        .and_then(|(stride, height)| stride.checked_mul(height))?;
    let mut pool = SlotPool::new(len, shm).ok()?;
    let (buffer, canvas) = pool
        .create_buffer(width, height, stride, wl_shm::Format::Argb8888)
        .ok()?;
    if !render_into(
        scene,
        physical.0,
        physical.1,
        Rgba::TRANSPARENT,
        canvas,
        ChannelOrder::Bgra,
    ) {
        return None;
    }
    if surface.version() >= wl_surface::REQ_OFFSET_SINCE {
        if buffer.attach_to(surface).is_err() {
            return None;
        }
        surface.offset(offset.0, offset.1);
    } else {
        surface.attach(Some(buffer.wl_buffer()), offset.0, offset.1);
    }
    surface.damage_buffer(0, 0, width, height);
    surface.commit();
    Some(SoftwareBuffers {
        pool,
        slots: vec![buffer],
        size: physical,
    })
}
