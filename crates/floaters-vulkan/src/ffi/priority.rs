//! Global GPU priority applies only to renderers that explicitly request it.
use crate::GpuPriority;
use ash::vk;
use std::ffi::CStr;

pub(super) fn extension(
    priority: GpuPriority,
    has: impl Fn(&CStr) -> bool,
) -> Option<&'static CStr> {
    if priority == GpuPriority::Normal {
        return None;
    }
    [
        ash::khr::global_priority::NAME,
        ash::ext::global_priority::NAME,
    ]
    .into_iter()
    .find(|name| has(name))
}

pub(super) struct QueueRequest {
    pub(super) family: u32,
    pub(super) priorities: &'static [f32],
    pub(super) high_global: bool,
}

pub(super) fn create(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    info: &vk::DeviceCreateInfo<'_>,
    requests: &[QueueRequest],
    priority: GpuPriority,
    extension: Option<&CStr>,
) -> Result<ash::Device, vk::Result> {
    if priority == GpuPriority::High && extension.is_none() {
        tracing::warn!("GPU global priority unsupported; compositor uses normal GPU priority");
    }
    with_fallback(extension.is_some(), |high| {
        let mut globals = vec![
            vk::DeviceQueueGlobalPriorityCreateInfoKHR::default()
                .global_priority(vk::QueueGlobalPriorityKHR::HIGH);
            requests.len()
        ];
        let queues: Vec<_> = requests
            .iter()
            .zip(&mut globals)
            .map(|(request, global)| {
                let queue = vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(request.family)
                    .queue_priorities(request.priorities);
                if high && request.high_global {
                    queue.push_next(global)
                } else {
                    queue
                }
            })
            .collect();
        let info = (*info).queue_create_infos(&queues);
        // SAFETY: Queried features and existing families are requested; all create-info chains live through the call.
        let device = unsafe { instance.create_device(physical, &info, None) }?;
        if priority == GpuPriority::High {
            tracing::info!(
                priority = if high { "high" } else { "normal" },
                "compositor GPU scheduling"
            );
        }
        Ok(device)
    })
}

fn with_fallback<T>(
    high: bool,
    mut create: impl FnMut(bool) -> Result<T, vk::Result>,
) -> Result<T, vk::Result> {
    match create(high) {
        Err(
            error @ (vk::Result::ERROR_NOT_PERMITTED_KHR | vk::Result::ERROR_INITIALIZATION_FAILED),
        ) if high => {
            tracing::warn!(
                ?error,
                "high GPU priority unavailable; compositor uses normal GPU priority"
            );
            create(false)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applications_do_not_enable_global_priority_and_compositors_accept_khr_or_ext() {
        assert_eq!(extension(GpuPriority::Normal, |_| true), None);
        assert_eq!(extension(GpuPriority::High, |_| false), None);
        assert_eq!(
            extension(GpuPriority::High, |_| true),
            Some(ash::khr::global_priority::NAME)
        );
        assert_eq!(
            extension(GpuPriority::High, |name| name
                == ash::ext::global_priority::NAME),
            Some(ash::ext::global_priority::NAME)
        );
    }

    #[test]
    fn priority_denial_or_exhaustion_retries_once_at_normal_priority() {
        for error in [
            vk::Result::ERROR_NOT_PERMITTED_KHR,
            vk::Result::ERROR_INITIALIZATION_FAILED,
        ] {
            let mut requests = Vec::new();
            let result = with_fallback(true, |high| {
                requests.push(high);
                if high { Err(error) } else { Ok(()) }
            });
            assert_eq!(result, Ok(()));
            assert_eq!(requests, [true, false]);
        }
    }

    #[test]
    fn successful_high_priority_and_normal_requests_create_only_one_device() {
        for high in [true, false] {
            let mut requests = Vec::new();
            assert_eq!(
                with_fallback(high, |request| {
                    requests.push(request);
                    Ok(())
                }),
                Ok(())
            );
            assert_eq!(requests, [high]);
        }
    }

    #[test]
    fn device_failures_and_failed_fallbacks_keep_their_original_error() {
        let mut calls = 0;
        assert_eq!(
            with_fallback(true, |_| {
                calls += 1;
                Err::<(), _>(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
            }),
            Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
        );
        assert_eq!(calls, 1);

        assert_eq!(
            with_fallback(true, |high| {
                Err::<(), _>(if high {
                    vk::Result::ERROR_NOT_PERMITTED_KHR
                } else {
                    vk::Result::ERROR_DEVICE_LOST
                })
            }),
            Err(vk::Result::ERROR_DEVICE_LOST)
        );
        calls = 0;
        assert_eq!(
            with_fallback(false, |_| {
                calls += 1;
                Err::<(), _>(vk::Result::ERROR_INITIALIZATION_FAILED)
            }),
            Err(vk::Result::ERROR_INITIALIZATION_FAILED)
        );
        assert_eq!(calls, 1);
    }
}
