//! Painting dirty surfaces and presenting them.
use super::{
    InputRegionUpdate, PaintOutput, RuntimeState, SessionNameUpdate, SurfaceId,
    gpu::Presented,
    surface,
    surface::{AppliedScale, Scale, Surface},
};
use floaters_ui::shm;
use smithay_client_toolkit::{
    compositor::{CompositorState, Region as WlRegion},
    shell::WaylandSurface,
    shm::Shm,
};
use std::time::{Duration, Instant};
use thornyui::{Rect, Rgba, Scene};
use wayland_client::protocol::wl_surface::WlSurface;

impl RuntimeState {
    pub(super) fn draw_dirty(&mut self) {
        let ids: Vec<SurfaceId> = self
            .inner
            .surfaces
            .iter()
            .filter(|(_, surface)| surface.wants_draw())
            .map(|(&id, _)| id)
            .collect();
        if ids.is_empty() {
            let _ = self.connection.flush();
            return;
        }
        let mut device_lost = false;
        let mut any_presented = false;
        for id in ids {
            match self.draw_surface(id) {
                DrawOutcome::Presented => any_presented = true,
                DrawOutcome::Lost => device_lost = true,
                DrawOutcome::Skipped => {}
            }
        }
        if device_lost {
            for surface in self.inner.surfaces.values_mut() {
                surface.target = None;
                surface.frames.presented = None;
                surface.frame_pending = false;
                surface.anim_retry = None;
                surface.dirty = true;
            }
            self.gpu.reset();
        }
        if any_presented {
            self.inner.text.end_frame();
        }
        let _ = self.connection.flush();
    }

    fn draw_surface(&mut self, id: SurfaceId) -> DrawOutcome {
        let Some((logical, physical, scale)) = self
            .inner
            .surfaces
            .get(&id)
            .and_then(|s| Some((s.size?, s.physical_size()?, s.scale)))
        else {
            return DrawOutcome::Skipped;
        };
        let scale_factor = scale.factor();
        let mut scene = {
            let Some(surface) = self.inner.surfaces.get_mut(&id) else {
                return DrawOutcome::Skipped;
            };
            if (surface.frames.spare.scale() - scale_factor).abs() > f32::EPSILON {
                surface.frames.spare = Scene::new(scale_factor);
            } else {
                surface.frames.spare.clear();
            }
            std::mem::take(&mut surface.frames.spare)
        };

        let output = self.shell.paint_surface(
            id,
            logical,
            scale_factor,
            &mut scene,
            &mut self.inner.text,
            &mut self.inner.glyphs,
        );

        let Some(surface) = self.inner.surfaces.get_mut(&id) else {
            return DrawOutcome::Skipped;
        };
        let session_name_changed = match output.session_name {
            SessionNameUpdate::Keep => false,
            SessionNameUpdate::Set(name) => {
                surface.last_session_name != surface::LastSessionName::Set(name)
            }
            SessionNameUpdate::Clear => {
                surface.last_session_name != surface::LastSessionName::Cleared
            }
        };
        apply_paint_metadata(
            &self.inner.globals.compositor,
            surface,
            &output,
            session_name_changed,
        );
        if let Some(a11y_tree) = output.a11y
            && let Some(a11y) = &mut surface.a11y
        {
            a11y.update(a11y_tree);
        }
        surface.animating = output.animating;
        surface.anim_retry = output.repaint_at.filter(|_| !output.animating);

        let unchanged = !surface.respond
            && !session_name_changed
            && surface.frames.presented == Some((output.clear, physical))
            && surface.frames.scene == scene;
        if unchanged {
            surface.frames.spare = scene;
            surface.dirty = false;
            if output.animating {
                surface.anim_retry = Some(Instant::now() + Duration::from_millis(8));
            }
            return DrawOutcome::Skipped;
        }

        apply_scale(surface, logical, scale);
        if output.animating && !surface.frame_pending {
            let wl_surface = surface.wl_surface();
            wl_surface.frame(&self.inner.qh, wl_surface.clone());
            let _ = self.connection.flush();
        }
        let outcome = self.present_surface(id, physical, scene, output.clear);
        if matches!(outcome, DrawOutcome::Presented)
            && output.animating
            && let Some(surface) = self.inner.surfaces.get_mut(&id)
        {
            surface.frame_pending = true;
        }
        outcome
    }

    fn present_surface(
        &mut self,
        id: SurfaceId,
        physical: (u32, u32),
        scene: Scene,
        clear: Rgba,
    ) -> DrawOutcome {
        let Some(surface) = self.inner.surfaces.get_mut(&id) else {
            return DrawOutcome::Skipped;
        };
        let presented = if self.gpu.is_unusable() {
            Presented::No
        } else {
            if surface.target.is_none() {
                match self.gpu.create_target(surface.wl_surface(), physical) {
                    Ok(target) => surface.target = Some(target),
                    Err(error) => {
                        eprintln!("floaters-shell: GPU unavailable ({error}); using CPU");
                        self.gpu.give_up();
                    }
                }
            }
            if let Some(target) = &mut surface.target {
                self.gpu.resize(target, physical);
                self.gpu.present(target, &scene, clear)
            } else {
                Presented::No
            }
        };

        match presented {
            Presented::Yes => {
                finish_presented(surface, scene, clear, physical);
                DrawOutcome::Presented
            }
            Presented::Retry => {
                surface.frames.spare = scene;
                surface.dirty = true;
                DrawOutcome::Skipped
            }
            Presented::Lost => {
                surface.frames.spare = scene;
                surface.dirty = true;
                DrawOutcome::Lost
            }
            Presented::No => {
                if self.gpu.is_unusable()
                    && draw_software(surface, &self.inner.globals.shm, physical, &scene, clear)
                {
                    finish_presented(surface, scene, clear, physical);
                    DrawOutcome::Presented
                } else {
                    surface.frames.spare = scene;
                    if !self.gpu.is_unusable() {
                        surface.dirty = false;
                    }
                    DrawOutcome::Skipped
                }
            }
        }
    }
}

/// Draws `scene` with the CPU and commits it. Returns whether a frame went out.
fn draw_software(
    surface: &mut Surface,
    shm: &Shm,
    physical: (u32, u32),
    scene: &Scene,
    clear: Rgba,
) -> bool {
    let wl_surface = surface.layer.wl_surface();
    match surface
        .software
        .attach(shm, wl_surface, physical, scene, clear)
    {
        Ok(()) => {
            wl_surface.commit();
            true
        }
        Err(shm::Error::Busy) => false,
        Err(error) => {
            eprintln!("floaters-shell: draw with the CPU: {error}");
            false
        }
    }
}

#[derive(Clone, Copy)]
enum DrawOutcome {
    Presented,
    Lost,
    Skipped,
}

fn finish_presented(surface: &mut Surface, scene: Scene, clear: Rgba, physical: (u32, u32)) {
    let previous = std::mem::replace(&mut surface.frames.scene, scene);
    surface.frames.spare = previous;
    surface.frames.presented = Some((clear, physical));
    surface.dirty = false;
    surface.respond = false;
}

fn apply_paint_metadata(
    compositor: &CompositorState,
    surface: &mut Surface,
    output: &PaintOutput,
    session_name_changed: bool,
) {
    if let InputRegionUpdate::Set(new_region) = &output.input_region
        && &surface.input_region != new_region
    {
        surface.input_region.clone_from(new_region);
        surface.input_region_applied = false;
    }
    if !surface.input_region_applied {
        apply_input_region(
            compositor,
            surface.wl_surface(),
            surface.input_region.as_deref(),
        );
        surface.input_region_applied = true;
    }
    if let Some(effects) = &mut surface.effects {
        if let Some(blur) = output.blur {
            effects.apply(blur, output.reduced_motion);
        }
        if let Some(previews) = &output.previews {
            effects.set_previews(previews);
        }
    }
    if session_name_changed && let Some(session_name) = &surface.session_name {
        match output.session_name {
            SessionNameUpdate::Keep => {}
            SessionNameUpdate::Set(name) => {
                session_name.set(name);
                surface.last_session_name = surface::LastSessionName::Set(name);
            }
            SessionNameUpdate::Clear => {
                session_name.clear();
                surface.last_session_name = surface::LastSessionName::Cleared;
            }
        }
    }
}

fn apply_scale(surface: &mut Surface, logical: (u32, u32), scale: Scale) {
    let wanted = match scale {
        Scale::Integer(factor) => AppliedScale {
            buffer_scale: factor.max(1),
            destination: None,
        },
        Scale::Fractional(_) if surface.viewport.is_some() => AppliedScale {
            buffer_scale: 1,
            destination: Some(logical),
        },
        Scale::Fractional(value) => AppliedScale {
            buffer_scale: i32::try_from(value.div_ceil(120)).unwrap_or(1).max(1),
            destination: None,
        },
    };
    if surface.applied_scale == wanted {
        return;
    }
    if surface.applied_scale.buffer_scale != wanted.buffer_scale {
        surface.wl_surface().set_buffer_scale(wanted.buffer_scale);
    }
    if let Some(viewport) = &surface.viewport
        && surface.applied_scale.destination != wanted.destination
    {
        match wanted.destination {
            Some((width, height)) => {
                if let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) {
                    viewport.set_destination(w, h);
                }
            }
            None => viewport.set_destination(-1, -1),
        }
    }
    surface.applied_scale = wanted;
}

pub(super) fn apply_input_region(
    compositor: &CompositorState,
    wl_surface: &WlSurface,
    region: Option<&[Rect]>,
) {
    match region {
        None => wl_surface.set_input_region(None),
        Some(rects) => match WlRegion::new(compositor) {
            Ok(wl_region) => {
                for rect in rects {
                    if let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                        i32::try_from(rect.x),
                        i32::try_from(rect.y),
                        i32::try_from(rect.width),
                        i32::try_from(rect.height),
                    ) {
                        wl_region.add(x, y, w, h);
                    }
                }
                wl_surface.set_input_region(Some(wl_region.wl_region()));
            }
            Err(error) => eprintln!("floaters-shell: create input region: {error}"),
        },
    }
}
