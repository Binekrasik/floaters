//! What a capture of an output, a window or the cursor draws.
use super::{
    handles::{CaptureTarget, SessionId},
    session::{CURSOR_META_FLUSH_INTERVAL, Crop},
};
use crate::{
    outputs::layout::ScenePlacement,
    scene::{Scene, SceneElement, SurfaceBuffer, blur},
    state::State,
};
use anyhow::{Context as _, Result};
use floaters_core::{OutputId, Rect, WindowId};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::Color32F,
    input::pointer::CursorImageStatus,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Size},
};
use std::time::Duration;

/// Background color matching the compositor's desktop clear color.
pub(super) const DESKTOP_CLEAR: Color32F = Color32F::new(0.035, 0.045, 0.065, 1.0);
/// What output and toplevel captures show while the session is locked.
const LOCKED_CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);
/// Transparent clear color for isolated toplevel and cursor captures.
const TRANSPARENT_CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 0.0);

impl State {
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

    pub(super) fn output_effects_suspended(&self, output_id: OutputId) -> bool {
        self.backend.as_ref().is_some_and(|backend| {
            backend
                .outputs
                .iter()
                .find(|output| output.id == output_id)
                .is_some_and(|output| output.effects.suspended())
        })
    }

    pub(super) fn cursor_overlaps_output(&self, output_id: OutputId) -> bool {
        if matches!(self.cursor, CursorImageStatus::Hidden) {
            return false;
        }
        let Some(bounds) = self.policy.output_bounds(output_id) else {
            return false;
        };
        let pointer = self.pointer_location.to_i32_round::<i32>();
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
        let output_rect: Rectangle<i32, Logical> = Rectangle::new(
            (bounds.x(), bounds.y()).into(),
            (
                i32::try_from(bounds.width()).unwrap_or(i32::MAX),
                i32::try_from(bounds.height()).unwrap_or(i32::MAX),
            )
                .into(),
        );
        output_rect.overlaps(cursor_rect)
    }

    pub(super) fn current_cursor_size_and_hotspot(&self) -> ((u32, u32), (i32, i32)) {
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

    /// Marks cursor capture sessions dirty after pointer motion or cursor image changes.
    ///
    /// Pure pointer motion (`!image_changed`) only sets a coalescing flag so 2000-8000 Hz mouse
    /// input performs zero allocations and zero Wayland writes; [`Self::flush_capture_cursor_meta`]
    /// flushes updates at most every [`CURSOR_META_FLUSH_INTERVAL`].
    pub(crate) fn sync_capture_cursors(&mut self, image_changed: bool) {
        self.capture.mark_cursor_dirty(image_changed);
        if self.capture.cursor_sessions.is_empty() {
            return;
        }
        self.capture.cursor_meta_dirty = true;
        if image_changed {
            let now = Duration::from_micros(self.clock.now().as_micros());
            self.flush_capture_cursor_meta(now, true);
            self.refresh_capture_constraints();
        }
    }

    pub(super) fn flush_capture_cursor_meta(&mut self, now: Duration, force: bool) -> bool {
        if (!self.capture.cursor_meta_dirty && !force) || self.capture.cursor_sessions.is_empty() {
            return false;
        }
        if !force
            && self
                .capture
                .last_cursor_meta_flush
                .is_some_and(|last| now.saturating_sub(last) < CURSOR_META_FLUSH_INTERVAL)
        {
            return false;
        }
        self.capture.cursor_meta_dirty = false;
        self.capture.last_cursor_meta_flush = Some(now);
        let pointer = self.pointer_location.to_i32_round::<i32>();
        // A locked session doesn't tell captures where the pointer is.
        let cursor_visible = !self.is_locked() && !matches!(self.cursor, CursorImageStatus::Hidden);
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
        let policy = &self.policy;
        let windows = &self.windows;
        for cursor in self.capture.cursor_sessions.values_mut() {
            if cursor.stopped {
                continue;
            }
            let bounds = match cursor.target {
                CaptureTarget::Output(id) => policy.output_bounds(id),
                CaptureTarget::Toplevel(id) => windows
                    .contains_key(&id)
                    .then(|| policy.window(id).map(floaters_core::Window::geometry))
                    .flatten(),
                CaptureTarget::Cursor(_) | CaptureTarget::Dead => None,
            };
            let Some(bounds) = bounds else {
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
        true
    }

    pub(super) fn session_crop(&self, session_id: SessionId) -> Option<Crop> {
        self.capture.sessions.get(&session_id)?.crop
    }

    /// How a capture of the output `id` maps the scene: at the output's scale, with the
    /// desktop area's corner at the frame's corner.
    pub(super) fn output_capture_placement(&self, id: OutputId) -> Option<ScenePlacement> {
        let bounds = self.policy.output_bounds(id)?;
        Some(ScenePlacement {
            origin: (bounds.x(), bounds.y()),
            scale: self.output_scale(id),
            offset: (0, 0),
        })
    }

    pub(super) fn capture_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        session_id: SessionId,
        target: CaptureTarget,
        paint_cursors: bool,
        effects_suspended: bool,
        physical: Size<i32, Physical>,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        if self.is_locked() {
            // Neither the desktop nor the lock screen leaves a locked session. Captures go on
            // with a blank picture and show real frames again once the session is unlocked.
            let blank = match target {
                CaptureTarget::Cursor(_) => TRANSPARENT_CLEAR,
                CaptureTarget::Output(_) | CaptureTarget::Toplevel(_) => LOCKED_CLEAR,
                CaptureTarget::Dead => anyhow::bail!("capture source is no longer available"),
            };
            return Ok((Vec::new(), Vec::new(), blank));
        }
        match target {
            CaptureTarget::Output(output_id) => self.output_capture_elements(
                renderer,
                session_id,
                output_id,
                paint_cursors,
                effects_suspended,
                physical,
            ),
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
        session_id: SessionId,
        output_id: OutputId,
        paint_cursors: bool,
        effects_suspended: bool,
        physical: Size<i32, Physical>,
    ) -> Result<(Vec<SceneElement>, Vec<SurfaceBuffer>, Color32F)> {
        let bounds = self
            .policy
            .output_bounds(output_id)
            .context("capture output has no bounds")?;
        let mut placement = self
            .output_capture_placement(output_id)
            .context("capture output has no bounds")?;
        if let Some(crop) = self.session_crop(session_id) {
            placement.offset = (-crop.region.loc.x, -crop.region.loc.y);
        }
        if self.secure.is_active() {
            // Never expose the security prompt in a screencast; show the blurred desktop
            // backdrop alone without the prompt surface.
            let mut elements = Vec::new();
            if let Some(mut secure) = self.secure.scene() {
                elements.push(secure.backdrop(
                    output_id,
                    (
                        i32::try_from(bounds.width()).unwrap_or(i32::MAX),
                        i32::try_from(bounds.height()).unwrap_or(i32::MAX),
                    ),
                ));
            }
            return Ok((
                crate::scene::scaled::wrap(elements, placement),
                Vec::new(),
                DESKTOP_CLEAR,
            ));
        }
        let caption_hover = self.caption_hover();
        let layer_blur: &crate::config::schema::LayerBlur = self
            .config
            .as_ref()
            .map_or(&*crate::config::schema::DEFAULT_LAYER_BLUR, |config| {
                &config.active().layer_blur
            });
        let mut backdrops = self
            .capture
            .sessions
            .get_mut(&session_id)
            .map(|session| std::mem::take(&mut session.cache.backdrops))
            .unwrap_or_default();
        let mut scene = Scene {
            policy: &self.policy,
            animations: &self.animations,
            switcher: &mut self.switcher,
            overview: &mut self.overview,
            recovery_prompt: self.recovery_prompt.as_mut(),
            confirm: self.confirm.as_mut(),
            title_font: self.title_font.as_ref(),
            caption_hover,
            layers: &self.layers,
            layer_blur,
            effects_suspended,
            preview: &mut self.preview,
            windows: &mut self.windows,
            has_popups: !self.tracked_popups.is_empty(),
            x11_popups: &self.xwayland.popups,
            cursor: &self.cursor,
            cursor_theme: &mut self.cursor_theme,
            drag_icon: self.drag_icon.as_ref(),
            pointer_location: self.pointer_location,
            stylus: &mut self.stylus,
            overlay: None,
            lock: None,
            secure: None,
            screenshot: None,
        };
        backdrops.place(placement);
        let result = scene.desktop_elements(
            renderer,
            output_id,
            placement,
            &mut backdrops,
            paint_cursors,
        );
        let elements_result = result.map(|(desktop, _surfaces, guards)| {
            let desktop = crate::scene::scaled::wrap(desktop, placement);
            let elements = backdrops.finish(
                desktop,
                blur::BackdropMode::FullDamage,
                Some(Rectangle::from_size(physical)),
            );
            (elements, guards, DESKTOP_CLEAR)
        });
        if let Some(session) = self.capture.sessions.get_mut(&session_id) {
            session.cache.backdrops = backdrops;
        }
        elements_result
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
                crate::outputs::layout::ScenePlacement::unscaled((rect.x(), rect.y())),
            )?;
            elements.extend(cursor_elems);
            guards.extend(cursor_guards);
        }
        let target_rect = Rect::new(0, 0, rect.width(), rect.height())
            .context("invalid toplevel capture bounds")?;
        for element in &snapshot.elements {
            elements.push(
                crate::animation::MotionElement::new(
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
            crate::outputs::layout::ScenePlacement::unscaled((0, 0)),
        )?;
        Ok((elements, guards, TRANSPARENT_CLEAR))
    }
}
