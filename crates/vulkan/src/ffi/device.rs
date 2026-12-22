//! The instance, logical device and its composition lanes.
use super::{
    formats::{FORMATS, vk_format},
    priority, wsi,
};
use crate::{Composition, Error, GpuPriority, PresentationWindow};
use ash::{Entry, vk};
use raw_window_handle::HasDisplayHandle;
use std::{cell::Cell, ffi::CStr, os::unix::fs::MetadataExt, path::Path, rc::Rc};

pub(super) struct Instance {
    pub(crate) entry: Entry,
    pub(crate) raw: ash::Instance,
}
impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: Device owners retain this instance and all devices have been destroyed.
        unsafe { self.raw.destroy_instance(None) };
    }
}
/// One queue and the composition path its submissions record.
pub(super) struct Lane {
    pub(crate) queue: vk::Queue,
    pub(crate) family: u32,
    /// [`Composition::Compute`] records `compose.comp` on a compute-only queue;
    /// [`Composition::Graphics`] records the graphics pipeline.
    pub(crate) composition: Composition,
    /// Whether the queue family runs compute shaders, which the backdrop blur needs.
    pub(super) blur: bool,
    pub(crate) timestamp_bits: u32,
    /// Counts this lane's submissions on adaptive devices, so the other lane can wait for
    /// the ones that used an image before it touches the image; null on single-lane devices.
    pub(crate) timeline: vk::Semaphore,
    /// Value of this lane's latest timeline signal.
    pub(crate) signaled: Cell<u64>,
}
/// Dedicated async queue for capture transfers so screen capture does not contend with display
/// composition on the GPU.
pub(super) struct CaptureQueue {
    pub(super) queue: vk::Queue,
    pub(crate) family: u32,
    /// Timeline semaphore tracking capture reads on device-local images so a display lane reusing
    /// that image waits on the GPU if a capture copy is still in flight; null when unsupported.
    pub(crate) timeline: vk::Semaphore,
    pub(crate) signaled: Cell<u64>,
}

pub(super) struct Device {
    pub(crate) instance: Rc<Instance>,
    pub(crate) raw: ash::Device,
    pub(crate) physical: vk::PhysicalDevice,
    /// One lane, or for [`Composition::Adaptive`] a compute lane followed by a graphics lane.
    pub(crate) lanes: Vec<Lane>,
    /// Dedicated lower-priority queue for capture transfers (falls back to `lanes[0]` on single-queue GPUs).
    pub(crate) capture: CaptureQueue,
    /// The configured composition after fallback.
    pub(crate) composition: Composition,
    /// Whether `VK_EXT_memory_priority` is enabled for compositor allocations.
    pub(crate) memory_priority: bool,
    /// Present when `VK_EXT_calibrated_timestamps` reads the device clock for lane probes.
    pub(super) calibrated: Option<ash::ext::calibrated_timestamps::Device>,
    /// Whether swapchain images of the window surface can be transfer sources, which
    /// graphics composition needs to blur them in place.
    pub(crate) window_readable: bool,
    /// Storage-buffer offset alignment for compute command segments, a power of two.
    pub(super) storage_alignment: usize,
    pub(crate) external: Option<ash::khr::external_semaphore_fd::Device>,
    pub(crate) memory: vk::PhysicalDeviceMemoryProperties,
    pub(crate) surface: Option<Rc<wsi::Surface>>,
    pub(crate) presenter: Option<wsi::presenter::Presenter>,
    pub(crate) max_dimension: u32,
    pub(super) timestamp_period: f32,
    pub(super) name: String,
    pub(super) render_node_id: Option<libc::dev_t>,
    /// Persistent `FREE_DESCRIPTOR_SET` pool for per-image cached graphics sampler descriptor sets,
    /// avoiding per-frame `vkResetDescriptorPool`/`vkAllocateDescriptorSets`/`vkUpdateDescriptorSets`.
    pub(crate) sampler_pool: vk::DescriptorPool,
}
impl Device {
    /// Whether some lane records `composition`.
    pub(super) fn supports(&self, composition: Composition) -> bool {
        self.lanes
            .iter()
            .any(|lane| lane.composition == composition)
    }
    /// The lane recording `composition`.
    pub(super) fn lane_of(&self, composition: Composition) -> Option<usize> {
        self.lanes
            .iter()
            .position(|lane| lane.composition == composition)
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        self.presenter.take();
        if self.sampler_pool != vk::DescriptorPool::null() {
            // SAFETY: Every Image holding a set from this pool has already dropped before Device::drop.
            unsafe { self.raw.destroy_descriptor_pool(self.sampler_pool, None) };
        }
        // SAFETY: Engine drained every capture submission before dropping the device; null handles are permitted.
        unsafe { self.raw.destroy_semaphore(self.capture.timeline, None) };
        for lane in &self.lanes {
            // SAFETY: Engine drained every submission that signals or waits on this semaphore; null handles are permitted.
            unsafe { self.raw.destroy_semaphore(lane.timeline, None) };
        }
        // SAFETY: Every resource retains this device and Engine drains submissions before its final reference is dropped.
        unsafe { self.raw.destroy_device(None) };
    }
}
impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}
#[expect(
    clippy::too_many_lines,
    reason = "Device creation keeps queried feature chains and their enabled values together"
)]
pub(super) fn create_device(
    node: Option<&Path>,
    window: Option<Rc<dyn PresentationWindow>>,
    priority: GpuPriority,
    composition: Composition,
) -> Result<Rc<Device>, Error> {
    // SAFETY: ash loads the process Vulkan loader and owns its library lifetime in Instance.
    let entry = unsafe { Entry::load() }?;
    let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let mut required = window
        .as_ref()
        .map(|window| {
            let display = window
                .display_handle()
                .map_err(|_| Error::Unsupported("window display handle"))?;
            Ok::<_, Error>(ash_window::enumerate_required_extensions(display.as_raw())?)
        })
        .transpose()?
        .unwrap_or(&[])
        .to_vec();
    if window.is_some() {
        required.push(ash::khr::get_surface_capabilities2::NAME.as_ptr());
        required.push(ash::ext::surface_maintenance1::NAME.as_ptr());
    }
    // SAFETY: Required extensions come from the retained window's display backend.
    let raw = unsafe {
        entry.create_instance(
            &vk::InstanceCreateInfo::default()
                .application_info(&application)
                .enabled_extension_names(&required),
            None,
        )
    }?;
    let instance = Rc::new(Instance { entry, raw });
    let surface = window
        .map(|window| wsi::Surface::new(Rc::clone(&instance), window))
        .transpose()?;
    // SAFETY: Instance remains live through physical-device enumeration.
    let devices = unsafe { instance.raw.enumerate_physical_devices() }?;
    let requested = node.map(std::fs::metadata).transpose()?.map(|m| m.rdev());
    for physical in devices {
        // SAFETY: Physical device was enumerated by this instance.
        let properties = unsafe { instance.raw.get_physical_device_properties(physical) };
        if properties.api_version < vk::API_VERSION_1_3 {
            continue;
        }
        // SAFETY: Physical device is live and has no extension layer filter.
        let extensions = unsafe { instance.raw.enumerate_device_extension_properties(physical) }?;
        let has = |name: &CStr| {
            extensions.iter().any(|e| {
                // SAFETY: Vulkan extension_name is a NUL-terminated fixed-size C array.
                (unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }) == name
            })
        };
        let names = [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
            ash::khr::external_semaphore_fd::NAME,
            ash::ext::queue_family_foreign::NAME,
            ash::ext::physical_device_drm::NAME,
        ];
        if (surface.is_some() || requested.is_some()) && !names.iter().all(|name| has(name)) {
            continue;
        }
        if surface.is_some()
            && (!has(ash::khr::swapchain::NAME) || !has(ash::ext::swapchain_maintenance1::NAME))
        {
            continue;
        }
        if !has(ash::khr::external_semaphore_fd::NAME) {
            continue;
        }
        let mut semaphore = vk::ExternalSemaphoreProperties::default();
        // SAFETY: The handle type is defined and the physical device is live.
        unsafe {
            instance
                .raw
                .get_physical_device_external_semaphore_properties(
                    physical,
                    &vk::PhysicalDeviceExternalSemaphoreInfo::default()
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                    &mut semaphore,
                );
        };
        if !semaphore.external_semaphore_features.contains(
            vk::ExternalSemaphoreFeatureFlags::IMPORTABLE
                | vk::ExternalSemaphoreFeatureFlags::EXPORTABLE,
        ) {
            continue;
        }
        let render_device = if has(ash::ext::physical_device_drm::NAME) {
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            // SAFETY: The extension is present, the physical device is live and the output chain is initialized.
            unsafe {
                instance
                    .raw
                    .get_physical_device_properties2(physical, &mut props);
            }
            if drm.has_render != 0 {
                u32::try_from(drm.render_major)
                    .ok()
                    .zip(u32::try_from(drm.render_minor).ok())
                    .map(|(major, minor)| libc::makedev(major, minor))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(dev) = requested {
            if render_device != Some(dev) {
                continue;
            }
            let mut semaphore = vk::ExternalSemaphoreProperties::default();
            // SAFETY: This output query uses a defined external semaphore handle type.
            unsafe {
                instance
                    .raw
                    .get_physical_device_external_semaphore_properties(
                        physical,
                        &vk::PhysicalDeviceExternalSemaphoreInfo::default()
                            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                        &mut semaphore,
                    );
            };
            if !semaphore.external_semaphore_features.contains(
                vk::ExternalSemaphoreFeatureFlags::IMPORTABLE
                    | vk::ExternalSemaphoreFeatureFlags::EXPORTABLE,
            ) {
                continue;
            }
        }
        let mut dynamic = vk::PhysicalDeviceDynamicRenderingFeatures::default();
        let mut indexing = vk::PhysicalDeviceDescriptorIndexingFeatures::default();
        let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        let mut priority_features = vk::PhysicalDeviceMemoryPriorityFeaturesEXT::default();
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut dynamic)
            .push_next(&mut indexing)
            .push_next(&mut timeline);
        let memory_priority_extension = has(ash::ext::memory_priority::NAME);
        if memory_priority_extension {
            features = features.push_next(&mut priority_features);
        }
        let mut maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default();
        if surface.is_some() {
            features = features.push_next(&mut maintenance);
        }
        // SAFETY: Feature output chain is valid for Vulkan 1.3.
        unsafe {
            instance
                .raw
                .get_physical_device_features2(physical, &mut features);
        };
        let base = features.features;
        if dynamic.dynamic_rendering == 0 {
            continue;
        }
        if surface.is_some() && maintenance.swapchain_maintenance1 == 0 {
            continue;
        }
        // SAFETY: Queue families belong to this physical device.
        let families = unsafe {
            instance
                .raw
                .get_physical_device_queue_family_properties(physical)
        };
        let compute_family = if surface.is_none() && composition != Composition::Graphics {
            compute_family(
                &instance.raw,
                physical,
                &families,
                &base,
                indexing.descriptor_binding_partially_bound != 0,
            )
        } else {
            None
        };
        // The backdrop blur runs compute shaders, so prefer a family that also has them.
        let graphics = |flags: vk::QueueFlags| {
            families
                .iter()
                .enumerate()
                .position(|(index, f)| {
                    f.queue_count > 0
                        && f.queue_flags.contains(flags)
                        && surface.as_ref().is_none_or(|s| {
                            u32::try_from(index).is_ok_and(|index| s.supports(physical, index))
                        })
                })
                .and_then(|i| u32::try_from(i).ok())
        };
        let graphics_family = graphics(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            .or_else(|| graphics(vk::QueueFlags::GRAPHICS));
        let adaptive = composition == Composition::Adaptive && timeline.timeline_semaphore != 0;
        let (lane_families, selected) = match (compute_family, graphics_family) {
            (Some(compute), Some(graphics)) if adaptive => (
                vec![
                    (compute, Composition::Compute),
                    (graphics, Composition::Graphics),
                ],
                Composition::Adaptive,
            ),
            (Some(family), _) if composition == Composition::Compute => {
                (vec![(family, Composition::Compute)], Composition::Compute)
            }
            (_, Some(family)) => (vec![(family, Composition::Graphics)], Composition::Graphics),
            (Some(family), None) => (vec![(family, Composition::Compute)], Composition::Compute),
            (None, None) => continue,
        };
        let family_flags = |family: u32| {
            usize::try_from(family)
                .ok()
                .and_then(|family| families.get(family))
        };
        let window_readable = surface.as_ref().is_none_or(|surface| {
            surface.supports_usage(physical, vk::ImageUsageFlags::TRANSFER_SRC)
        });
        if surface.is_none() {
            tracing::info!(
                composition = ?selected,
                requested = ?composition,
                families = ?lane_families.iter().map(|(family, _)| *family).collect::<Vec<_>>(),
                "Vulkan composition queue"
            );
        }
        let memory_priority = memory_priority_extension && priority_features.memory_priority != 0;
        let calibrated =
            lane_families.len() == 2 && has(ash::ext::calibrated_timestamps::NAME) && {
                let domains =
                    ash::ext::calibrated_timestamps::Instance::new(&instance.entry, &instance.raw);
                // SAFETY: The extension is present and the physical device is live.
                unsafe { domains.get_physical_device_calibrateable_time_domains(physical) }
                    .is_ok_and(|domains| domains.contains(&vk::TimeDomainEXT::DEVICE))
            };
        let priority_extension = priority::extension(priority, has);
        let mut ext: Vec<_> =
            if requested.is_some() || (surface.is_some() && names.iter().all(|name| has(name))) {
                names.iter().map(|name| name.as_ptr()).collect()
            } else {
                vec![ash::khr::external_semaphore_fd::NAME.as_ptr()]
            };
        if surface.is_some() {
            ext.push(ash::khr::swapchain::NAME.as_ptr());
            ext.push(ash::ext::swapchain_maintenance1::NAME.as_ptr());
        }
        if let Some(extension) = priority_extension {
            ext.push(extension.as_ptr());
        }
        if memory_priority {
            ext.push(ash::ext::memory_priority::NAME.as_ptr());
        }
        if calibrated {
            ext.push(ash::ext::calibrated_timestamps::NAME.as_ptr());
        }
        let mut enabled =
            vk::PhysicalDeviceDynamicRenderingFeatures::default().dynamic_rendering(true);
        let mut enabled_maintenance = vk::PhysicalDeviceSwapchainMaintenance1FeaturesEXT::default()
            .swapchain_maintenance1(true);
        let compute_features = vk::PhysicalDeviceFeatures::default()
            .shader_storage_image_read_without_format(true)
            .shader_storage_image_write_without_format(true)
            .shader_sampled_image_array_dynamic_indexing(true);
        let mut enabled_indexing = vk::PhysicalDeviceDescriptorIndexingFeatures::default()
            .descriptor_binding_partially_bound(true);
        let mut enabled_timeline =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let mut enabled_priority =
            vk::PhysicalDeviceMemoryPriorityFeaturesEXT::default().memory_priority(true);
        let mut info = vk::DeviceCreateInfo::default()
            .enabled_extension_names(&ext)
            .push_next(&mut enabled);
        if surface.is_some() {
            info = info.push_next(&mut enabled_maintenance);
        }
        if selected != Composition::Graphics {
            info = info
                .enabled_features(&compute_features)
                .push_next(&mut enabled_indexing);
        }
        let use_timeline = timeline.timeline_semaphore != 0;
        if use_timeline {
            info = info.push_next(&mut enabled_timeline);
        }
        if memory_priority {
            info = info.push_next(&mut enabled_priority);
        }
        // Pick a dedicated lower-priority queue for async capture transfers so screen capture
        // never contends with display composition queues on the GPU.
        let transfer_only_family = families
            .iter()
            .enumerate()
            .find(|(_, family)| {
                family.queue_count > 0
                    && !family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && (family.queue_flags.contains(vk::QueueFlags::COMPUTE)
                        || family.queue_flags.contains(vk::QueueFlags::TRANSFER))
            })
            .and_then(|(index, _)| u32::try_from(index).ok());
        let mut queue_requests: Vec<priority::QueueRequest> = Vec::new();
        let mut capture_spec: Option<(u32, u32, bool)> = None;
        for (family, _) in &lane_families {
            if let Some(tf) = transfer_only_family
                && tf == *family
                && family_flags(*family).is_some_and(|props| props.queue_count >= 2)
                && capture_spec.is_none()
            {
                queue_requests.push(priority::QueueRequest {
                    family: *family,
                    priorities: &[1.0, 0.25],
                    high_global: true,
                });
                capture_spec = Some((*family, 1, true));
            } else {
                queue_requests.push(priority::QueueRequest {
                    family: *family,
                    priorities: &[1.0],
                    high_global: true,
                });
            }
        }
        if capture_spec.is_none()
            && let Some(tf) = transfer_only_family
            && !lane_families.iter().any(|(family, _)| *family == tf)
        {
            queue_requests.push(priority::QueueRequest {
                family: tf,
                priorities: &[0.25],
                high_global: false,
            });
            capture_spec = Some((tf, 0, true));
        }
        let (capture_family, capture_index, capture_dedicated) =
            capture_spec.unwrap_or((lane_families[0].0, 0, false));
        let raw = priority::create(
            &instance.raw,
            physical,
            &info,
            &queue_requests,
            priority,
            priority_extension,
        )?;
        let mut lanes = Vec::with_capacity(lane_families.len());
        for (family, lane_composition) in &lane_families {
            let properties = family_flags(*family);
            let timeline = if selected == Composition::Adaptive && use_timeline {
                let mut kind = vk::SemaphoreTypeCreateInfo::default()
                    .semaphore_type(vk::SemaphoreType::TIMELINE)
                    .initial_value(0);
                // SAFETY: Timeline semaphores are enabled; Device::drop destroys this one.
                match unsafe {
                    raw.create_semaphore(
                        &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                        None,
                    )
                } {
                    Ok(semaphore) => semaphore,
                    Err(error) => {
                        for lane in &lanes {
                            let lane: &Lane = lane;
                            // SAFETY: No submission used the semaphores created so far.
                            unsafe { raw.destroy_semaphore(lane.timeline, None) };
                        }
                        // SAFETY: Nothing else was created on the new device.
                        unsafe { raw.destroy_device(None) };
                        return Err(error.into());
                    }
                }
            } else {
                vk::Semaphore::null()
            };
            lanes.push(Lane {
                // SAFETY: Queue zero of every lane family was requested at device creation.
                queue: unsafe { raw.get_device_queue(*family, 0) },
                family: *family,
                composition: *lane_composition,
                blur: properties
                    .is_some_and(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE)),
                timestamp_bits: properties.map_or(0, |family| family.timestamp_valid_bits),
                timeline,
                signaled: Cell::new(0),
            });
        }
        let capture_timeline = if use_timeline {
            let mut kind = vk::SemaphoreTypeCreateInfo::default()
                .semaphore_type(vk::SemaphoreType::TIMELINE)
                .initial_value(0);
            // SAFETY: Timeline semaphores are enabled; Device::drop destroys this one.
            match unsafe {
                raw.create_semaphore(
                    &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                    None,
                )
            } {
                Ok(semaphore) => semaphore,
                Err(error) => {
                    for lane in &lanes {
                        // SAFETY: No submission used the lane semaphores.
                        unsafe { raw.destroy_semaphore(lane.timeline, None) };
                    }
                    // SAFETY: Nothing else was created on the new device.
                    unsafe { raw.destroy_device(None) };
                    return Err(error.into());
                }
            }
        } else {
            vk::Semaphore::null()
        };
        let capture = CaptureQueue {
            // SAFETY: `(capture_family, capture_index)` was requested in `queue_requests`.
            queue: unsafe { raw.get_device_queue(capture_family, capture_index) },
            family: capture_family,
            timeline: capture_timeline,
            signaled: Cell::new(0),
        };
        if surface.is_none() {
            tracing::info!(
                capture_family,
                capture_index,
                dedicated = capture_dedicated,
                "Vulkan async capture queue"
            );
        }
        // SAFETY: Physical device memory properties are immutable.
        let memory = unsafe { instance.raw.get_physical_device_memory_properties(physical) };
        // SAFETY: Vulkan device_name is a NUL-terminated fixed-size C array.
        let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let external = Some(ash::khr::external_semaphore_fd::Device::new(
            &instance.raw,
            &raw,
        ));
        let calibrated =
            calibrated.then(|| ash::ext::calibrated_timestamps::Device::new(&instance.raw, &raw));
        let sampler_pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 2048,
        }];
        // SAFETY: The newly created Vulkan device is live; pool is destroyed in Device::drop.
        let sampler_pool = unsafe {
            raw.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(2048)
                    .pool_sizes(&sampler_pool_sizes),
                None,
            )
        }
        .unwrap_or(vk::DescriptorPool::null());
        let mut device = Device {
            instance,
            raw,
            physical,
            lanes,
            capture,
            composition: selected,
            memory_priority,
            calibrated,
            window_readable,
            storage_alignment: usize::try_from(
                properties.limits.min_storage_buffer_offset_alignment,
            )
            .ok()
            .filter(|alignment| alignment.is_power_of_two())
            .unwrap_or(256)
            .max(16),
            external,
            memory,
            surface,
            presenter: None,
            max_dimension: properties.limits.max_image_dimension2_d,
            timestamp_period: properties.limits.timestamp_period,
            name,
            render_node_id: render_device,
            sampler_pool,
        };
        if device.surface.is_some() {
            device.presenter = Some(wsi::presenter::Presenter::new(
                &device.instance.raw,
                &device.raw,
                device.lanes[0].queue,
            )?);
        }
        return Ok(Rc::new(device));
    }
    Err(Error::Unsupported(
        "no Vulkan 1.3 graphics device matches requested DRM node and synchronization capabilities",
    ))
}
/// A compute-only queue family usable by `compose.comp`, or `None` when the device lacks
/// format-less storage access for every composited format, partially bound descriptors,
/// or dynamically indexed sampler arrays.
fn compute_family(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    families: &[vk::QueueFamilyProperties],
    features: &vk::PhysicalDeviceFeatures,
    partially_bound: bool,
) -> Option<u32> {
    if features.shader_storage_image_read_without_format == 0
        || features.shader_storage_image_write_without_format == 0
        || features.shader_sampled_image_array_dynamic_indexing == 0
        || !partially_bound
    {
        return None;
    }
    let required = vk::FormatFeatureFlags2::STORAGE_IMAGE
        | vk::FormatFeatureFlags2::STORAGE_READ_WITHOUT_FORMAT
        | vk::FormatFeatureFlags2::STORAGE_WRITE_WITHOUT_FORMAT
        | vk::FormatFeatureFlags2::SAMPLED_IMAGE;
    let formats_supported = FORMATS.iter().all(|code| {
        vk_format(*code).is_ok_and(|format| {
            let mut features3 = vk::FormatProperties3::default();
            let mut properties = vk::FormatProperties2::default().push_next(&mut features3);
            // SAFETY: Vulkan 1.3 devices accept FormatProperties3 in the output chain.
            unsafe {
                instance.get_physical_device_format_properties2(physical, format, &mut properties);
            };
            features3.optimal_tiling_features.contains(required)
        })
    });
    if !formats_supported {
        return None;
    }
    families
        .iter()
        .position(|family| {
            family.queue_count > 0
                && family.queue_flags.contains(vk::QueueFlags::COMPUTE)
                && !family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
        })
        .and_then(|index| u32::try_from(index).ok())
}
