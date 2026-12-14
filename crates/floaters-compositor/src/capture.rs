//! `ext-image-capture-source-v1` and `ext-image-copy-capture-v1`: display, toplevel and cursor
//! capture into client-submitted `wl_shm` or `zwp_linux_dmabuf_v1` buffers.
//!
//! Ownership and threading: owned by [`State`] on the single calloop thread. Sessions and cursor
//! sessions are stored in maps keyed by monotonic IDs and capped at [`MAX_SESSIONS`].
//!
//! Security: while secure mode is active, output captures draw the blurred desktop snapshot (or
//! clear color) without the prompt surface so passwords are never leaked into a stream.
use crate::{
    protocol::State,
    scene::{Scene, SceneElement, SurfaceBuffer, blur},
};
use anyhow::{Context as _, Result};
use floaters_core::{OutputId, Rect, WindowId};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        allocator::{Buffer as _, dmabuf::Dmabuf},
        renderer::{Bind, Color32F, ImportDma, Renderer, damage::OutputDamageTracker},
    },
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        wayland_protocols::ext::{
            image_capture_source::v1::server::{
                ext_foreign_toplevel_image_capture_source_manager_v1::{
                    self, ExtForeignToplevelImageCaptureSourceManagerV1,
                },
                ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
                ext_output_image_capture_source_manager_v1::{
                    self, ExtOutputImageCaptureSourceManagerV1,
                },
            },
            image_copy_capture::v1::server::{
                ext_image_copy_capture_cursor_session_v1::{
                    self, ExtImageCopyCaptureCursorSessionV1,
                },
                ext_image_copy_capture_frame_v1::{
                    self, ExtImageCopyCaptureFrameV1, FailureReason,
                },
                ext_image_copy_capture_manager_v1::{
                    self, ExtImageCopyCaptureManagerV1, Options as CaptureOptions,
                },
                ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_output, wl_shm},
        },
    },
    utils::{Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Size, Transform},
    wayland::{
        dmabuf::get_dmabuf,
        foreign_toplevel_list::ForeignToplevelHandle,
        shm::{BufferData, with_buffer_contents, with_buffer_contents_mut},
    },
};
use std::collections::{BTreeMap, HashMap};

const VERSION: u32 = 1;
/// Upper bound on concurrent capture sessions to keep untrusted clients bounded.
const MAX_SESSIONS: usize = 64;
/// Upper bound on client-supplied damage rectangles per frame before collapsing to full damage.
const MAX_DAMAGE_RECTS: usize = 128;
/// Background color matching the compositor's desktop clear color.
const DESKTOP_CLEAR: Color32F = Color32F::new(0.035, 0.045, 0.065, 1.0);
/// Transparent clear color for isolated toplevel and cursor captures.
const TRANSPARENT_CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 0.0);
/// SHM formats advertised to capture clients.
const SHM_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Abgr8888,
    wl_shm::Format::Xbgr8888,
];

/// Registers the image capture source and copy-capture Wayland globals.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, ExtOutputImageCaptureSourceManagerV1, _>(VERSION, ManagerData);
    display.create_global::<State, ExtForeignToplevelImageCaptureSourceManagerV1, _>(
        VERSION,
        ManagerData,
    );
    display.create_global::<State, ExtImageCopyCaptureManagerV1, _>(VERSION, ManagerData);
}

/// Global and manager user data.
pub(crate) struct ManagerData;

/// What an [`ExtImageCaptureSourceV1`] refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureTarget {
    Output(OutputId),
    Toplevel(WindowId),
    Cursor(CursorSessionId),
    Dead,
}

/// User data on [`ExtImageCaptureSourceV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceData(pub(crate) CaptureTarget);

/// Monotonic capture session identifier. `SessionId(0)` is reserved for inert error resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionId(u64);

/// Monotonic pointer cursor session identifier. `CursorSessionId(0)` is inert.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CursorSessionId(u64);

/// User data on [`ExtImageCopyCaptureSessionV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionData(SessionId);

/// User data on [`ExtImageCopyCaptureFrameV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameData {
    session: SessionId,
    frame_id: u64,
}

/// User data on [`ExtImageCopyCaptureCursorSessionV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CursorSessionData(CursorSessionId);

struct PendingFrame {
    id: u64,
    resource: ExtImageCopyCaptureFrameV1,
    buffer: Option<WlBuffer>,
    damage: Vec<Rectangle<i32, BufferCoord>>,
    captured: bool,
    done: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionLifecycle {
    Active { first_frame_sent: bool, dirty: bool },
    Stopped,
}

impl SessionLifecycle {
    fn is_stopped(self) -> bool {
        matches!(self, Self::Stopped)
    }

    fn is_ready(self) -> bool {
        matches!(
            self,
            Self::Active {
                first_frame_sent: false,
                ..
            } | Self::Active { dirty: true, .. }
        )
    }

    fn mark_dirty(&mut self) {
        if let Self::Active { dirty, .. } = self {
            *dirty = true;
        }
    }

    fn mark_captured(&mut self) {
        if let Self::Active {
            first_frame_sent,
            dirty,
        } = self
        {
            *first_frame_sent = true;
            *dirty = false;
        }
    }
}

struct CaptureSession {
    resource: ExtImageCopyCaptureSessionV1,
    target: CaptureTarget,
    paint_cursors: bool,
    lifecycle: SessionLifecycle,
    buffer_size: (u32, u32),
    frame: Option<PendingFrame>,
}

struct ReadyCapture {
    session_id: SessionId,
    target: CaptureTarget,
    paint_cursors: bool,
    size: (u32, u32),
    buffer: WlBuffer,
}

struct CursorSession {
    resource: ExtImageCopyCaptureCursorSessionV1,
    target: CaptureTarget,
    capture_session: Option<SessionId>,
    stopped: bool,
    entered: bool,
    position: Option<(i32, i32)>,
    hotspot: Option<(i32, i32)>,
}

/// All live image-copy-capture sessions and cursor sessions.
#[derive(Default)]
pub(crate) struct CaptureState {
    next_id: u64,
    sessions: HashMap<SessionId, CaptureSession>,
    cursor_sessions: HashMap<CursorSessionId, CursorSession>,
}

impl CaptureState {
    fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    /// Whether any session has a captured frame ready to be rendered now.
    pub(crate) fn has_ready_work(&self) -> bool {
        self.sessions.values().any(|session| {
            session.lifecycle.is_ready()
                && session.resource.is_alive()
                && session
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.captured && !frame.done && frame.resource.is_alive())
        })
    }

    /// Marks every active capture session targeting `output` dirty.
    pub(crate) fn mark_output_dirty(&mut self, output: OutputId) {
        for session in self.sessions.values_mut() {
            if session.target == CaptureTarget::Output(output) {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Marks every active capture session targeting `window` dirty.
    pub(crate) fn mark_window_dirty(&mut self, window: WindowId) {
        for session in self.sessions.values_mut() {
            if session.target == CaptureTarget::Toplevel(window) {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Marks every active non-cursor capture session dirty.
    pub(crate) fn mark_all_dirty(&mut self) {
        for session in self.sessions.values_mut() {
            if !matches!(session.target, CaptureTarget::Cursor(_)) {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Marks every capture session that includes cursors dirty (after pointer motion or cursor change).
    pub(crate) fn mark_cursor_dirty(&mut self, image_changed: bool) {
        for session in self.sessions.values_mut() {
            if session.paint_cursors
                || (image_changed && matches!(session.target, CaptureTarget::Cursor(_)))
            {
                session.lifecycle.mark_dirty();
            }
        }
    }

    /// Stops every session targeting `output`.
    pub(crate) fn output_removed(&mut self, output: OutputId) {
        self.stop_target(CaptureTarget::Output(output));
    }

    /// Stops every session targeting `window`.
    pub(crate) fn window_removed(&mut self, window: WindowId) {
        self.stop_target(CaptureTarget::Toplevel(window));
    }

    fn stop_target(&mut self, target: CaptureTarget) {
        let mut cursor_capture_ids = Vec::new();
        for cursor in self.cursor_sessions.values_mut() {
            if !cursor.stopped && cursor.target == target {
                cursor.stopped = true;
                if cursor.entered {
                    cursor.entered = false;
                    cursor.resource.leave();
                }
                if let Some(session_id) = cursor.capture_session {
                    cursor_capture_ids.push(session_id);
                }
            }
        }
        for (id, session) in &mut self.sessions {
            if !session.lifecycle.is_stopped()
                && (session.target == target || cursor_capture_ids.contains(id))
            {
                stop_session(session);
            }
        }
    }
}

fn stop_session(session: &mut CaptureSession) {
    if session.lifecycle.is_stopped() {
        return;
    }
    session.lifecycle = SessionLifecycle::Stopped;
    if let Some(frame) = &mut session.frame
        && frame.captured
        && !frame.done
    {
        frame.done = true;
        frame.resource.failed(FailureReason::Stopped);
    }
    session.resource.stopped();
}

/// Advertised DMA-BUF render node `dev_t` and `(fourcc, modifiers)` list.
struct DmabufConstraints {
    device: u64,
    formats: Vec<(u32, Vec<u64>)>,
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

fn send_constraints(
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
    fn active_renderer(&self) -> Option<&VulkanRenderer> {
        self.backend
            .as_ref()
            .map(|backend| &backend.renderer)
            .or_else(|| self.headless.as_ref().map(|backend| &backend.renderer))
            .or_else(|| self.nested.as_ref().map(|backend| &backend.renderer))
    }

    /// Resolves a Wayland [`Output`] to the compositor's [`OutputId`].
    pub(crate) fn output_id_for_output(&self, output: &Output) -> Option<OutputId> {
        if let Some(backend) = &self.backend {
            return backend
                .outputs
                .iter()
                .find(|native| &native.output == output)
                .map(|native| native.id);
        }
        if let Some(headless) = &self.headless {
            return headless
                .outputs
                .iter()
                .find(|headless| headless.enabled() && &headless.output == output)
                .map(|headless| headless.id);
        }
        if let Some(nested) = &self.nested {
            return (&nested.output == output).then_some(nested.id);
        }
        #[cfg(test)]
        if let Some((id, _, test_output)) = &self.test_layer_output
            && test_output == output
        {
            return Some(*id);
        }
        None
    }

    fn capture_target_size(&self, target: CaptureTarget) -> Option<(u32, u32)> {
        match target {
            CaptureTarget::Output(id) => {
                let bounds = self.policy.output_bounds(id)?;
                Some((bounds.width(), bounds.height()))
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

    fn current_cursor_size_and_hotspot(&self) -> ((u32, u32), (i32, i32)) {
        match &self.cursor {
            CursorImageStatus::Surface(surface) => {
                let bbox = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
                let hotspot = crate::cursor::hotspot(surface);
                let width = u32::try_from(bbox.size.w).unwrap_or(0).max(1);
                let height = u32::try_from(bbox.size.h).unwrap_or(0).max(1);
                ((width, height), (hotspot.x, hotspot.y))
            }
            CursorImageStatus::Named(_) => self.cursor_theme.current_size_and_hotspot(),
            CursorImageStatus::Hidden => ((1, 1), (0, 0)),
        }
    }

    fn target_bounds(&self, target: CaptureTarget) -> Option<Rect> {
        match target {
            CaptureTarget::Output(id) => self.policy.output_bounds(id),
            CaptureTarget::Toplevel(id) => self
                .windows
                .contains_key(&id)
                .then(|| self.policy.window(id).map(floaters_core::Window::geometry))
                .flatten(),
            CaptureTarget::Cursor(_) | CaptureTarget::Dead => None,
        }
    }

    /// Synchronizes cursor session enter/leave/position/hotspot events after pointer motion or
    /// cursor image changes.
    pub(crate) fn sync_capture_cursors(&mut self, image_changed: bool) {
        self.capture.mark_cursor_dirty(image_changed);
        if self.capture.cursor_sessions.is_empty() {
            return;
        }
        let pointer = self.pointer_location.to_i32_round::<i32>();
        let cursor_visible = !matches!(self.cursor, CursorImageStatus::Hidden);
        let (cursor_size, hotspot) = self.current_cursor_size_and_hotspot();
        let cursor_rect: Rectangle<i32, Logical> = Rectangle::new(
            (
                pointer.x.saturating_sub(hotspot.0),
                pointer.y.saturating_sub(hotspot.1),
            )
                .into(),
            (
                i32::try_from(cursor_size.0).unwrap_or(i32::MAX),
                i32::try_from(cursor_size.1).unwrap_or(i32::MAX),
            )
                .into(),
        );
        let ids: Vec<CursorSessionId> = self.capture.cursor_sessions.keys().copied().collect();
        for id in ids {
            let Some(target) = self
                .capture
                .cursor_sessions
                .get(&id)
                .filter(|cursor| !cursor.stopped)
                .map(|cursor| cursor.target)
            else {
                continue;
            };
            let Some(bounds) = self.target_bounds(target) else {
                continue;
            };
            let target_rect: Rectangle<i32, Logical> = Rectangle::new(
                (bounds.x(), bounds.y()).into(),
                (
                    i32::try_from(bounds.width()).unwrap_or(i32::MAX),
                    i32::try_from(bounds.height()).unwrap_or(i32::MAX),
                )
                    .into(),
            );
            let inside = cursor_visible && target_rect.overlaps(cursor_rect);
            let local_pos = (
                pointer.x.saturating_sub(bounds.x()),
                pointer.y.saturating_sub(bounds.y()),
            );
            let Some(cursor) = self.capture.cursor_sessions.get_mut(&id) else {
                continue;
            };
            if inside {
                if !cursor.entered {
                    cursor.entered = true;
                    cursor.position = None;
                    cursor.hotspot = None;
                    cursor.resource.enter();
                }
                if cursor.position != Some(local_pos) {
                    cursor.position = Some(local_pos);
                    cursor.resource.position(local_pos.0, local_pos.1);
                }
                if cursor.hotspot != Some(hotspot) {
                    cursor.hotspot = Some(hotspot);
                    cursor.resource.hotspot(hotspot.0, hotspot.1);
                }
            } else if cursor.entered {
                cursor.entered = false;
                cursor.position = None;
                cursor.hotspot = None;
                cursor.resource.leave();
            }
        }
        if image_changed {
            self.refresh_capture_constraints();
        }
    }

    /// Re-sends constraints to sessions whose target size changed, and stops sessions whose
    /// target no longer exists.
    pub(crate) fn refresh_capture_constraints(&mut self) {
        if self.capture.sessions.is_empty() {
            return;
        }
        let dmabuf = self.active_renderer().and_then(dmabuf_constraints_for);
        let ids: Vec<SessionId> = self.capture.sessions.keys().copied().collect();
        for id in ids {
            let Some((target, old_size, stopped)) = self.capture.sessions.get(&id).map(|session| {
                (
                    session.target,
                    session.buffer_size,
                    session.lifecycle.is_stopped(),
                )
            }) else {
                continue;
            };
            if stopped {
                continue;
            }
            match self.capture_target_size(target) {
                None => {
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        stop_session(session);
                    }
                }
                Some(new_size) if new_size != old_size => {
                    if let Some(session) = self.capture.sessions.get_mut(&id) {
                        session.buffer_size = new_size;
                        session.lifecycle.mark_dirty();
                        send_constraints(&session.resource, new_size, dmabuf.as_ref());
                    }
                }
                Some(_) => {}
            }
        }
    }

    fn buffer_matches_constraints(
        &self,
        buffer: &WlBuffer,
        expected: (u32, u32),
    ) -> Result<CaptureBufferKind, ()> {
        if let Ok(dmabuf) = get_dmabuf(buffer) {
            let size = dmabuf.size();
            let matches_size = u32::try_from(size.w).ok() == Some(expected.0)
                && u32::try_from(size.h).ok() == Some(expected.1);
            if !matches_size {
                return Err(());
            }
            let supported = self.active_renderer().is_some_and(|renderer| {
                <VulkanRenderer as Bind<Dmabuf>>::supported_formats(renderer)
                    .is_some_and(|formats| formats.contains(&dmabuf.format()))
            });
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

    /// Services every capture frame whose source is ready. Called from the DRM, headless and
    /// nested main loops right after each render tick.
    pub(crate) fn service_captures(&mut self) {
        if !self.capture.has_ready_work() {
            return;
        }
        self.refresh_capture_constraints();
        let ready: Vec<ReadyCapture> = self
            .capture
            .sessions
            .iter()
            .filter_map(|(&session_id, session)| {
                if !session.lifecycle.is_ready() || !session.resource.is_alive() {
                    return None;
                }
                let frame = session.frame.as_ref()?;
                if !frame.captured || frame.done || !frame.resource.is_alive() {
                    return None;
                }
                let buffer = frame.buffer.clone()?;
                Some(ReadyCapture {
                    session_id,
                    target: session.target,
                    paint_cursors: session.paint_cursors,
                    size: session.buffer_size,
                    buffer,
                })
            })
            .collect();
        for item in ready {
            let Ok(kind) = self.buffer_matches_constraints(&item.buffer, item.size) else {
                if let Some(session) = self.capture.sessions.get_mut(&item.session_id)
                    && let Some(frame) = &mut session.frame
                    && !frame.done
                {
                    frame.done = true;
                    frame.resource.failed(FailureReason::BufferConstraints);
                }
                continue;
            };
            let result = self.render_capture(
                item.target,
                item.paint_cursors,
                item.size,
                &item.buffer,
                kind,
            );
            let now = std::time::Duration::from(self.clock.now());
            if let Some(session) = self.capture.sessions.get_mut(&item.session_id)
                && let Some(frame) = &mut session.frame
                && !frame.done
            {
                frame.done = true;
                match result {
                    Ok(()) => {
                        session.lifecycle.mark_captured();
                        let secs = now.as_secs();
                        let sec_hi = u32::try_from(secs >> 32).unwrap_or(0);
                        let sec_lo = u32::try_from(secs & 0xffff_ffff).unwrap_or(0);
                        let nsec = now.subsec_nanos();
                        frame.resource.transform(wl_output::Transform::Normal);
                        frame.resource.damage(
                            0,
                            0,
                            i32::try_from(item.size.0).unwrap_or(i32::MAX),
                            i32::try_from(item.size.1).unwrap_or(i32::MAX),
                        );
                        frame.resource.presentation_time(sec_hi, sec_lo, nsec);
                        frame.resource.ready();
                    }
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            target = ?item.target,
                            "ext-image-copy-capture frame failed"
                        );
                        frame.resource.failed(FailureReason::Unknown);
                    }
                }
            }
        }
    }

    fn render_capture(
        &mut self,
        target: CaptureTarget,
        paint_cursors: bool,
        size: (u32, u32),
        buffer: &WlBuffer,
        kind: CaptureBufferKind,
    ) -> Result<()> {
        // Temporarily take the backend to obtain &mut VulkanRenderer without aliasing &mut State.
        if let Some(mut backend) = self.backend.take() {
            let result = self.render_capture_with(
                &mut backend.renderer,
                target,
                paint_cursors,
                size,
                buffer,
                kind,
            );
            self.backend = Some(backend);
            return result;
        }
        if let Some(mut headless) = self.headless.take() {
            let result = self.render_capture_with(
                &mut headless.renderer,
                target,
                paint_cursors,
                size,
                buffer,
                kind,
            );
            self.headless = Some(headless);
            return result;
        }
        if let Some(mut nested) = self.nested.take() {
            let result = self.render_capture_with(
                &mut nested.renderer,
                target,
                paint_cursors,
                size,
                buffer,
                kind,
            );
            self.nested = Some(nested);
            return result;
        }
        anyhow::bail!("no active renderer available for image capture")
    }

    fn render_capture_with(
        &mut self,
        renderer: &mut VulkanRenderer,
        target: CaptureTarget,
        paint_cursors: bool,
        size: (u32, u32),
        buffer: &WlBuffer,
        kind: CaptureBufferKind,
    ) -> Result<()> {
        let physical = Size::<i32, Physical>::from((
            i32::try_from(size.0).context("capture width overflow")?,
            i32::try_from(size.1).context("capture height overflow")?,
        ));
        let (elements, guards, clear) =
            self.capture_elements(renderer, target, paint_cursors, physical)?;
        let render_result = match kind {
            CaptureBufferKind::Dmabuf(mut dmabuf) => {
                render_into_dmabuf(renderer, &mut dmabuf, physical, &elements, clear)
            }
            CaptureBufferKind::Shm(format) => {
                let offscreen =
                    crate::scene::render_offscreen_clear(renderer, physical, &elements, clear)?;
                let pixels = renderer.readback(&offscreen)?;
                write_shm_pixels(buffer, format, size, &pixels)
            }
        };
        drop(guards);
        render_result
    }

    fn capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        target: CaptureTarget,
        paint_cursors: bool,
        physical: Size<i32, Physical>,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        match target {
            CaptureTarget::Output(output_id) => {
                self.output_capture_elements(renderer, output_id, paint_cursors, physical)
            }
            CaptureTarget::Toplevel(window_id) => {
                self.toplevel_capture_elements(renderer, window_id, paint_cursors)
            }
            CaptureTarget::Cursor(_) => self.cursor_capture_elements(renderer),
            CaptureTarget::Dead => anyhow::bail!("capture source is no longer available"),
        }
    }

    fn output_capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: OutputId,
        paint_cursors: bool,
        physical: Size<i32, Physical>,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let bounds = self
            .policy
            .output_bounds(output_id)
            .context("capture output has no bounds")?;
        let origin = (bounds.x(), bounds.y());
        if self.secure.is_active() {
            // Never expose the security prompt in a screencast; show the blurred desktop
            // backdrop alone without the prompt surface.
            let mut elements = Vec::new();
            if let Some(mut secure) = self.secure.scene() {
                elements.push(secure.backdrop(output_id, (physical.w, physical.h)));
            }
            return Ok((elements, Vec::new(), DESKTOP_CLEAR));
        }
        let caption_hover = self.caption_hover();
        let layer_blur: &crate::config::schema::LayerBlur = self
            .config
            .as_ref()
            .map_or(&*crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                &config.active().layer_blur
            });
        let mut scene = Scene {
            policy: &self.policy,
            animations: &self.animations,
            switcher: &mut self.switcher,
            recovery_prompt: self.recovery_prompt.as_mut(),
            confirm: self.confirm.as_mut(),
            title_font: self.title_font.as_ref(),
            caption_hover,
            layers: &self.layers,
            layer_blur,
            effects_suspended: false,
            preview: &mut self.preview,
            windows: &mut self.windows,
            x11_popups: &self.xwayland.popups,
            cursor: &self.cursor,
            cursor_theme: &mut self.cursor_theme,
            drag_icon: self.drag_icon.as_ref(),
            pointer_location: self.pointer_location,
            stylus: &mut self.stylus,
            overlay: None,
            secure: None,
            screenshot: None,
        };
        let mut backdrops = blur::Backdrops::default();
        let (desktop, _surfaces, guards) =
            scene.desktop_elements(renderer, output_id, origin, &mut backdrops, paint_cursors)?;
        let elements = backdrops.finish(
            desktop,
            blur::BackdropMode::FullDamage,
            Some(Rectangle::from_size(physical)),
        );
        Ok((elements, guards, DESKTOP_CLEAR))
    }

    fn toplevel_capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        window_id: WindowId,
        paint_cursors: bool,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let window = self
            .policy
            .window(window_id)
            .context("capture toplevel missing from policy")?;
        let rect = window.geometry();
        let focused = self.policy.focused() == Some(window_id);
        let caption_hover = self
            .caption_hover()
            .filter(|(id, _)| *id == window_id)
            .map(|(_, action)| action);
        let managed = self
            .windows
            .get_mut(&window_id)
            .context("capture toplevel missing")?;
        let snapshot = crate::scene::window_snapshot(
            renderer,
            managed,
            window,
            Some(rect),
            focused,
            caption_hover,
            false,
        );
        let mut elements = Vec::new();
        let mut guards = snapshot.buffers;
        if paint_cursors {
            let (cursor_elems, cursor_guards) = crate::scene::cursor_elements(
                renderer,
                &self.cursor,
                &mut self.cursor_theme,
                self.pointer_location,
                (rect.x(), rect.y()),
            )?;
            elements.extend(cursor_elems);
            guards.extend(cursor_guards);
        }
        let target_rect = Rect::new(0, 0, rect.width(), rect.height())
            .context("invalid toplevel capture bounds")?;
        for element in &snapshot.elements {
            elements.push(
                crate::animations::MotionElement::new(
                    std::rc::Rc::clone(element),
                    rect,
                    target_rect.into(),
                    (0, 0),
                )
                .into(),
            );
        }
        Ok((elements, guards, TRANSPARENT_CLEAR))
    }

    fn cursor_capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let (_, hotspot) = self.current_cursor_size_and_hotspot();
        // Place pointer at hotspot so cursor's top-left aligns with (0, 0).
        let location = Point::<f64, Logical>::from((f64::from(hotspot.0), f64::from(hotspot.1)));
        let (elements, guards) = crate::scene::cursor_elements(
            renderer,
            &self.cursor,
            &mut self.cursor_theme,
            location,
            (0, 0),
        )?;
        Ok((elements, guards, TRANSPARENT_CLEAR))
    }
}

enum CaptureBufferKind {
    Dmabuf(Dmabuf),
    Shm(wl_shm::Format),
}

fn render_into_dmabuf(
    renderer: &mut VulkanRenderer,
    dmabuf: &mut Dmabuf,
    size: Size<i32, Physical>,
    elements: &[SceneElement],
    clear: Color32F,
) -> Result<()> {
    let sync = {
        let mut framebuffer = renderer.bind(dmabuf)?;
        let mut tracker = OutputDamageTracker::new((size.w, size.h), 1.0, Transform::Normal);
        tracker
            .render_output(renderer, &mut framebuffer, 0, elements, clear)
            .map_err(|error| anyhow::anyhow!("render capture into DMA-BUF: {error:?}"))?
            .sync
    };
    renderer.wait(&sync)?;
    Ok(())
}

fn validate_shm_buffer(spec: BufferData, pool_len: usize, expected: (u32, u32)) -> bool {
    if !SHM_FORMATS.contains(&spec.format) {
        return false;
    }
    let (Ok(w), Ok(h), Ok(stride), Ok(offset)) = (
        u32::try_from(spec.width),
        u32::try_from(spec.height),
        usize::try_from(spec.stride),
        usize::try_from(spec.offset),
    ) else {
        return false;
    };
    if (w, h) != expected {
        return false;
    }
    let Some(row_bytes) = usize::try_from(w).ok().and_then(|w| w.checked_mul(4)) else {
        return false;
    };
    if stride < row_bytes {
        return false;
    }
    let Some(height_usize) = usize::try_from(h).ok() else {
        return false;
    };
    let Some(required) = height_usize
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|bytes| bytes.checked_add(row_bytes))
        .and_then(|bytes| bytes.checked_add(offset))
    else {
        return false;
    };
    required <= pool_len
}

/// Copies tightly packed BGRA `pixels` into `buffer`, converting channels as needed for `format`.
#[expect(
    unsafe_code,
    reason = "wl_shm pools expose raw pointers because clients can mutate shared memory concurrently"
)]
fn write_shm_pixels(
    buffer: &WlBuffer,
    format: wl_shm::Format,
    size: (u32, u32),
    bgra: &[u8],
) -> Result<()> {
    let width = usize::try_from(size.0).context("width")?;
    let height = usize::try_from(size.1).context("height")?;
    let row_bytes = width.checked_mul(4).context("row bytes overflow")?;
    let expected_len = row_bytes
        .checked_mul(height)
        .context("image bytes overflow")?;
    anyhow::ensure!(bgra.len() >= expected_len, "readback buffer too small");
    let mut row_scratch = vec![0u8; row_bytes];
    let copy_result = with_buffer_contents_mut(buffer, |ptr, pool_len, spec| -> Result<()> {
        anyhow::ensure!(
            validate_shm_buffer(spec, pool_len, size),
            "SHM buffer geometry no longer matches constraints"
        );
        let offset = usize::try_from(spec.offset).context("offset")?;
        let stride = usize::try_from(spec.stride).context("stride")?;
        for y in 0..height {
            let src_start = y * row_bytes;
            let src = &bgra[src_start..src_start + row_bytes];
            let dst_offset = offset + y * stride;
            let line = match format {
                wl_shm::Format::Argb8888 => src,
                wl_shm::Format::Xrgb8888 => {
                    for (dst, px) in row_scratch
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        *dst = [px[0], px[1], px[2], 255];
                    }
                    &row_scratch
                }
                wl_shm::Format::Abgr8888 => {
                    for (dst, px) in row_scratch
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        *dst = [px[2], px[1], px[0], px[3]];
                    }
                    &row_scratch
                }
                wl_shm::Format::Xbgr8888 => {
                    for (dst, px) in row_scratch
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        *dst = [px[2], px[1], px[0], 255];
                    }
                    &row_scratch
                }
                _ => anyhow::bail!("unsupported SHM format"),
            };
            let dst = ptr.wrapping_add(dst_offset);
            // SAFETY: `validate_shm_buffer` verified `dst_offset + row_bytes <= pool_len` inside
            // Smithay's SIGBUS-guarded `with_buffer_contents_mut` callback, `line` does not alias
            // the client SHM mapping, and we write via raw pointer without creating a Rust slice
            // over client-shared memory.
            unsafe {
                std::ptr::copy_nonoverlapping(line.as_ptr(), dst, row_bytes);
            }
        }
        Ok(())
    });
    match copy_result {
        Ok(inner) => inner,
        Err(error) => anyhow::bail!("access SHM buffer: {error:?}"),
    }
}

// --- Wayland protocol dispatch implementations ---

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_output_image_capture_source_manager_v1::Request::CreateSource {
            source,
            output,
        } = request
        {
            let target = Output::from_resource(&output)
                .and_then(|output| state.output_id_for_output(&output))
                .map_or(CaptureTarget::Dead, CaptureTarget::Output);
            data_init.init(source, SourceData(target));
        }
    }
}

impl GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_foreign_toplevel_image_capture_source_manager_v1::Request::CreateSource {
            source,
            toplevel_handle,
        } = request
        {
            let target = ForeignToplevelHandle::from_resource(&toplevel_handle)
                .filter(|handle| !handle.is_closed())
                .and_then(|handle| handle.user_data().get::<WindowId>().copied())
                .filter(|id| state.windows.contains_key(id))
                .map_or(CaptureTarget::Dead, CaptureTarget::Toplevel);
            data_init.init(source, SourceData(target));
        }
    }
}

impl Dispatch<ExtImageCaptureSourceV1, SourceData> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ExtImageCaptureSourceV1,
        _request: ext_image_capture_source_v1::Request,
        _data: &SourceData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_image_copy_capture_manager_v1::Request::CreateSession {
                session,
                source,
                options,
            } => {
                let paint_cursors = match options {
                    WEnum::Value(opts)
                        if (opts.bits() & !CaptureOptions::PaintCursors.bits()) == 0 =>
                    {
                        opts.contains(CaptureOptions::PaintCursors)
                    }
                    _ => {
                        data_init.init(session, SessionData(SessionId(0)));
                        manager.post_error(
                            ext_image_copy_capture_manager_v1::Error::InvalidOption,
                            "invalid capture session option bits",
                        );
                        return;
                    }
                };
                let target = source
                    .data::<SourceData>()
                    .map_or(CaptureTarget::Dead, |data| data.0);
                let target_size = state.capture_target_size(target);
                if state.capture.sessions.len() >= MAX_SESSIONS || target_size.is_none() {
                    let resource = data_init.init(session, SessionData(SessionId(0)));
                    resource.stopped();
                    return;
                }
                let size = target_size.expect("checked Some");
                let id = SessionId(state.capture.alloc_id());
                let resource = data_init.init(session, SessionData(id));
                let dmabuf = state.active_renderer().and_then(dmabuf_constraints_for);
                send_constraints(&resource, size, dmabuf.as_ref());
                state.capture.sessions.insert(
                    id,
                    CaptureSession {
                        resource,
                        target,
                        paint_cursors,
                        lifecycle: SessionLifecycle::Active {
                            first_frame_sent: false,
                            dirty: true,
                        },
                        buffer_size: size,
                        frame: None,
                    },
                );
            }
            ext_image_copy_capture_manager_v1::Request::CreatePointerCursorSession {
                session,
                source,
                pointer: _,
            } => {
                let target = source
                    .data::<SourceData>()
                    .map_or(CaptureTarget::Dead, |data| data.0);
                let alive = state.capture_target_size(target).is_some();
                if state.capture.cursor_sessions.len() >= MAX_SESSIONS || !alive {
                    data_init.init(session, CursorSessionData(CursorSessionId(0)));
                    return;
                }
                let id = CursorSessionId(state.capture.alloc_id());
                let resource = data_init.init(session, CursorSessionData(id));
                state.capture.cursor_sessions.insert(
                    id,
                    CursorSession {
                        resource,
                        target,
                        capture_session: None,
                        stopped: false,
                        entered: false,
                        position: None,
                        hotspot: None,
                    },
                );
                state.sync_capture_cursors(false);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        cursor_resource: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        data: &CursorSessionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_image_copy_capture_cursor_session_v1::Request::GetCaptureSession { session } =
            request
        {
            let Some(cursor) = state.capture.cursor_sessions.get(&data.0) else {
                let resource = data_init.init(session, SessionData(SessionId(0)));
                resource.stopped();
                return;
            };
            if cursor.capture_session.is_some() {
                data_init.init(session, SessionData(SessionId(0)));
                cursor_resource.post_error(
                    ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                    "get_capture_session already called on this cursor session",
                );
                return;
            }
            if cursor.stopped || state.capture.sessions.len() >= MAX_SESSIONS {
                let resource = data_init.init(session, SessionData(SessionId(0)));
                resource.stopped();
                return;
            }
            let size = state.current_cursor_size_and_hotspot().0;
            let session_id = SessionId(state.capture.alloc_id());
            let resource = data_init.init(session, SessionData(session_id));
            let dmabuf = state.active_renderer().and_then(dmabuf_constraints_for);
            send_constraints(&resource, size, dmabuf.as_ref());
            if let Some(cursor) = state.capture.cursor_sessions.get_mut(&data.0) {
                cursor.capture_session = Some(session_id);
            }
            state.capture.sessions.insert(
                session_id,
                CaptureSession {
                    resource,
                    target: CaptureTarget::Cursor(data.0),
                    paint_cursors: false,
                    lifecycle: SessionLifecycle::Active {
                        first_frame_sent: false,
                        dirty: true,
                    },
                    buffer_size: size,
                    frame: None,
                },
            );
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureCursorSessionV1,
        data: &CursorSessionData,
    ) {
        if let Some(cursor) = state.capture.cursor_sessions.remove(&data.0)
            && let Some(session_id) = cursor.capture_session
            && let Some(session) = state.capture.sessions.get_mut(&session_id)
        {
            stop_session(session);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, SessionData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        session_resource: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        data: &SessionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_image_copy_capture_session_v1::Request::CreateFrame { frame } = request {
            let Some(session) = state.capture.sessions.get(&data.0) else {
                // Inert / already-stopped session: create an inert frame that will fail on capture.
                data_init.init(
                    frame,
                    FrameData {
                        session: SessionId(0),
                        frame_id: 0,
                    },
                );
                return;
            };
            if session.frame.is_some() {
                data_init.init(
                    frame,
                    FrameData {
                        session: SessionId(0),
                        frame_id: 0,
                    },
                );
                session_resource.post_error(
                    ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                    "previous frame object must be destroyed before creating another",
                );
                return;
            }
            let frame_id = state.capture.alloc_id();
            let resource = data_init.init(
                frame,
                FrameData {
                    session: data.0,
                    frame_id,
                },
            );
            if let Some(session) = state.capture.sessions.get_mut(&data.0) {
                session.frame = Some(PendingFrame {
                    id: frame_id,
                    resource,
                    buffer: None,
                    damage: Vec::new(),
                    captured: false,
                    done: false,
                });
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureSessionV1,
        data: &SessionData,
    ) {
        if let Some(mut session) = state.capture.sessions.remove(&data.0)
            && let Some(frame) = &mut session.frame
            && frame.captured
            && !frame.done
        {
            frame.done = true;
            frame.resource.failed(FailureReason::Stopped);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        frame_resource: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        data: &FrameData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, ext_image_copy_capture_frame_v1::Request::Destroy) {
            return;
        }
        let Some(session) = state.capture.sessions.get_mut(&data.session) else {
            if matches!(request, ext_image_copy_capture_frame_v1::Request::Capture) {
                frame_resource.failed(FailureReason::Stopped);
            }
            return;
        };
        let Some(frame) = session
            .frame
            .as_mut()
            .filter(|frame| frame.id == data.frame_id)
        else {
            return;
        };
        match request {
            ext_image_copy_capture_frame_v1::Request::AttachBuffer { buffer } => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "cannot attach buffer after capture",
                    );
                    return;
                }
                frame.buffer = Some(buffer);
            }
            ext_image_copy_capture_frame_v1::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "cannot damage buffer after capture",
                    );
                    return;
                }
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                        "damage coordinates must be non-negative with positive size",
                    );
                    return;
                }
                if frame.damage.len() < MAX_DAMAGE_RECTS {
                    frame
                        .damage
                        .push(Rectangle::new((x, y).into(), (width, height).into()));
                }
            }
            ext_image_copy_capture_frame_v1::Request::Capture => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "capture already sent for this frame",
                    );
                    return;
                }
                if frame.buffer.is_none() {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::NoBuffer,
                        "capture sent without attach_buffer",
                    );
                    return;
                }
                frame.captured = true;
                if session.lifecycle.is_stopped() {
                    frame.done = true;
                    frame_resource.failed(FailureReason::Stopped);
                    return;
                }
                let buffer = frame.buffer.clone().expect("checked Some");
                let size = session.buffer_size;
                let ready_now = session.lifecycle.is_ready();
                if state.buffer_matches_constraints(&buffer, size).is_err() {
                    if let Some(session) = state.capture.sessions.get_mut(&data.session)
                        && let Some(frame) = &mut session.frame
                        && frame.id == data.frame_id
                    {
                        frame.done = true;
                        frame.resource.failed(FailureReason::BufferConstraints);
                    }
                    return;
                }
                if ready_now {
                    // Wake nested backend immediately; DRM and headless check `has_ready_work`.
                    if let Some(nested) = &mut state.nested {
                        nested.window.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureFrameV1,
        data: &FrameData,
    ) {
        if let Some(session) = state.capture.sessions.get_mut(&data.session)
            && session
                .frame
                .as_ref()
                .is_some_and(|frame| frame.id == data.frame_id)
        {
            session.frame = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_buffer_validation_rejects_overflows_and_mismatches() {
        let valid = BufferData {
            offset: 0,
            width: 100,
            height: 50,
            stride: 400,
            format: wl_shm::Format::Argb8888,
        };
        assert!(validate_shm_buffer(valid, 100 * 50 * 4, (100, 50)));
        assert!(validate_shm_buffer(
            BufferData {
                format: wl_shm::Format::Xbgr8888,
                stride: 512,
                offset: 64,
                ..valid
            },
            64 + 49 * 512 + 400,
            (100, 50),
        ));
        // Pool too small by one byte.
        assert!(!validate_shm_buffer(valid, 100 * 50 * 4 - 1, (100, 50)));
        // Dimension mismatch.
        assert!(!validate_shm_buffer(valid, 100 * 50 * 4, (101, 50)));
        // Stride too narrow.
        assert!(!validate_shm_buffer(
            BufferData {
                stride: 396,
                ..valid
            },
            100 * 50 * 4,
            (100, 50),
        ));
        // Negative offset / unsupported format.
        assert!(!validate_shm_buffer(
            BufferData {
                offset: -4,
                ..valid
            },
            100 * 50 * 4,
            (100, 50),
        ));
        assert!(!validate_shm_buffer(
            BufferData {
                format: wl_shm::Format::Rgb565,
                ..valid
            },
            100 * 50 * 4,
            (100, 50),
        ));
    }

    #[test]
    fn session_lifecycle_tracks_first_frame_and_dirty_state() {
        let mut lifecycle = SessionLifecycle::Active {
            first_frame_sent: false,
            dirty: false,
        };
        assert!(lifecycle.is_ready(), "first frame captures even when clean");
        lifecycle.mark_captured();
        assert!(!lifecycle.is_ready(), "subsequent frame waits for damage");
        lifecycle.mark_dirty();
        assert!(lifecycle.is_ready(), "damage wakes the next capture");
        lifecycle = SessionLifecycle::Stopped;
        assert!(lifecycle.is_stopped());
        assert!(!lifecycle.is_ready());
    }
}
