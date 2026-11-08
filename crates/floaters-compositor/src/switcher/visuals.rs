//! Live, rounded window thumbnails over the shell overlay, the backdrop beneath it, and the state
//! the shell draws the rest of the panel from.
//!
//! The compositor keeps thumbnails and the panel blur because only it can sample client images and
//! the desktop behind them. Without a usable overlay, selection stays visible through a plain tint
//! behind the selected card.
use super::{
    Hit, Session, WindowSwitcher,
    chrome::{ChromeSync, CommittedContent, Decision},
    layout::{self, Layout},
    thumbnail::RoundedPreview,
};
use crate::{
    animations::{MotionElement, VisualRect},
    layers::Layer,
    protocol::ManagedWindow,
    scene::{SceneElement, SurfaceBuffer, retain_buffers, surface_elements},
};
use floaters_core::{OutputId, Rect, WindowId, WindowManager};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::element::{
        Element, Id, Kind,
        solid::{SolidColorBuffer, SolidColorRenderElement},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Physical, Point, Rectangle},
};
use std::{
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    time::Instant,
};

/// Selection tint shown behind the selected card while no shell overlay is usable.
const FALLBACK_SELECTION: [f32; 4] = [0.149, 0.149, 0.149, 0.149];
/// Layouts remembered per session. Enough for the shell to catch up across several page turns.
const MAX_KNOWN_LAYOUTS: usize = 16;

pub(super) struct Visuals {
    preview_ids: HashMap<(WindowId, Id), Id>,
    selection: SolidColorBuffer,
    sync: ChromeSync,
    /// Layouts this session has drawn, oldest first, each with its chrome identity.
    known_layouts: VecDeque<(u64, Layout)>,
    /// The layout on screen, which pointer hits follow.
    drawn: Option<Layout>,
    /// Whether the frame just built changed `drawn`, so a stationary pointer's target is stale.
    drawn_changed: bool,
    /// Panel of the frame just built, for the backdrop drawn beneath it.
    visible_panel: Option<Rect>,
    /// The overlay the frame just built drew, whose frame callback the scene answers.
    drawn_overlay: Option<WlSurface>,
}

impl Default for Visuals {
    fn default() -> Self {
        Self {
            preview_ids: HashMap::new(),
            selection: SolidColorBuffer::new((1, 1), FALLBACK_SELECTION),
            sync: ChromeSync::default(),
            known_layouts: VecDeque::new(),
            drawn: None,
            drawn_changed: false,
            visible_panel: None,
            drawn_overlay: None,
        }
    }
}

impl Visuals {
    pub(super) fn clear(&mut self) {
        self.preview_ids.clear();
        self.sync.reset();
        self.known_layouts.clear();
        self.drawn = None;
        self.drawn_changed = false;
        self.visible_panel = None;
        self.drawn_overlay = None;
    }

    pub(super) fn drawn_overlay(&self) -> Option<&WlSurface> {
        self.drawn_overlay.as_ref()
    }

    pub(super) fn chrome_waiting(&self) -> bool {
        self.sync.waiting()
    }

    /// The layout the last frame drew, once a frame has drawn this session.
    pub(super) fn drawn_layout(&self) -> Option<&Layout> {
        self.drawn.as_ref()
    }

    /// Whether a frame changed the layout on screen since the last call.
    pub(super) fn take_drawn_changed(&mut self) -> bool {
        std::mem::take(&mut self.drawn_changed)
    }

    /// Records `layout` as drawable for buffers naming `chrome`.
    fn remember_layout(&mut self, chrome: u64, layout: &Layout) {
        if let Some(index) = self
            .known_layouts
            .iter()
            .position(|(known, _)| *known == chrome)
        {
            let entry = self.known_layouts.remove(index).expect("index just found");
            self.known_layouts.push_back(entry);
            return;
        }
        if self.known_layouts.len() == MAX_KNOWN_LAYOUTS {
            self.known_layouts.pop_front();
        }
        self.known_layouts.push_back((chrome, layout.clone()));
    }

    fn layout_for(&self, chrome: Option<u64>) -> Option<&Layout> {
        let chrome = chrome?;
        self.known_layouts
            .iter()
            .find_map(|(known, layout)| (*known == chrome).then_some(layout))
    }
}

/// The rectangle of `window` that its preview shows, matching what the scene last drew for it.
fn preview_source(
    policy: &WindowManager,
    window: &floaters_core::Window,
    managed: &ManagedWindow,
) -> Rect {
    if policy.is_visible(window.id())
        && let Some(rect) = managed.snapshot.rect
    {
        rect
    } else {
        window.geometry()
    }
}

/// Converts `rect` to `[x, y, width, height]` relative to `area`, when it fits.
fn output_local(rect: Rect, area: Rect) -> Option<[u32; 4]> {
    Some([
        u32::try_from(rect.x().checked_sub(area.x())?).ok()?,
        u32::try_from(rect.y().checked_sub(area.y())?).ok()?,
        rect.width(),
        rect.height(),
    ])
}

impl WindowSwitcher {
    /// The panel region to blur for the frame [`elements`](Self::elements) just built.
    pub(crate) fn backdrop(
        &self,
        output: OutputId,
        origin: (i32, i32),
    ) -> Option<(Rectangle<i32, Physical>, f32)> {
        if self.session.as_ref()?.output != output {
            return None;
        }
        let panel = self.visuals.visible_panel?;
        Some((
            Rectangle::new(
                (
                    panel.x().checked_sub(origin.0)?,
                    panel.y().checked_sub(origin.1)?,
                )
                    .into(),
                (
                    i32::try_from(panel.width()).ok()?,
                    i32::try_from(panel.height()).ok()?,
                )
                    .into(),
            ),
            layout::PANEL_RADIUS,
        ))
    }

    /// The open session as published to the shell, with geometry relative to its output.
    pub(crate) fn snapshot(
        &self,
        policy: &WindowManager,
        windows: &HashMap<WindowId, ManagedWindow>,
    ) -> Option<floaters_ipc::Switcher> {
        describe(self.session.as_ref()?, policy, windows)
    }

    /// The session the next Alt+Tab would open, for the shell to draw ahead of time.
    ///
    /// `None` while a session is open, or while animations change preview shapes every frame.
    pub(crate) fn upcoming(
        &self,
        policy: &WindowManager,
        windows: &HashMap<WindowId, ManagedWindow>,
        animating: bool,
    ) -> Option<floaters_ipc::Switcher> {
        self.forecast(policy, windows, animating, false)
    }

    /// The session the next Alt+Shift+Tab would open, under the same conditions as
    /// [`upcoming`](Self::upcoming).
    pub(crate) fn upcoming_reverse(
        &self,
        policy: &WindowManager,
        windows: &HashMap<WindowId, ManagedWindow>,
        animating: bool,
    ) -> Option<floaters_ipc::Switcher> {
        self.forecast(policy, windows, animating, true)
    }

    fn forecast(
        &self,
        policy: &WindowManager,
        windows: &HashMap<WindowId, ManagedWindow>,
        animating: bool,
        backwards: bool,
    ) -> Option<floaters_ipc::Switcher> {
        if self.is_open() || animating {
            return None;
        }
        let mut session = Session::opening(policy, backwards)?;
        session.advance(backwards, 1);
        describe(&session, policy, windows)
    }

    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        policy: &WindowManager,
        windows: &mut HashMap<WindowId, ManagedWindow>,
        layers: &[Layer],
        output: OutputId,
        origin: (i32, i32),
    ) -> (Vec<SceneElement>, Vec<WlSurface>, Vec<SurfaceBuffer>) {
        let mut elements = Vec::new();
        let mut surfaces = Vec::new();
        let mut buffers = Vec::new();
        let Some(session) = &self.session else {
            return (elements, surfaces, buffers);
        };
        if session.output != output {
            return (elements, surfaces, buffers);
        }
        let selected = session.selected;
        let overlays: Vec<&Layer> = layers
            .iter()
            .filter(|layer| layer.output == output && layer.is_switcher_overlay())
            .collect();
        let contents: Vec<_> = overlays.iter().map(|layer| layer.content()).collect();
        let Some(plan) = plan_frame(&mut self.visuals, session, &contents, policy, windows) else {
            return (elements, surfaces, buffers);
        };
        let overlay = plan.drawn_overlay().map(|index| overlays[index]);
        let layout = plan.layout;
        let mut previous_ids = std::mem::take(&mut self.visuals.preview_ids);
        for card in &layout.cards {
            let Some(window) = policy.window(card.id) else {
                continue;
            };
            let Some(managed) = windows.get_mut(&card.id) else {
                continue;
            };
            let generated;
            let snapshot = if managed.snapshot.rect.is_some() && policy.is_visible(card.id) {
                &managed.snapshot
            } else {
                generated =
                    crate::scene::window_snapshot(renderer, managed, window, None, false, None);
                &generated
            };
            let source = snapshot.rect.expect("live snapshot bounds");
            let target = fit(source, card.preview)
                .rounded_rect()
                .expect("preview fits inside the panel");
            let crop = Rectangle::new(
                (target.x() - origin.0, target.y() - origin.1).into(),
                (
                    i32::try_from(target.width()).expect("bounded preview width"),
                    i32::try_from(target.height()).expect("bounded preview height"),
                )
                    .into(),
            );
            for element in &snapshot.elements {
                let key = (card.id, element.id().clone());
                let id = previous_ids.remove(&key).unwrap_or_else(Id::new);
                self.visuals.preview_ids.insert(key, id.clone());
                let element =
                    MotionElement::new(std::rc::Rc::clone(element), source, target.into(), origin)
                        .with_id(id);
                if let Some(element) = RoundedPreview::new(element, crop) {
                    elements.push(element.into());
                }
            }
            buffers.extend(snapshot.buffers.iter().cloned());
            surfaces.push(managed.surface.wl_surface().clone());
        }
        if let Some(overlay) = overlay {
            self.visuals.drawn_overlay = Some(overlay.surface.wl_surface().clone());
            // The generic layer pass skips the overlay; it sits between the backdrop and previews.
            elements.extend(surface_elements(
                renderer,
                overlay.surface.wl_surface(),
                overlay.location - Point::from(origin),
                (1.0, 1.0),
                Kind::Unspecified,
            ));
            retain_buffers(overlay.surface.wl_surface(), &mut buffers);
            surfaces.push(overlay.surface.wl_surface().clone());
        } else if let Some(card) = layout.cards.iter().find(|card| card.id == selected)
            && let (Ok(width), Ok(height)) = (
                i32::try_from(card.rect.width()),
                i32::try_from(card.rect.height()),
            )
        {
            self.visuals
                .selection
                .update((width, height), FALLBACK_SELECTION);
            elements.push(
                SolidColorRenderElement::from_buffer(
                    &self.visuals.selection,
                    (card.rect.x() - origin.0, card.rect.y() - origin.1),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into(),
            );
        }
        (elements, surfaces, buffers)
    }

    /// Plans a frame without a renderer, for tests of the overlay decision. `overlays` holds what
    /// each mapped overlay's buffer shows; the result names the overlay the frame would draw.
    #[cfg(test)]
    pub(crate) fn plan_frame_for_test(
        &mut self,
        overlays: &[Option<CommittedContent>],
        policy: &WindowManager,
        windows: &HashMap<WindowId, ManagedWindow>,
    ) -> Option<(Decision, Option<usize>)> {
        let session = self.session.as_ref()?;
        plan_frame(&mut self.visuals, session, overlays, policy, windows)
            .map(|plan| (plan.decision, plan.drawn_overlay()))
    }

    /// Hit-tests the screen as a real pointer event would, for tests of held layouts.
    #[cfg(test)]
    pub(crate) fn visible_card_for_test(
        &self,
        policy: &WindowManager,
        point: Point<f64, smithay::utils::Logical>,
    ) -> Option<WindowId> {
        match self.visible_hit(policy, point)? {
            Hit::Window(id) | Hit::Close(id) => Some(id),
            Hit::Outside => None,
        }
    }
}

/// What a frame draws: its layout, how the chosen overlay fits it, and that overlay, by index.
struct FramePlan {
    layout: Layout,
    decision: Decision,
    overlay: Option<usize>,
}

impl FramePlan {
    /// The overlay to draw; a bare frame draws none, whichever one fit best.
    fn drawn_overlay(&self) -> Option<usize> {
        self.overlay.filter(|_| self.decision != Decision::Bare)
    }
}

/// The overlay whose buffer best fits the session: the exact state first, then this layout with a
/// trailing highlight, then a layout the session drew. The newest commit wins within a tier.
fn best_overlay(
    visuals: &Visuals,
    overlays: &[Option<CommittedContent>],
    chrome: u64,
    selected: u64,
) -> Option<usize> {
    let rank = |content: &CommittedContent| {
        let tier = match (
            content.chrome == Some(chrome),
            content.selected == Some(selected),
        ) {
            (true, true) => 3,
            (true, false) => 2,
            (false, _) if visuals.layout_for(content.chrome).is_some() => 1,
            (false, _) => 0,
        };
        (tier, content.at)
    };
    overlays
        .iter()
        .enumerate()
        .max_by_key(|(_, content)| content.as_ref().map(rank))
        .map(|(index, _)| index)
}

/// Picks this frame's overlay and layout, and records what the frame shows.
///
/// A held frame draws the layout the overlay's buffer names, so its cards, previews and chrome
/// agree. When no buffer names a layout this session drew, the frame goes without an overlay
/// instead of pairing one with previews that do not match.
fn plan_frame(
    visuals: &mut Visuals,
    session: &Session,
    overlays: &[Option<CommittedContent>],
    policy: &WindowManager,
    windows: &HashMap<WindowId, ManagedWindow>,
) -> Option<FramePlan> {
    visuals.visible_panel = None;
    visuals.drawn_overlay = None;
    let current = session.layout(policy)?;
    let published = describe(session, policy, windows);
    if let Some(published) = &published {
        visuals.remember_layout(published.chrome, &current);
    }
    let now = Instant::now();
    let chosen = published.as_ref().and_then(|published| {
        best_overlay(visuals, overlays, published.chrome, published.selected)
    });
    let content = chosen.and_then(|index| overlays[index].as_ref());
    let decision = if let (Some(_), Some(published)) = (chosen, &published) {
        visuals
            .sync
            .frame(content, published.chrome, published.selected, now)
    } else {
        visuals.sync.reset();
        Decision::Bare
    };
    let held_layout = (decision == Decision::Held)
        .then(|| visuals.layout_for(content.and_then(|content| content.chrome)))
        .flatten()
        .cloned();
    let (layout, decision) = match (decision, held_layout) {
        (Decision::Held, Some(layout)) => (layout, Decision::Held),
        (Decision::Held, None) | (Decision::Bare, _) => (current, Decision::Bare),
        (Decision::Shown, _) => (current, Decision::Shown),
    };
    trace_frame(
        session,
        !overlays.is_empty(),
        content,
        published.as_ref(),
        decision,
        now,
    );
    visuals.visible_panel = Some(layout.panel);
    if visuals.drawn.as_ref() != Some(&layout) {
        visuals.drawn = Some(layout.clone());
        visuals.drawn_changed = true;
    }
    Some(FramePlan {
        layout,
        overlay: chosen,
        decision,
    })
}

/// Records each session frame for the timing checks in `scripts/alt-tab-smoke.py`.
fn trace_frame(
    session: &Session,
    overlay_mapped: bool,
    content: Option<&CommittedContent>,
    published: Option<&floaters_ipc::Switcher>,
    decision: Decision,
    now: Instant,
) {
    let chrome_current = published
        .zip(content)
        .is_some_and(|(session, content)| content.chrome == Some(session.chrome));
    let selection_current = published
        .zip(content)
        .is_some_and(|(session, content)| content.selected == Some(session.selected));
    tracing::debug!(
        target: "floaters::switcher_chrome",
        ?decision,
        overlay_mapped,
        chrome_current,
        selection_current,
        since_open_us = now.duration_since(session.opened_at).as_micros(),
        since_selection_us = now.duration_since(session.selected_at).as_micros(),
    );
}

/// The session as the shell draws it, with geometry relative to its output.
fn describe(
    session: &Session,
    policy: &WindowManager,
    windows: &HashMap<WindowId, ManagedWindow>,
) -> Option<floaters_ipc::Switcher> {
    let area = policy.output_bounds(session.output)?;
    let layout = session.layout(policy)?;
    let external = |id| {
        windows
            .get(&id)
            .map(|window: &ManagedWindow| window.external_id)
    };
    let panel = output_local(layout.panel, area)?;
    let close_hover = match session.hover {
        Some(Hit::Close(id)) => external(id),
        _ => None,
    };
    let mut chrome = DefaultHasher::new();
    (session.output.0, panel, &layout.page, close_hover).hash(&mut chrome);
    let cards = layout
        .cards
        .iter()
        .filter_map(|card| {
            let window = policy.window(card.id)?;
            let managed = windows.get(&card.id)?;
            let preview =
                fit(preview_source(policy, window, managed), card.preview).rounded_rect()?;
            let card_description = floaters_ipc::SwitcherCard {
                window: managed.external_id,
                geometry: output_local(card.rect, area)?,
                close: output_local(card.close, area)?,
                preview: output_local(preview, area)?,
            };
            (
                &card_description.geometry,
                &card_description.close,
                &card_description.preview,
                card_description.window,
                managed.surface.metadata(),
            )
                .hash(&mut chrome);
            Some(card_description)
        })
        .collect();
    Some(floaters_ipc::Switcher {
        output: session.output.0,
        chrome: chrome.finish(),
        selected: external(session.selected)?,
        close_hover,
        panel,
        page: layout.page,
        cards,
    })
}

fn fit(source: Rect, target: Rect) -> VisualRect {
    let scale = (f64::from(target.width()) / f64::from(source.width()))
        .min(f64::from(target.height()) / f64::from(source.height()));
    let w = f64::from(source.width()) * scale;
    let h = f64::from(source.height()) * scale;
    VisualRect {
        x: f64::from(target.x()) + (f64::from(target.width()) - w) / 2.0,
        y: f64::from(target.y()) + (f64::from(target.height()) - h) / 2.0,
        w,
        h,
        opacity: 1.0,
    }
}
