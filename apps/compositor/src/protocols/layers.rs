//! Layer surfaces stay outside window policy. Mapped exclusive zones reserve normal work areas.
//! The event-loop thread owns layout and focus; rendering retains each surface's buffer guards.
use crate::{
    animation::layer_motion::{AT_REST, Phase, Style, Transition, Visual},
    overlays::switcher::{chrome::CommittedContent, content},
    protocols::shell_surface::{self, Motion},
    state::State,
};
use floaters_core::{OutputId, Placement, Rect, WindowId};
use floaters_ipc::TaskbarLayout;
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    desktop::{
        LayerSurface, WindowSurfaceType, layer_map_for_output, utils::send_frames_surface_tree,
    },
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    utils::{Logical, Point},
    wayland::{
        compositor::{get_parent, with_states},
        shell::wlr_layer::{
            ExclusiveZone, KeyboardInteractivity, Layer as LayerKind, LayerSurfaceCachedState,
            WlrLayerShellHandler, WlrLayerShellState,
        },
    },
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[expect(
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    reason = "Layer caches independent surface flags and its protocol LayerKind"
)]
pub(crate) struct Layer {
    pub(crate) surface: LayerSurface,
    pub(crate) output: OutputId,
    pub(crate) location: Point<i32, Logical>,
    pub(crate) bbox_size: smithay::utils::Size<i32, Logical>,
    pub(crate) layer_kind: LayerKind,
    pub(crate) is_prompt: bool,
    pub(crate) click_through: bool,
    pub(crate) mapped: bool,
    configured: bool,
    closing: bool,
    /// The running open or close transition; a close ends by sending `closed`.
    transition: Option<Transition>,
    taskbar: Option<TaskbarLayout>,
}

/// Namespace of the shell's Alt+Tab overlays: one surface per output and prepared opening direction.
const SWITCHER_NAMESPACE: &str = "floaters-switcher";
const TASKBAR_NAMESPACE: &str = "floaters-taskbar";
/// Namespace of the window-picker surface, over which the compositor draws preview sessions.
pub(crate) const PICKER_NAMESPACE: &str = "floaters-picker";
/// Shell popups that close on outside clicks, Alt+Tab and workspace changes.
const POPUP_NAMESPACES: [&str; 4] = [
    "floaters-launcher",
    "floaters-menu",
    PICKER_NAMESPACE,
    "floaters-sound",
];
/// Layers the shell may give keyboard focus without an exclusive grab.
const FOCUSABLE_NAMESPACES: [&str; 2] = [TASKBAR_NAMESPACE, PICKER_NAMESPACE];
/// Period of the frames driving popup transitions.
const TRANSITION_TICK: Duration = Duration::from_millis(8);

impl Layer {
    /// The surface origin as drawn, including the transition's offset.
    pub(crate) fn visual_location(
        &self,
        settings: &crate::config::schema::Animations,
        now: Instant,
    ) -> Point<i32, Logical> {
        self.location + Point::from((0, self.visual(settings, now).y_offset))
    }

    fn is_popup(&self) -> bool {
        POPUP_NAMESPACES.contains(&self.surface.namespace())
    }

    /// Whether this surface still accepts input, which ends when its close transition starts.
    pub(crate) fn is_interactive(&self) -> bool {
        self.mapped
            && !self.closing
            && !self
                .transition
                .is_some_and(|transition| transition.phase() == Phase::Closing)
    }

    /// How the surface looks now.
    pub(crate) fn visual(
        &self,
        settings: &crate::config::schema::Animations,
        now: Instant,
    ) -> Visual {
        self.transition
            .map_or(AT_REST, |transition| transition.sample(settings, now))
    }

    /// Starts this surface's close, or closes it at once when it has no transition.
    fn dismiss(&mut self, settings: &crate::config::schema::Animations, now: Instant) {
        if self.closing
            || self
                .transition
                .is_some_and(|transition| transition.phase() == Phase::Closing)
        {
            return;
        }
        let surface_motion = shell_surface::effects(self.surface.wl_surface()).motion;
        let visible = self.visual(settings, now).alpha;
        let transition = (surface_motion != Motion::None && self.mapped)
            .then(|| Style::of(self.surface.namespace()))
            .flatten()
            .and_then(|style| Transition::close_from(style, visible, settings, now));
        match transition {
            Some(transition) => self.transition = Some(transition),
            None => self.close_now(),
        }
    }

    fn close_now(&mut self) {
        self.closing = true;
        self.transition = None;
        self.surface.layer_surface().send_close();
    }

    /// A mapped shell surface carrying the Alt+Tab chrome.
    pub(crate) fn is_switcher_overlay(&self) -> bool {
        self.mapped && !self.closing && self.surface.namespace() == SWITCHER_NAMESPACE
    }

    /// What the buffer this surface currently holds shows.
    pub(crate) fn content(&self) -> Option<CommittedContent> {
        content::committed(self.surface.wl_surface())
    }
}

impl State {
    pub(crate) fn set_taskbar_layout(
        &mut self,
        output: OutputId,
        layout: TaskbarLayout,
    ) -> Result<(), &'static str> {
        let bounds = self
            .policy
            .output_bounds(output)
            .ok_or("unknown taskbar output")?;
        let layer = self
            .layers
            .iter_mut()
            .find(|layer| {
                layer.output == output
                    && !layer.closing
                    && layer.surface.namespace() == "floaters-taskbar"
            })
            .ok_or("taskbar output is unavailable")?;
        // IPC can arrive before the Wayland commit that applies a new panel size.
        let size = (
            i32::try_from(bounds.width()).expect("validated output width"),
            i32::try_from(bounds.height()).expect("validated output height"),
        )
            .into();
        if !valid_taskbar_layout(&layout, size) {
            return Err("invalid taskbar layout");
        }
        layer.taskbar = Some(layout);
        self.sync_animations();
        self.request_redraw();
        Ok(())
    }

    pub(crate) fn taskbar_targets(&self) -> HashMap<WindowId, Rect> {
        self.policy
            .windows()
            .filter_map(|window| {
                let managed = self.windows.get(&window.id())?;
                let rect = self.layers.iter().find_map(|layer| {
                    let layout = layer.taskbar.as_ref()?;
                    if !layer.mapped || layer.closing || layer.output != window.output() {
                        return None;
                    }
                    taskbar_target(
                        layout,
                        managed.external_id,
                        self.policy.workspace().0,
                        layer.location,
                        layer.surface.bbox().size,
                    )
                })?;
                Some((window.id(), rect))
            })
            .collect()
    }

    pub(crate) fn layer_outputs(&self) -> Vec<(OutputId, Rect, Output)> {
        #[cfg(test)]
        if let Some(output) = &self.test_layer_output {
            return vec![output.clone()];
        }
        self.output_areas()
            .into_iter()
            .filter_map(|(id, area)| {
                let output = self
                    .backend
                    .as_ref()
                    .and_then(|backend| {
                        backend
                            .outputs
                            .iter()
                            .find(|output| output.id == id)
                            .map(|output| output.output.clone())
                    })
                    .or_else(|| {
                        self.headless.as_ref().and_then(|backend| {
                            backend
                                .outputs
                                .iter()
                                .find(|output| output.id == id)
                                .map(|output| output.output.clone())
                        })
                    })
                    .or_else(|| {
                        self.nested
                            .as_ref()
                            .filter(|nested| nested.id == id)
                            .map(|nested| nested.output.clone())
                    })?;
                Some((id, area, output))
            })
            .collect()
    }

    pub(crate) fn arrange_layers(&mut self) -> anyhow::Result<()> {
        self.scene_changed();
        let mut changed = false;
        for (id, bounds, output) in self.layer_outputs() {
            let zone = {
                let mut map = layer_map_for_output(&output);
                map.arrange();
                for entry in self.layers.iter_mut().filter(|entry| entry.output == id) {
                    if let Some(geometry) = map.layer_geometry(&entry.surface) {
                        let bbox = entry.surface.bbox();
                        entry.location =
                            geometry.loc - bbox.loc + Point::from((bounds.x(), bounds.y()));
                        entry.bbox_size = bbox.size;
                    }
                }
                map.non_exclusive_zone()
            };
            let area = Rect::new(
                bounds.x().saturating_add(zone.loc.x),
                bounds.y().saturating_add(zone.loc.y),
                u32::try_from(zone.size.w.max(1))?,
                u32::try_from(zone.size.h.max(1))?,
            )?
            .constrained_to(bounds);
            if self.policy.work_area(id) != Some(area)
                || self.policy.output_bounds(id) != Some(bounds)
            {
                self.policy.add_output_with_work_area(id, bounds, area)?;
                changed = true;
            }
        }
        if changed {
            self.configure_windows();
        }
        self.reconcile_focus();
        Ok(())
    }

    pub(crate) fn commit_layer(&mut self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let Some(index) = self
            .layers
            .iter()
            .position(|entry| entry.surface.wl_surface() == &root)
        else {
            return false;
        };
        let Some((_, bounds, output)) = self
            .layer_outputs()
            .into_iter()
            .find(|(id, _, _)| *id == self.layers[index].output)
        else {
            self.layers[index].surface.layer_surface().send_close();
            return true;
        };
        let entry = &mut self.layers[index];
        if entry.closing {
            return true;
        }
        if !layout_is_bounded(entry.surface.cached_state(), bounds) {
            entry.surface.layer_surface().send_close();
            entry.closing = true;
            entry.mapped = false;
            layer_map_for_output(&output).unmap_layer(&entry.surface);
            let id = entry.output;
            if let Err(error) = self.arrange_layers() {
                tracing::warn!(?error, "release invalid layer layout");
            }
            self.request_output_redraw(id);
            return true;
        }
        let buffered = has_buffer(&root);
        if buffered && !entry.surface.layer_surface().ensure_configured() {
            return true;
        }
        if entry.mapped && !buffered {
            entry.configured = false;
            entry.taskbar = None;
        }
        {
            let mut map = layer_map_for_output(&output);
            if buffered || !entry.configured {
                if let Err(error) = map.map_layer(&entry.surface) {
                    tracing::warn!(?error, "map layer surface");
                    return true;
                }
                map.arrange();
                if !entry.configured {
                    entry.surface.layer_surface().send_configure();
                    entry.configured = true;
                }
            }
            if !buffered {
                map.unmap_layer(&entry.surface);
            }
        }
        let opened = buffered && !entry.mapped;
        entry.mapped = buffered;
        entry.layer_kind = entry.surface.layer();
        entry.bbox_size = entry.surface.bbox().size;
        entry.click_through = is_click_through(&root);
        if opened {
            let surface_motion = shell_surface::effects(entry.surface.wl_surface()).motion;
            entry.transition = (surface_motion != Motion::None)
                .then(|| Style::of(entry.surface.namespace()))
                .flatten()
                .and_then(|style| {
                    Transition::start(
                        style,
                        Phase::Opening,
                        self.animations.settings(),
                        Instant::now(),
                    )
                });
        }
        let id = entry.output;
        self.sync_layer_transitions();
        if let Err(error) = self.arrange_layers() {
            tracing::warn!(?error, "arrange layer work areas");
        }
        self.sync_animations();
        self.request_output_redraw(id);
        self.release_hidden_switcher_frames();
        self.mark_ipc_dirty();
        true
    }

    /// Answers frame callbacks on switcher overlays the last frame did not draw.
    ///
    /// A client may wait for the callback of its last presentation before drawing again, and the
    /// renderer only sends callbacks for surfaces in the scene. Without this, a hidden, fallback or
    /// unchosen overlay could stall waiting to draw its next contents.
    pub(crate) fn release_hidden_switcher_frames(&self) {
        let drawn = self.switcher.drawn_overlay();
        let now = self.clock.now();
        for (id, _, output) in self.layer_outputs() {
            for entry in self.layers.iter().filter(|entry| {
                entry.output == id
                    && entry.is_switcher_overlay()
                    && drawn != Some(entry.surface.wl_surface())
            }) {
                send_frames_surface_tree(entry.surface.wl_surface(), &output, now, None, |_, _| {
                    Some(output.clone())
                });
            }
        }
    }

    /// Asks the companion to provide a switcher overlay when no shell has mapped one.
    pub(crate) fn ensure_switcher_shell(&mut self) {
        if !self.layers.iter().any(Layer::is_switcher_overlay)
            && let Some(companion) = &mut self.companion
        {
            companion.ensure_switcher();
        }
    }

    pub(crate) fn exclusive_layer_focus(&self) -> Option<WlSurface> {
        for kind in layer_kinds(true) {
            if let Some(entry) = self.layers.iter().rev().find(|entry| {
                !entry.is_prompt
                    && entry.layer_kind == kind
                    && entry.is_interactive()
                    && layer_visible(entry, &self.layers, &self.policy)
                    && entry.surface.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
            }) {
                return Some(entry.surface.wl_surface().clone());
            }
        }
        self.shell_focus_surface()
    }

    fn shell_focus_surface(&self) -> Option<WlSurface> {
        let focus = self.shell_focus.as_ref()?;
        self.layers
            .iter()
            .find(|entry| {
                entry.surface.wl_surface() == focus
                    && entry.is_interactive()
                    && layer_visible(entry, &self.layers, &self.policy)
            })
            .map(|entry| entry.surface.wl_surface().clone())
    }

    /// Takes keyboard focus for `surface`, or releases it when `surface` holds it.
    ///
    /// Only taskbar and picker surfaces may take focus without an exclusive grab. A release from
    /// any other surface leaves the current holder alone.
    pub(crate) fn set_shell_focus(&mut self, surface: &WlSurface, focused: bool) {
        if focused {
            let focusable = self.layers.iter().any(|entry| {
                entry.surface.wl_surface() == surface
                    && FOCUSABLE_NAMESPACES.contains(&entry.surface.namespace())
            });
            if !focusable {
                return;
            }
            self.shell_focus = Some(surface.clone());
        } else if self.shell_focus.as_ref() == Some(surface) {
            self.shell_focus = None;
        } else {
            return;
        }
        self.reconcile_focus();
    }

    /// Whether a mapped picker surface shows window previews, whose contents change without it.
    pub(crate) fn previews_shown(&self) -> bool {
        self.layers.iter().any(|entry| {
            entry.mapped
                && entry.surface.namespace() == PICKER_NAMESPACE
                && !shell_surface::previews(entry.surface.wl_surface()).is_empty()
        })
    }

    /// Whether the shell maps a taskbar, so taskbar shortcuts have a handler.
    pub(crate) fn taskbar_mapped(&self) -> bool {
        self.layers.iter().any(|entry| {
            entry.mapped && !entry.closing && entry.surface.namespace() == TASKBAR_NAMESPACE
        })
    }

    /// Runs the close transition of the shell surface on `surface`; only that surface is affected.
    ///
    /// This covers every surface with a transition: popups, tooltips and the volume slider.
    pub(crate) fn dismiss_layer(&mut self, surface: &WlSurface) {
        let settings = self.animations.settings().clone();
        let now = Instant::now();
        let Some(entry) = self.layers.iter_mut().find(|entry| {
            entry.surface.wl_surface() == surface && Style::of(entry.surface.namespace()).is_some()
        }) else {
            return;
        };
        entry.dismiss(&settings, now);
        self.reconcile_focus();
        self.sync_layer_transitions();
        self.request_redraw();
    }

    /// Closes every popup at once, for Alt+Tab, workspace changes and output removal.
    pub(crate) fn close_shell_popups(&mut self) {
        let mut closed = false;
        for entry in &mut self.layers {
            if entry.is_popup() && entry.mapped && !entry.closing {
                entry.close_now();
                closed = true;
            }
        }
        self.shell_focus = None;
        if closed {
            self.reconcile_focus();
            self.request_redraw();
        }
    }

    /// Starts or stops the frame timer that advances popup transitions.
    fn sync_layer_transitions(&mut self) {
        if self.layer_transition_timer.is_some()
            || !self.layers.iter().any(|entry| entry.transition.is_some())
        {
            return;
        }
        match self
            .handle
            .insert_source(Timer::from_duration(TRANSITION_TICK), |_, (), state| {
                if state.advance_layer_transitions() {
                    TimeoutAction::ToDuration(TRANSITION_TICK)
                } else {
                    state.layer_transition_timer = None;
                    TimeoutAction::Drop
                }
            }) {
            Ok(token) => self.layer_transition_timer = Some(token),
            Err(error) => {
                tracing::warn!(error = ?error.error, "register popup transition timer");
                for entry in &mut self.layers {
                    if let Some(transition) = entry.transition.take()
                        && transition.phase() == Phase::Closing
                    {
                        entry.close_now();
                    }
                }
            }
        }
    }

    /// Ends finished transitions and redraws. Returns whether any remain.
    fn advance_layer_transitions(&mut self) -> bool {
        let now = Instant::now();
        let mut focus_changed = false;
        for entry in &mut self.layers {
            let Some(transition) = entry.transition else {
                continue;
            };
            if !transition.finished(now) {
                continue;
            }
            entry.transition = None;
            if transition.phase() == Phase::Closing {
                entry.close_now();
                focus_changed = true;
            }
        }
        if focus_changed {
            self.reconcile_focus();
        }
        self.request_redraw();
        self.layers.iter().any(|entry| entry.transition.is_some())
    }

    pub(crate) fn layer_focus_at(
        &self,
        position: Point<f64, Logical>,
        foreground: bool,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let mut now: Option<Instant> = None;
        for kind in layer_kinds(foreground) {
            for entry in self.layers.iter().rev().filter(|entry| {
                !entry.click_through
                    && !entry.is_prompt
                    && entry.layer_kind == kind
                    && entry.is_interactive()
                    && layer_visible(entry, &self.layers, &self.policy)
            }) {
                let location = if entry.transition.is_some() {
                    let instant = *now.get_or_insert_with(Instant::now);
                    entry.visual_location(self.animations.settings(), instant)
                } else {
                    entry.location
                };
                if position.x < f64::from(location.x)
                    || position.y < f64::from(location.y)
                    || position.x >= f64::from(location.x.saturating_add(entry.bbox_size.w))
                    || position.y >= f64::from(location.y.saturating_add(entry.bbox_size.h))
                {
                    continue;
                }
                if let Some((surface, origin)) = entry
                    .surface
                    .surface_under(position - location.to_f64(), WindowSurfaceType::ALL)
                {
                    return Some((surface, (location + origin).to_f64()));
                }
            }
        }
        None
    }

    pub(crate) fn layer_surface_origin(&self, target: &WlSurface) -> Option<Point<f64, Logical>> {
        let mut root = target.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        self.layers.iter().find_map(|entry| {
            (entry.surface.wl_surface() == &root
                && layer_visible(entry, &self.layers, &self.policy)
                && entry.is_interactive())
            .then(|| {
                entry
                    .visual_location(self.animations.settings(), Instant::now())
                    .to_f64()
            })
        })
    }

    /// Handles a press at `position` outside every shell popup. Returns whether a popup closed.
    ///
    /// Presses on any shell surface leave popups to the shell, so the taskbar can toggle Start or
    /// retarget a preview. Elsewhere every popup starts closing, and the caller consumes the press
    /// so the click does not reach what lies beneath the popup.
    pub(crate) fn dismiss_popups_outside_at(&mut self, position: Point<f64, Logical>) -> bool {
        if self.is_locked() {
            return false;
        }
        let over_shell_surface = self.layers.iter().any(|entry| {
            entry.is_interactive()
                && (entry.is_popup() || entry.surface.namespace() == TASKBAR_NAMESPACE)
                && entry
                    .surface
                    .surface_under(
                        position
                            - entry
                                .visual_location(self.animations.settings(), Instant::now())
                                .to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .is_some()
        });
        if over_shell_surface
            || !self
                .layers
                .iter()
                .any(|entry| entry.is_popup() && entry.is_interactive())
        {
            return false;
        }
        let settings = self.animations.settings().clone();
        let now = Instant::now();
        for entry in self.layers.iter_mut().filter(|entry| entry.is_popup()) {
            entry.dismiss(&settings, now);
        }
        self.reconcile_focus();
        self.sync_layer_transitions();
        self.request_redraw();
        true
    }

    pub(crate) fn dismiss_popups_outside(&mut self) -> bool {
        self.dismiss_popups_outside_at(self.pointer_location)
    }

    pub(crate) fn refresh_layers(&mut self) -> anyhow::Result<()> {
        let outputs = self.layer_outputs();
        for entry in &mut self.layers {
            if !outputs.iter().any(|(id, _, _)| *id == entry.output) && !entry.closing {
                entry.closing = true;
                entry.surface.layer_surface().send_close();
            }
        }
        self.sync_lock_outputs();
        self.arrange_layers()
    }
}

fn layout_is_bounded(state: LayerSurfaceCachedState, bounds: Rect) -> bool {
    let margins = [
        state.margin.left,
        state.margin.right,
        state.margin.top,
        state.margin.bottom,
    ];
    margins.iter().all(|margin| (0..=16_384).contains(margin))
        && (0..=16_384).contains(&state.size.w)
        && (0..=16_384).contains(&state.size.h)
        && !matches!(state.exclusive_zone, ExclusiveZone::Exclusive(amount) if amount > 16_384)
        && i64::from(state.margin.left) + i64::from(state.margin.right) < i64::from(bounds.width())
        && i64::from(state.margin.top) + i64::from(state.margin.bottom) < i64::from(bounds.height())
}

pub(crate) fn layer_kinds(foreground: bool) -> [LayerKind; 2] {
    if foreground {
        [LayerKind::Overlay, LayerKind::Top]
    } else {
        [LayerKind::Bottom, LayerKind::Background]
    }
}

/// Whether `entry` shows, given every layer in `layers`.
///
/// A fullscreen window covers the top layer, except the taskbar while a popup that opens from it
/// shows on the same output.
pub(crate) fn layer_visible(
    entry: &Layer,
    layers: &[Layer],
    policy: &floaters_core::WindowManager,
) -> bool {
    entry.mapped
        && !entry.closing
        && !entry.is_switcher_overlay()
        && (entry.surface.layer() != LayerKind::Top
            || !fullscreen_covers_output(policy, entry.output)
            || (entry.surface.namespace() == TASKBAR_NAMESPACE
                && popup_shown(layers, entry.output)))
}

/// Whether a shell popup shows on `output`, including one fading out.
fn popup_shown(layers: &[Layer], output: OutputId) -> bool {
    layers
        .iter()
        .any(|entry| entry.output == output && entry.mapped && !entry.closing && entry.is_popup())
}

fn fullscreen_covers_output(policy: &floaters_core::WindowManager, output: OutputId) -> bool {
    policy
        .windows()
        .rev()
        .find(|window| window.output() == output && policy.is_visible(window.id()))
        .is_some_and(|window| window.placement() == Placement::Fullscreen)
}

/// Whether `surface` has a committed buffer.
pub(crate) fn has_buffer(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .is_some_and(|state| state.lock().is_ok_and(|state| state.buffer().is_some()))
    })
}

/// Whether `surface` has an empty input region and no subsurfaces, so pointer hit-testing can
/// skip it without locking surface state on every motion event.
fn is_click_through(surface: &WlSurface) -> bool {
    let mut surface_count = 0usize;
    smithay::wayland::compositor::with_surface_tree_downward(
        surface,
        (),
        |_, _, ()| {
            surface_count += 1;
            if surface_count > 1 {
                smithay::wayland::compositor::TraversalAction::Break
            } else {
                smithay::wayland::compositor::TraversalAction::DoChildren(())
            }
        },
        |_, _, ()| {},
        |_, _, ()| true,
    );
    if surface_count > 1 {
        return false;
    }
    with_states(surface, |states| {
        states
            .cached_state
            .get::<smithay::wayland::compositor::SurfaceAttributes>()
            .current()
            .input_region
            .as_ref()
            .is_some_and(|region| region.rects.is_empty())
    })
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell
    }

    fn new_layer_surface(
        &mut self,
        surface: smithay::wayland::shell::wlr_layer::LayerSurface,
        requested: Option<WlOutput>,
        layer_kind: LayerKind,
        namespace: String,
    ) {
        let outputs = self.layer_outputs();
        let output = requested.as_ref().and_then(Output::from_resource);
        let selected = outputs
            .iter()
            .find(|(_, _, candidate)| output.as_ref().is_none_or(|output| output == candidate));
        let Some((id, _, _)) = selected else {
            surface.send_close();
            return;
        };
        if self.layers.len() >= 64 {
            surface.send_close();
            return;
        }
        let is_prompt = crate::session::secure::is_prompt_surface(surface.wl_surface());
        self.layers.push(Layer {
            surface: LayerSurface::new(surface, namespace.chars().take(128).collect()),
            output: *id,
            location: (0, 0).into(),
            bbox_size: (0, 0).into(),
            layer_kind,
            is_prompt,
            click_through: false,
            mapped: false,
            configured: false,
            closing: false,
            transition: None,
            taskbar: None,
        });
        self.surface_outputs_dirty = true;
    }

    fn layer_destroyed(&mut self, surface: smithay::wayland::shell::wlr_layer::LayerSurface) {
        let Some(index) = self
            .layers
            .iter()
            .position(|entry| entry.surface.wl_surface() == surface.wl_surface())
        else {
            return;
        };
        let entry = self.layers.remove(index);
        self.cancel_surface_touch(entry.surface.wl_surface());
        self.cancel_surface_stylus(entry.surface.wl_surface());
        if self.shell_focus.as_ref() == Some(entry.surface.wl_surface()) {
            self.shell_focus = None;
        }
        if let Some((_, _, output)) = self
            .layer_outputs()
            .into_iter()
            .find(|(id, _, _)| *id == entry.output)
        {
            layer_map_for_output(&output).unmap_layer(&entry.surface);
        }
        if let Err(error) = self.arrange_layers() {
            tracing::warn!(?error, "release layer work area");
        }
        self.request_redraw();
        self.mark_ipc_dirty();
    }
}

fn valid_taskbar_layout(layout: &TaskbarLayout, size: smithay::utils::Size<i32, Logical>) -> bool {
    layout.buttons.len() <= 512
        && layout.buttons.iter().all(|button| {
            let [x, y, w, h] = button.geometry;
            w > 0
                && h > 0
                && x.checked_add(w)
                    .is_some_and(|right| right <= 16_384 && i64::from(right) <= i64::from(size.w))
                && y.checked_add(h)
                    .is_some_and(|bottom| bottom <= 4096 && i64::from(bottom) <= i64::from(size.h))
        })
}

fn taskbar_target(
    layout: &TaskbarLayout,
    window: u64,
    workspace: u32,
    origin: Point<i32, Logical>,
    size: smithay::utils::Size<i32, Logical>,
) -> Option<Rect> {
    if layout.workspace != workspace || !valid_taskbar_layout(layout, size) {
        return None;
    }
    let [x, y, w, h] = layout
        .buttons
        .iter()
        .find(|button| button.window == window)?
        .geometry;
    Rect::new(
        origin.x.checked_add(i32::try_from(x).ok()?)?,
        origin.y.checked_add(i32::try_from(y).ok()?)?,
        w,
        h,
    )
    .ok()
}

smithay::delegate_layer_shell!(State);

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_ipc::TaskbarButton;

    #[test]
    fn taskbar_targets_use_painted_pills_and_global_output_offsets() {
        let mut layout = TaskbarLayout {
            workspace: 2,
            buttons: vec![
                TaskbarButton {
                    window: 7,
                    geometry: [80, 0, 180, 44],
                },
                TaskbarButton {
                    window: 9,
                    geometry: [260, 0, 180, 44],
                },
            ],
        };
        for origin in [(0, 756), (1280, 756), (-1280, -44)] {
            assert_eq!(
                taskbar_target(&layout, 9, 2, origin.into(), (1280, 44).into()),
                Some(Rect::new(origin.0 + 260, origin.1, 180, 44).unwrap()),
            );
        }
        assert!(taskbar_target(&layout, 9, 1, (0, 756).into(), (1280, 44).into()).is_none());
        assert!(taskbar_target(&layout, 8, 2, (0, 756).into(), (1280, 44).into()).is_none());
        layout.buttons[1].geometry = [140, 0, 60, 44];
        assert_eq!(
            taskbar_target(&layout, 9, 2, (0, 756).into(), (640, 44).into()),
            Some(Rect::new(140, 756, 60, 44).unwrap())
        );
    }

    #[test]
    fn taskbar_layout_rejects_oversized_and_overflowing_rectangles() {
        let mut layout = TaskbarLayout {
            workspace: 0,
            buttons: vec![TaskbarButton {
                window: 1,
                geometry: [80, 0, 180, 44],
            }],
        };
        assert!(valid_taskbar_layout(&layout, (1280, 44).into()));
        for geometry in [
            [0, 0, 0, 44],
            [0, 0, 180, 0],
            [u32::MAX, 0, 2, 44],
            [0, u32::MAX, 180, 2],
            [1200, 0, 180, 44],
            [0, 30, 180, 44],
        ] {
            layout.buttons[0].geometry = geometry;
            assert!(
                !valid_taskbar_layout(&layout, (1280, 44).into()),
                "{geometry:?}"
            );
        }
        layout.buttons = vec![
            TaskbarButton {
                window: 1,
                geometry: [80, 0, 180, 44]
            };
            513
        ];
        assert!(!valid_taskbar_layout(&layout, (1280, 44).into()));
    }

    #[test]
    fn switching_from_fullscreen_to_a_normal_window_reveals_the_taskbar() {
        let mut policy = floaters_core::WindowManager::new(4);
        let output = OutputId(1);
        let bounds = Rect::new(0, 0, 1280, 720).unwrap();
        policy.add_output(output, bounds).unwrap();
        let fullscreen = policy
            .create_window(output, policy.workspace(), bounds)
            .unwrap();
        policy.set_fullscreen(fullscreen, true).unwrap();
        assert!(fullscreen_covers_output(&policy, output));
        policy
            .create_window(output, policy.workspace(), bounds)
            .unwrap();
        assert!(!fullscreen_covers_output(&policy, output));
        policy.focus(fullscreen).unwrap();
        assert!(fullscreen_covers_output(&policy, output));
        policy.minimize(fullscreen).unwrap();
        assert!(!fullscreen_covers_output(&policy, output));
    }

    #[test]
    fn panel_layout_accepts_stretched_width_and_rejects_overflowing_client_values() {
        let bounds = Rect::new(0, 0, 1280, 720).unwrap();
        let mut state = LayerSurfaceCachedState {
            size: (0, 44).into(),
            exclusive_zone: ExclusiveZone::Exclusive(44),
            ..Default::default()
        };
        assert!(layout_is_bounded(state, bounds));
        state.exclusive_zone = ExclusiveZone::Exclusive(i32::MAX.unsigned_abs());
        assert!(!layout_is_bounded(state, bounds));
        state.exclusive_zone = ExclusiveZone::Neutral;
        state.margin.bottom = i32::MAX;
        assert!(!layout_is_bounded(state, bounds));
        state.margin.bottom = 720;
        assert!(!layout_is_bounded(state, bounds));
        state.margin.bottom = 0;
        state.size.w = -1;
        assert!(!layout_is_bounded(state, bounds));
    }
}
