//! Buffer sizes and formats offered to clients, and checks of what they attach.
use super::{
    handles::{CaptureTarget, SessionHandle, SessionId},
    service::CaptureBufferKind,
    session::stop_session,
    shm::validate_shm_buffer,
};
use crate::state::State;
use anyhow::Result;
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        allocator::{Buffer as _, dmabuf::Dmabuf},
        renderer::{Bind, ImportDma},
    },
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm},
    },
    utils::{Physical, Rectangle},
    wayland::{dmabuf::get_dmabuf, shm::with_buffer_contents},
};
use std::collections::BTreeMap;

/// Upper bound on client-supplied damage rectangles per frame before collapsing to full damage.
pub(super) const MAX_DAMAGE_RECTS: usize = 128;
/// SHM formats advertised to capture clients.
pub(super) const SHM_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Abgr8888,
    wl_shm::Format::Xbgr8888,
];

/// Advertised DMA-BUF render node `dev_t` and `(fourcc, modifiers)` list.
pub(super) struct DmabufConstraints {
    device: u64,
    pub(super) formats: Vec<(u32, Vec<u64>)>,
}

fn dmabuf_constraints_for(renderer: &VulkanRenderer) -> Option<DmabufConstraints> {
    let device = renderer.render_device()?;
    let target_formats = <VulkanRenderer as Bind<Dmabuf>>::supported_formats(renderer)?;
    let sampled_formats = renderer.dmabuf_formats();
    let mut grouped: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
    for format in target_formats.iter() {
        // Advertise formats that are both importable via zwp_linux_dmabuf_v1 and renderable via
        // Bind<Dmabuf> so create_immed and capture binding both succeed.
        if !sampled_formats.contains(format) {
            continue;
        }
        let code = format.code as u32;
        let modifier = u64::from(format.modifier);
        let entry = grouped.entry(code).or_default();
        if !entry.contains(&modifier) {
            entry.push(modifier);
        }
    }
    if grouped.is_empty() {
        return None;
    }
    Some(DmabufConstraints {
        device,
        formats: grouped.into_iter().collect(),
    })
}

pub(super) fn send_constraints(
    session: &ExtImageCopyCaptureSessionV1,
    size: (u32, u32),
    dmabuf: Option<&DmabufConstraints>,
) {
    session.buffer_size(size.0, size.1);
    for format in SHM_FORMATS {
        session.shm_format(format);
    }
    if let Some(dmabuf) = dmabuf {
        session.dmabuf_device(dmabuf.device.to_ne_bytes().to_vec());
        for (fourcc, modifiers) in &dmabuf.formats {
            let mut bytes = Vec::with_capacity(modifiers.len().saturating_mul(8));
            for modifier in modifiers {
                bytes.extend_from_slice(&modifier.to_ne_bytes());
            }
            session.dmabuf_format(*fourcc, bytes);
        }
    }
    session.done();
}

impl State {
    pub(super) fn ensure_dmabuf_constraints(&mut self) {
        if self.capture.cached_constraints.is_none() {
            self.capture.cached_constraints =
                self.active_renderer().and_then(dmabuf_constraints_for);
        }
    }

    pub(super) fn capture_target_size(&self, target: CaptureTarget) -> Option<(u32, u32)> {
        match target {
            CaptureTarget::Output(id) => {
                let size =
                    self.output_capture_placement(id)?
                        .rect(Rectangle::<i32, Physical>::from_size(
                            (
                                i32::try_from(self.policy.output_bounds(id)?.width()).ok()?,
                                i32::try_from(self.policy.output_bounds(id)?.height()).ok()?,
                            )
                                .into(),
                        ));
                Some((
                    u32::try_from(size.size.w).ok()?,
                    u32::try_from(size.size.h).ok()?,
                ))
            }
            CaptureTarget::Toplevel(id) => {
                if !self.windows.contains_key(&id) {
                    return None;
                }
                let geometry = self.policy.window(id)?.geometry();
                Some((geometry.width(), geometry.height()))
            }
            CaptureTarget::Cursor(cursor_id) => {
                let cursor = self.capture.cursor_sessions.get(&cursor_id)?;
                if cursor.stopped {
                    return None;
                }
                Some(self.current_cursor_size_and_hotspot().0)
            }
            CaptureTarget::Dead => None,
        }
    }

    /// Re-sends constraints to sessions whose target size changed, and stops sessions whose
    /// target no longer exists. Performs zero allocations in the common unchanged case.
    pub(crate) fn refresh_capture_constraints(&mut self) {
        if self.capture.sessions.is_empty() {
            return;
        }
        let mut needs_update = false;
        for session in self.capture.sessions.values() {
            if session.lifecycle.is_stopped() {
                continue;
            }
            let min_interval = self.capture_min_interval(session.target);
            if self.capture_target_size(session.target) != Some(session.target_size)
                || min_interval != session.min_interval
                || !self.crop_is_current(session)
            {
                needs_update = true;
                break;
            }
        }
        if !needs_update {
            return;
        }
        self.ensure_dmabuf_constraints();
        let ids: Vec<SessionId> = self.capture.sessions.keys().copied().collect();
        for id in ids {
            let Some((target, old_size, renegotiates, current, stopped)) =
                self.capture.sessions.get(&id).map(|session| {
                    (
                        session.target,
                        session.target_size,
                        matches!(session.resource, SessionHandle::Ext(_)),
                        self.crop_is_current(session),
                        session.lifecycle.is_stopped(),
                    )
                })
            else {
                continue;
            };
            if stopped {
                continue;
            }
            let min_interval = self.capture_min_interval(target);
            let new_size = self
                .capture_target_size(target)
                .filter(|size| current && (renegotiates || *size == old_size));
            match new_size {
                None => {
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        stop_session(session, &mut self.capture.retired_guards);
                    }
                }
                Some(new_size) if new_size != old_size => {
                    let constraints = self.capture.cached_constraints.as_ref();
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        session.target_size = new_size;
                        session.buffer_size = new_size;
                        session.min_interval = min_interval;
                        session.cache.dmabufs.clear();
                        session.lifecycle.mark_dirty();
                        if let SessionHandle::Ext(resource) = &session.resource {
                            send_constraints(resource, new_size, constraints);
                        }
                    }
                }
                Some(_) => {
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        session.min_interval = min_interval;
                    }
                }
            }
        }
    }

    pub(super) fn buffer_matches_constraints(
        &mut self,
        session_id: SessionId,
        buffer: &WlBuffer,
        expected: (u32, u32),
    ) -> Result<CaptureBufferKind, ()> {
        if let Some(session) = self.capture.sessions.get(&session_id)
            && let Some((_, cached)) = session
                .cache
                .dmabufs
                .iter()
                .find(|(buf, img)| buf == buffer && img.size() == expected)
        {
            return Ok(CaptureBufferKind::CachedDmabuf(cached.clone()));
        }
        if let Ok(dmabuf) = get_dmabuf(buffer) {
            let size = dmabuf.size();
            let matches_size = u32::try_from(size.w).ok() == Some(expected.0)
                && u32::try_from(size.h).ok() == Some(expected.1);
            if !matches_size {
                return Err(());
            }
            let supported = self
                .active_renderer()
                .is_some_and(|renderer| renderer.supports_dmabuf_target(dmabuf.format()));
            if !supported {
                return Err(());
            }
            return Ok(CaptureBufferKind::Dmabuf(dmabuf.clone()));
        }
        let shm = with_buffer_contents(buffer, |_, len, spec| {
            validate_shm_buffer(spec, len, expected).then_some(spec.format)
        });
        match shm {
            Ok(Some(format)) => Ok(CaptureBufferKind::Shm(format)),
            _ => Err(()),
        }
    }
}
