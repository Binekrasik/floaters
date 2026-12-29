//! The front-to-back element list of one output.
use super::{
    SurfaceBuffer, blur,
    elements::{
        blur_region, cursor_elements, render_offscreen, retain_buffers, surface_elements,
        transitioned_surface_elements, window_snapshot,
    },
    geometry::{window_content_viewport, window_geometry_origin},
    scaled,
    stage::Stage,
};
use crate::{outputs::layout::ScenePlacement, scene::SceneElement, state::ManagedWindow};
use anyhow::{Context, Result};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::element::{
        Element as _, Kind,
        solid::{SolidColorBuffer, SolidColorRenderElement},
        texture::TextureBuffer,
    },
    desktop::{
        PopupManager,
        utils::{surface_primary_scanout_output, with_surfaces_surface_tree},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle, Scale},
};

/// Adds a covered surface tree to `surfaces` if an output still counts as showing part of it, so
/// that it learns otherwise. Once it did, it costs the frames above it nothing.
fn push_if_shown(root: &WlSurface, surfaces: &mut Vec<WlSurface>) {
    let mut shown = false;
    with_surfaces_surface_tree(root, |surface, states| {
        shown |= surface_primary_scanout_output(surface, states).is_some();
    });
    if shown {
        surfaces.push(root.clone());
    }
}

/// Whether nothing behind `element` shows within `area`.
pub(super) fn hides_everything_in(
    element: &SceneElement,
    area: Rectangle<i32, smithay::utils::Physical>,
) -> bool {
    let scale = Scale::from(1.0);
    let location = element.geometry(scale).loc;
    element
        .opaque_regions(scale)
        .iter()
        .any(|region| Rectangle::new(region.loc + location, region.size).contains_rect(area))
}

/// What the windows of an output added to its scene.
#[derive(Default)]
struct Windows {
    /// Whether an opaque fullscreen window covers the output.
    covered: bool,
    /// How many of the first elements belong to the window that is carried in the overview.
    carried: usize,
}

pub(crate) struct Scene<'a> {
    pub(crate) policy: &'a floaters_core::WindowManager,
    pub(crate) animations: &'a crate::animation::Animations,
    pub(crate) switcher: &'a mut crate::overlays::switcher::WindowSwitcher,
    pub(crate) overview: &'a mut crate::overlays::overview::Overview,
    pub(crate) recovery_prompt: Option<&'a mut crate::overlays::prompt::Prompt>,
    /// The display confirmation card, drawn above everything on every output.
    pub(crate) confirm: Option<&'a mut crate::overlays::confirm::Card>,
    pub(crate) caption_hover: Option<(floaters_core::WindowId, crate::input::actions::Action)>,
    pub(crate) layers: &'a [crate::protocols::layers::Layer],
    pub(crate) layer_blur: &'a crate::config::schema::LayerBlur,
    /// Whether the output suspends window shadows. Its backdrops learn about suspended live
    /// blur from [`blur::Backdrops::begin`].
    pub(crate) effects_suspended: bool,
    pub(crate) preview: &'a mut crate::overlays::preview::Previews,
    pub(crate) windows: &'a mut std::collections::HashMap<floaters_core::WindowId, ManagedWindow>,
    pub(crate) has_popups: bool,
    pub(crate) x11_popups: &'a [crate::xwayland::X11Popup],
    pub(crate) cursor: &'a smithay::input::pointer::CursorImageStatus,
    pub(crate) cursor_theme: &'a mut crate::cursor::ThemedCursor,
    pub(crate) drag_icon: Option<&'a crate::cursor::DragIcon>,
    pub(crate) pointer_location: Point<f64, Logical>,
    pub(crate) stylus: &'a mut crate::input::stylus::StylusState,
    /// The performance overlay, on the primary output while `--perf-overlay` is set.
    pub(crate) overlay: Option<SceneElement>,
    /// The locked session, which replaces everything else, secure mode included.
    pub(crate) lock: Option<crate::session::lock::LockScene<'a>>,
    /// Secure mode, which replaces everything above with the prompt alone.
    pub(crate) secure: Option<crate::session::secure::SecureScene<'a>>,
    /// A screenshot selection, which replaces the desktop with its frozen picture.
    pub(crate) screenshot: Option<&'a mut crate::overlays::screenshot::Screenshot>,
}
impl Scene<'_> {
    /// Front-to-back elements of `output_id`, with backdrop damage and occlusion applied
    /// through the output's `backdrops`.
    pub(crate) fn elements(
        mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        backdrops.place(placement);
        if let Some(lock) = self.lock.take() {
            return self.lock_elements(renderer, output_id, placement, backdrops, lock);
        }
        if let Some(mut secure) = self.secure.take() {
            if secure.needs_backdrop(output_id) {
                let snapshot = self.secure_snapshot(renderer, output_id, placement);
                secure.set_snapshot(output_id, snapshot);
            }
            return self.secure_elements(renderer, output_id, placement, backdrops, secure);
        }
        if let Some(shot) = self.screenshot.take() {
            return self.screenshot_elements(renderer, output_id, placement, backdrops, shot);
        }
        let (elements, surfaces, guards) =
            self.desktop_elements(renderer, output_id, placement, backdrops, true)?;
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// The scene-local rectangle of `output_id`: its logical size at the origin.
    fn output_local(
        &self,
        output_id: floaters_core::OutputId,
    ) -> Option<Rectangle<i32, smithay::utils::Physical>> {
        self.policy.output_bounds(output_id).and_then(|bounds| {
            Some(Rectangle::from_size(
                (
                    i32::try_from(bounds.width()).ok()?,
                    i32::try_from(bounds.height()).ok()?,
                )
                    .into(),
            ))
        })
    }

    /// The desktop area of `output_id` in the physical pixels of a frame drawn with `placement`.
    fn output_rect(
        &self,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
    ) -> Option<Rectangle<i32, smithay::utils::Physical>> {
        let local = self.output_local(output_id)?;
        Some(if placement.is_identity() {
            local
        } else {
            placement.rect(local)
        })
    }

    /// The screenshot overlay of `output_id` above its frozen picture, freezing it first when this
    /// is the output's first frame since the shortcut.
    fn screenshot_elements(
        mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        shot: &mut crate::overlays::screenshot::Screenshot,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        if shot.needs_frame(output_id) {
            let frozen = self.screenshot_freeze(renderer, output_id, placement);
            shot.freeze(output_id, frozen);
        }
        let bounds = self
            .policy
            .output_bounds(output_id)
            .context("the output has no bounds")?;
        let (mut elements, mut surfaces, mut guards) = self.cursors(renderer, placement)?;
        let (overlay, frozen) = shot.elements(output_id, bounds, self.pointer_location, origin);
        elements.extend(overlay);
        if !frozen {
            let (desktop, desktop_surfaces, desktop_guards) =
                self.desktop_elements(renderer, output_id, placement, backdrops, false)?;
            elements.extend(desktop);
            surfaces.extend(desktop_surfaces);
            guards.extend(desktop_guards);
        }
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// The desktop of `output_id` without cursors, rendered into a texture and read back for a
    /// screenshot. Rendering failures leave the picture empty, and the log reports them.
    fn screenshot_freeze(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
    ) -> crate::overlays::screenshot::Frozen {
        let result = (|| -> Result<crate::overlays::screenshot::Frozen> {
            // The picture starts at the desktop area's corner, whatever the overscan.
            let placement = ScenePlacement {
                offset: (0, 0),
                ..placement
            };
            let output = self
                .output_rect(output_id, placement)
                .context("the output has no bounds")?;
            let logical = self
                .output_local(output_id)
                .context("the output has no bounds")?
                .size;
            let mut backdrops = blur::Backdrops::default();
            backdrops.place(placement);
            let (desktop, _surfaces, guards) =
                self.desktop_elements(renderer, output_id, placement, &mut backdrops, false)?;
            let desktop = scaled::wrap(desktop, placement);
            let elements = backdrops.finish(desktop, blur::BackdropMode::FullDamage, Some(output));
            let target = render_offscreen(renderer, output.size, &elements)?;
            drop(guards);
            let pixels = renderer.readback(&target)?;
            Ok(crate::overlays::screenshot::Frozen::new(
                Some(TextureBuffer::from_texture(
                    renderer,
                    target.texture(),
                    1,
                    smithay::utils::Transform::Normal,
                    Some(vec![Rectangle::from_size(
                        (output.size.w, output.size.h).into(),
                    )]),
                )),
                pixels,
                u32::try_from(output.size.w)?,
                u32::try_from(output.size.h)?,
                (logical.w, logical.h),
            ))
        })();
        result.unwrap_or_else(|error| {
            tracing::warn!(%error, "screenshot: freeze the output");
            crate::overlays::screenshot::Frozen::new(None, Vec::new(), 0, 0, (0, 0))
        })
    }

    /// The desktop of `output_id` without cursors, blurred and darkened, rendered once into a
    /// texture for secure mode's backdrop. `None` when rendering fails, which the log reports.
    ///
    /// The rendering waits for the GPU, so the clients' buffers it read are free again when
    /// their guards drop.
    fn secure_snapshot(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
    ) -> Option<(TextureBuffer<floaters_vulkan::VulkanTexture>, (i32, i32))> {
        let result = (|| -> Result<(TextureBuffer<floaters_vulkan::VulkanTexture>, (i32, i32))> {
            // The snapshot starts at the desktop area's corner, whatever the overscan.
            let placement = ScenePlacement {
                offset: (0, 0),
                ..placement
            };
            let output = self
                .output_rect(output_id, placement)
                .context("the output has no bounds")?;
            let size = output.size;
            let mut backdrops = blur::Backdrops::default();
            backdrops.place(placement);
            let (desktop, _surfaces, guards) =
                self.desktop_elements(renderer, output_id, placement, &mut backdrops, false)?;
            let desktop = scaled::wrap(desktop, placement);
            // The snapshot's own backdrop is already in physical pixels.
            backdrops.place(ScenePlacement::unscaled(placement.origin));
            let dim = SolidColorBuffer::new(
                (size.w, size.h),
                [0.0, 0.0, 0.0, crate::session::secure::SNAPSHOT_DIM],
            );
            let (blur_size, passes) = crate::session::secure::SNAPSHOT_BLUR;
            let settings = floaters_vulkan::BlurSettings::new(
                blur_size,
                passes,
                crate::session::secure::SNAPSHOT_SATURATION,
                1.0,
                [0.0; 3],
            )?;
            let mut elements: Vec<SceneElement> = vec![
                SolidColorRenderElement::from_buffer(&dim, (0, 0), 1.0, 1.0, Kind::Unspecified)
                    .into(),
            ];
            elements.extend(
                backdrops
                    .element(
                        blur::BackdropKey::SecureSnapshot,
                        output,
                        0.0,
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
            elements.extend(desktop);
            let elements = backdrops.finish(elements, blur::BackdropMode::FullDamage, Some(output));
            let target = render_offscreen(renderer, size, &elements)?;
            drop(guards);
            Ok((
                TextureBuffer::from_texture(
                    renderer,
                    target.texture(),
                    1,
                    smithay::utils::Transform::Normal,
                    Some(vec![Rectangle::from_size((size.w, size.h).into())]),
                ),
                (size.w, size.h),
            ))
        })();
        match result {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::warn!(%error, "secure mode: draw the opaque backdrop instead of a snapshot");
                None
            }
        }
    }

    /// Front-to-back elements of the pointer's cursor and the stylus cursor. The stylus shows the
    /// client's tool cursor surface or the dot, composited either way, so the mouse cursor keeps
    /// the hardware cursor plane.
    fn cursors(
        &mut self,
        renderer: &mut VulkanRenderer,
        placement: ScenePlacement,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        let mut surfaces = Vec::new();
        let (mut elements, mut guards) = cursor_elements(
            renderer,
            self.cursor,
            self.cursor_theme,
            self.pointer_location,
            placement,
        )?;
        if !elements.is_empty()
            && let smithay::input::pointer::CursorImageStatus::Surface(surface) = self.cursor
        {
            surfaces.push(surface.clone());
        }
        if let Some((surface, location)) = self.stylus.cursor_surface() {
            if let (Some(x), Some(y)) = (
                location.x.checked_sub(origin.0),
                location.y.checked_sub(origin.1),
            ) {
                elements.extend(surface_elements(
                    renderer,
                    &surface,
                    (x, y).into(),
                    (1.0, 1.0),
                    Kind::Unspecified,
                ));
                retain_buffers(&surface, &mut guards);
                surfaces.push(surface);
            }
        } else if let Some(dot) =
            self.stylus
                .element(renderer, origin, std::time::Instant::now())?
        {
            elements.push(dot);
        }
        Ok((elements, surfaces, guards))
    }

    /// The desktop: windows, layers, popups, the switcher and, with `pointer`, the cursors, the
    /// drag icon and the performance overlay. The caller applies backdrops with
    /// [`blur::Backdrops::finish`].
    #[expect(
        clippy::too_many_lines,
        reason = "desktop scene assembly orders cursors, switcher, layers, popups and windows"
    )]
    pub(crate) fn desktop_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        pointer: bool,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        let scene = self;
        let (mut elements, mut surfaces, mut guards) = if pointer {
            scene.cursors(renderer, placement)?
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        if pointer {
            elements.extend(scene.overlay.take());
        }
        let size = scene
            .output_local(output_id)
            .map(|output| (output.size.w, output.size.h));
        let mut prompt = scene
            .recovery_prompt
            .as_mut()
            .zip(size)
            .map(|(prompt, size)| {
                let elements = prompt.elements(
                    renderer,
                    output_id,
                    size,
                    placement,
                    scene.layer_blur,
                    backdrops,
                );
                (prompt.kind, elements)
            });
        // Prompts about leaving the session answer before the display confirmation card, so they
        // show above it.
        elements.extend(
            prompt
                .take_if(|(kind, _)| kind.leaves_session())
                .into_iter()
                .flat_map(|(_, elements)| elements),
        );
        if let Some(card) = scene.confirm.as_mut()
            && let Some(area) = scene.policy.output_bounds(output_id)
        {
            let blur = scene.layer_blur.settings();
            elements.extend(card.elements(renderer, area, placement, blur, backdrops));
        }
        if pointer
            && let Some(icon) = scene.drag_icon
            && let Some(location) = icon.location(scene.pointer_location, origin)
            && icon.bounds(scene.pointer_location).is_some()
        {
            elements.extend(surface_elements(
                renderer,
                &icon.surface,
                location,
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(&icon.surface, &mut guards);
            surfaces.push(icon.surface.clone());
        }
        // Every part of the overview has to agree on one time.
        let now = std::time::Instant::now();
        let overview = scene.overview.progress(now);
        let needs_early_windows = scene.switcher.is_open()
            || scene.layers.iter().any(|entry| {
                entry.output == output_id
                    && entry.mapped
                    && entry.surface.namespace() == crate::protocols::layers::PICKER_NAMESPACE
            });
        let early_windows = needs_early_windows
            .then(|| scene.window_elements(renderer, output_id, placement, backdrops, now));
        scene.switcher_elements(
            renderer,
            output_id,
            origin,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        elements.extend(prompt.into_iter().flat_map(|(_, elements)| elements));
        scene.layer_elements(
            renderer,
            output_id,
            origin,
            true,
            false,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        for popup in scene
            .x11_popups
            .iter()
            .rev()
            .filter(|popup| overview <= 0.0 && popup.visible(scene.policy, scene.windows))
        {
            elements.extend(surface_elements(
                renderer,
                &popup.surface,
                popup.location() - Point::from(origin),
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(&popup.surface, &mut guards);
            surfaces.push(popup.surface.clone());
        }
        let in_front_of_windows = elements.len();
        let Windows { covered, carried } =
            if let Some((window_elements, window_surfaces, window_guards)) = early_windows {
                elements.extend(window_elements);
                surfaces.extend(window_surfaces);
                guards.extend(window_guards);
                // Nothing is carried under a switcher or a picker.
                Windows::default()
            } else {
                scene.push_window_elements(
                    renderer,
                    output_id,
                    placement,
                    true,
                    backdrops,
                    now,
                    &mut elements,
                    &mut surfaces,
                    &mut guards,
                )
            };
        if overview > 0.0 {
            let (overview, mut view) = scene.overview_view(output_id, placement, now);
            let layers = overview.elements(renderer, &mut view, backdrops);
            elements.extend(layers.cards);
            let mut in_front = Vec::new();
            for (shown, windows, buffers) in [layers.in_hand, layers.strip] {
                in_front.extend(shown);
                surfaces.extend(windows);
                guards.extend(buffers);
            }
            // Made after the windows, as they show their latest pictures, but drawn over all but the
            // one that is carried.
            let at = in_front_of_windows + carried;
            elements.splice(at..at, in_front);
        }
        scene.layer_elements(
            renderer,
            output_id,
            origin,
            false,
            covered,
            backdrops,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        Ok((elements, surfaces, guards))
    }

    /// The overview, and what it shows on `output` at `now`.
    fn overview_view(
        &mut self,
        output: floaters_core::OutputId,
        placement: ScenePlacement,
        now: std::time::Instant,
    ) -> (
        &mut crate::overlays::overview::Overview,
        crate::overlays::overview::View<'_>,
    ) {
        let view = crate::overlays::overview::View {
            policy: self.policy,
            windows: self.windows,
            layers: self.layers,
            slide: &self.animations.slide,
            output,
            placement,
            blur: self.layer_blur.settings(),
            now,
        };
        (self.overview, view)
    }

    /// What an output shows in secure mode, front to back: the compositor's default cursor, the
    /// prompt surface where the user moved it, and the backdrop. Client cursor surfaces aren't
    /// drawn, since a client could draw something misleading in them.
    fn secure_elements(
        self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        mut secure: crate::session::secure::SecureScene<'_>,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let origin = placement.origin;
        let mut surfaces = Vec::new();
        let (mut elements, mut guards) = cursor_elements(
            renderer,
            &smithay::input::pointer::CursorImageStatus::default_named(),
            self.cursor_theme,
            self.pointer_location,
            placement,
        )?;
        if let Some(prompt) = &secure.prompt
            && let Some(entry) = self.layers.iter().find(|entry| {
                entry.output == output_id && entry.mapped && entry.surface.wl_surface() == prompt
            })
        {
            let location =
                crate::session::secure::prompt_location(entry, secure.offset, self.policy);
            elements.extend(surface_elements(
                renderer,
                prompt,
                location - Point::from(origin),
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(prompt, &mut guards);
            surfaces.push(prompt.clone());
        }
        if let Some(output) = self.output_local(output_id) {
            elements.push(secure.backdrop(output_id, (output.size.w, output.size.h)));
        }
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// What an output shows while the session is locked, front to back: the cursor of the lock
    /// client, its lock surface, or without one the notice, and the opaque backdrop.
    fn lock_elements(
        mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        mut lock: crate::session::lock::LockScene<'_>,
    ) -> Result<(Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>)> {
        let (mut elements, mut surfaces, mut guards) = self.cursors(renderer, placement)?;
        let size = self
            .output_local(output_id)
            .map(|output| (output.size.w, output.size.h));
        if let Some(surface) = lock.surface(output_id) {
            // The surface starts at its output's corner, which is the scene's origin.
            elements.extend(surface_elements(
                renderer,
                surface,
                (0, 0).into(),
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(surface, &mut guards);
            surfaces.push(surface.clone());
        } else if let Some(size) = size {
            elements.extend(lock.notice(renderer, size, placement, backdrops));
        }
        if let Some(size) = size {
            elements.push(lock.backdrop(output_id, size));
        }
        let elements = scaled::wrap(elements, placement);
        let output = self.output_rect(output_id, placement);
        let elements = backdrops.finish(elements, blur::BackdropMode::of(renderer), output);
        Ok((elements, surfaces, guards))
    }

    /// Appends the Alt+Tab previews and shell overlay, then the blurred backdrop beneath them.
    #[expect(
        clippy::too_many_arguments,
        reason = "appends to the three parallel scene lists built by the caller"
    )]
    fn switcher_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        backdrops: &mut blur::Backdrops,
        elements: &mut Vec<SceneElement>,
        surfaces: &mut Vec<WlSurface>,
        guards: &mut Vec<SurfaceBuffer>,
    ) {
        let (switcher_elements, switcher_surfaces, switcher_buffers) = self.switcher.elements(
            renderer,
            self.policy,
            self.windows,
            self.layers,
            output_id,
            origin,
        );
        elements.extend(switcher_elements);
        if let Some(settings) = self.layer_blur.settings()
            && let Some((bounds, radius)) = self.switcher.backdrop(output_id, origin)
        {
            elements.extend(
                backdrops
                    .element_drawn_in(
                        blur::BackdropKey::Switcher,
                        (0, 0).into(),
                        bounds,
                        radius,
                        settings,
                        1.0,
                    )
                    .map(SceneElement::from),
            );
        }
        surfaces.extend(switcher_surfaces);
        guards.extend(switcher_buffers);
    }

    fn window_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        backdrops: &mut blur::Backdrops,
        now: std::time::Instant,
    ) -> (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>) {
        let mut elements = Vec::new();
        let mut surfaces = Vec::new();
        let mut guards = Vec::new();
        // Thumbnails draw covered windows too.
        self.push_window_elements(
            renderer,
            output_id,
            placement,
            false,
            backdrops,
            now,
            &mut elements,
            &mut surfaces,
            &mut guards,
        );
        (elements, surfaces, guards)
    }

    /// Appends the windows of `output_id` from front to back. With `skip_covered`, what is behind an
    /// opaque fullscreen window that covers the output adds no elements, and only surfaces that must
    /// learn they aren't shown.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "appends directly into the caller's scene element, surface and buffer lists"
    )]
    fn push_window_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        placement: ScenePlacement,
        skip_covered: bool,
        backdrops: &mut blur::Backdrops,
        now: std::time::Instant,
        elements: &mut Vec<SceneElement>,
        surfaces: &mut Vec<WlSurface>,
        guards: &mut Vec<SurfaceBuffer>,
    ) -> Windows {
        let output = self.output_local(output_id).filter(|_| skip_covered);
        let mut covered = false;
        let start = elements.len();
        let mut in_front = 0;
        let origin = placement.origin;
        let stage = Stage::new(
            self.policy,
            &self.animations.slide,
            self.overview,
            output_id,
            now,
        );
        // The one that is carried is in front of all others.
        let carried = self.overview.in_hand();
        let others = self
            .animations
            .stack()
            .rev()
            .filter(|id| Some(*id) != carried);
        for id in carried.into_iter().chain(others) {
            self.animations
                .departing(&stage, id, origin, elements, guards);
            let Some(window) = self.policy.window(id) else {
                continue;
            };
            let rect = window.geometry();
            if covered
                && !self.has_popups
                && self.windows.get(&id).is_some_and(|managed| {
                    managed.settled_behind && managed.snapshot.rect == Some(rect)
                })
            {
                continue;
            }
            let visual = self.animations.rect(window.id(), rect, now);
            if stage.place_window(window, rect, visual).is_none() {
                continue;
            }
            let Some(managed) = self.windows.get_mut(&window.id()) else {
                continue;
            };
            if self.has_popups
                && stage.progress <= 0.0
                && let Some(shift) = stage
                    .shift(window.workspace())
                    .and_then(crate::input::rounded_i32)
            {
                let popup_origin = window_geometry_origin(managed, rect, window.placement())
                    - Point::from(origin)
                    + Point::from((shift, 0));
                for (popup, offset) in
                    PopupManager::popups_for_surface(managed.surface.wl_surface())
                {
                    elements.extend(surface_elements(
                        renderer,
                        popup.wl_surface(),
                        popup_origin + offset - popup.geometry().loc,
                        (1.0, 1.0),
                        Kind::Unspecified,
                    ));
                    retain_buffers(popup.wl_surface(), guards);
                    surfaces.push(popup.wl_surface().clone());
                }
            }
            // An outdated snapshot is taken again even so: it holds on to a buffer that the client
            // may be waiting for.
            managed.settled_behind = covered && managed.snapshot.is_current(rect);
            if managed.settled_behind {
                push_if_shown(managed.surface.wl_surface(), surfaces);
                continue;
            }
            let viewport = window_content_viewport(self.animations, managed, window, now);
            let snapshot = window_snapshot(
                renderer,
                managed,
                window,
                viewport,
                self.policy.focused() == Some(managed.id),
                self.caption_hover
                    .filter(|(id, _)| *id == window.id())
                    .map(|(_, action)| action),
                !self.effects_suspended,
            );
            let source = snapshot.rect.expect("live snapshot has window bounds");
            let visual = if viewport.is_some() && !self.animations.is_dragged(id) {
                crate::animation::VisualRect {
                    opacity: visual.opacity,
                    ..source.into()
                }
            } else {
                visual
            };
            let visual = stage.place_window(window, rect, visual).unwrap_or(visual);
            let first = elements.len();
            elements.extend(snapshot.elements.iter().map(|element| {
                crate::animation::MotionElement::new(
                    std::rc::Rc::clone(element),
                    source,
                    visual,
                    origin,
                )
                .into()
            }));
            covered |= window.placement() == floaters_core::Placement::Fullscreen
                && output.is_some_and(|output| {
                    elements[first..]
                        .iter()
                        .any(|element| hides_everything_in(element, output))
                });
            guards.extend(snapshot.buffers.iter().cloned());
            managed.snapshot = snapshot;
            surfaces.push(managed.surface.wl_surface().clone());
            if let Some(preview) = &self.animations.tiling_preview
                && preview.id == id
            {
                elements.extend(preview.elements(
                    output_id,
                    placement,
                    now,
                    self.layer_blur.settings(),
                    backdrops,
                ));
            }
            if carried == Some(id) {
                in_front = elements.len() - start;
            }
        }
        Windows {
            covered,
            carried: in_front,
        }
    }

    /// Appends the layers of `output_id` above (`foreground`) or below the windows. `covered`
    /// ones add no elements, as in [`Self::push_window_elements`].
    #[expect(
        clippy::too_many_arguments,
        reason = "appends directly into the caller's scene element, surface and buffer lists"
    )]
    fn layer_elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output_id: floaters_core::OutputId,
        origin: (i32, i32),
        foreground: bool,
        covered: bool,
        backdrops: &mut blur::Backdrops,
        elements: &mut Vec<SceneElement>,
        surfaces: &mut Vec<WlSurface>,
        guards: &mut Vec<SurfaceBuffer>,
    ) {
        let settings = self.layer_blur.settings();
        let motion = self.animations.settings();
        let now = std::time::Instant::now();
        // Panels make way for the overview; the wallpaper stays behind it.
        let fade = if foreground {
            self.overview.panel_opacity(now)
        } else {
            1.0
        };
        if fade <= 0.0 {
            return;
        }
        #[expect(clippy::cast_possible_truncation, reason = "opacities are f32")]
        let fade = fade as f32;
        let mut previous_preview_ids = if foreground && !self.preview.ids.is_empty() {
            std::mem::take(&mut self.preview.ids)
        } else {
            std::collections::HashMap::new()
        };
        for kind in crate::protocols::layers::layer_kinds(foreground) {
            for entry in self.layers.iter().rev().filter(|entry| {
                entry.output == output_id
                    && !entry.is_prompt
                    && entry.layer_kind == kind
                    && crate::protocols::layers::layer_visible(entry, self.layers, self.policy)
            }) {
                if covered {
                    push_if_shown(entry.surface.wl_surface(), surfaces);
                    continue;
                }
                let visual = entry.visual(motion, now).faded(fade);
                let location = entry.location + Point::from((0, visual.y_offset));
                // Previews sit above the picker's own surface; the list is front to back.
                if entry.surface.namespace() == crate::protocols::layers::PICKER_NAMESPACE {
                    for (window, slot, opacity) in
                        crate::overlays::preview::picker_slots(entry, location)
                    {
                        let Some(id) = self
                            .windows
                            .values()
                            .find(|candidate| candidate.external_id == window)
                            .map(|candidate| candidate.id)
                        else {
                            continue;
                        };
                        crate::overlays::switcher::thumbnail::push_live_thumbnail(
                            renderer,
                            self.policy,
                            self.windows,
                            id,
                            slot,
                            None,
                            origin,
                            visual.alpha * opacity,
                            &mut previous_preview_ids,
                            &mut self.preview.ids,
                            elements,
                            surfaces,
                            guards,
                        );
                    }
                }
                elements.extend(transitioned_surface_elements(
                    renderer,
                    entry.surface.wl_surface(),
                    location - Point::from(origin),
                    visual.alpha,
                ));
                if let Some(settings) = settings
                    && visual.blur > 0.02
                    && self
                        .layer_blur
                        .namespaces
                        .iter()
                        .any(|namespace| namespace == entry.surface.namespace())
                {
                    let surface_effects =
                        crate::protocols::shell_surface::effects(entry.surface.wl_surface());
                    let bbox = entry.surface.bbox();
                    if let Some((region, radius)) = blur_region(surface_effects.blur, bbox.size) {
                        let local = location + bbox.loc - Point::from(origin);
                        let id = smithay::reexports::wayland_server::Resource::id(
                            entry.surface.wl_surface(),
                        );
                        let backdrop = backdrops.element_drawn_in(
                            blur::BackdropKey::Layer(id),
                            local.to_physical(1),
                            region,
                            radius,
                            settings,
                            visual.blur,
                        );
                        elements.extend(backdrop.map(SceneElement::from));
                    }
                }
                retain_buffers(entry.surface.wl_surface(), guards);
                surfaces.push(entry.surface.wl_surface().clone());
            }
        }
    }
}
