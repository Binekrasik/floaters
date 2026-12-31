//! The window picker that opens above a taskbar group.
use super::{menus::last_page_start, popup_layer_spec, rounded_rect_region};
use crate::{
    app::{Shell, SurfaceRole},
    model::groups::GroupKey,
    runtime::{
        DisplayId, LayerKeyboard, ShellContext, SurfaceId, TimerAction,
        input::{KeyEvent, PointerButton, PointerEvent},
        surface_protocols::PreviewRequest,
    },
    ui::{
        layout,
        layout::{CardLayout, PopupSurface, SHADOW_MARGIN},
        panel_motion,
        panel_motion::PanelMotion,
    },
};
use floaters_ipc::{MAX_PREVIEW_CARDS, WindowAction};
use std::time::Instant;
use thornyui::{Bounds, Rect, theme::Transparency};

pub(crate) const PICKER_NAMESPACE: &str = "floaters-picker";
/// Delay before a hover opens a group's preview panel.
pub(crate) const HOVER_OPEN: std::time::Duration = std::time::Duration::from_millis(350);
/// Hover time on another taskbar button before an open picker moves to it.
pub(crate) const PICKER_SWITCH: std::time::Duration = std::time::Duration::from_millis(80);
/// Travel allowance from a taskbar button into its picker.
pub(crate) const HOVER_TRAVEL: std::time::Duration = std::time::Duration::from_millis(200);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerHit {
    Card(usize),
    Close(usize),
}

/// The window picker's state.
pub(crate) struct PickerState {
    pub(crate) display: DisplayId,
    pub(crate) group: GroupKey,
    /// Windows shown, in group order.
    pub(crate) windows: Vec<u64>,
    pub(crate) selected: usize,
    /// True when opened by a click or key press, which keeps it open and takes keyboard focus.
    pub(crate) pinned: bool,
    /// Index in `windows` of the first card shown; small outputs page through the rest.
    pub(crate) first_visible: usize,
    columns: usize,
    capacity: usize,
    /// Whether this surface carries a shadow margin and shaped blur; fixed for its lifetime.
    pub(crate) shaped: bool,
    work_area: Rect,
    /// The centre of the taskbar button the picker opened above.
    anchor_centre: u32,
    pub(crate) placement: PopupSurface,
    pub(crate) cards: Vec<CardLayout>,
    /// Identifies this picker across replacement churn; never reused.
    pub(crate) session: u64,
    pub(crate) surface: SurfaceId,
    pub(crate) pointer_inside: bool,
    pub(crate) hovered: Option<PickerHit>,
    pressed: Option<PickerHit>,
    /// The running move to another group's button, or resize after a window closed. Meanwhile
    /// `placement` covers the panel's old and new places, and the cards past `kept` fade in where
    /// they will stay.
    motion: Option<PanelMotion>,
    /// Cards shown before the running move.
    kept: usize,
}

/// Where one card is drawn while the panel moves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DrawnCard {
    /// Surface-local origin that the card's layout rectangles are relative to.
    pub(crate) origin: (u32, u32),
    /// Opacity from 0 to 1.
    pub(crate) opacity: f32,
}

impl PickerState {
    /// Whether the panel is still moving at `now`.
    pub(crate) fn is_moving(&self, now: Instant) -> bool {
        self.motion.is_some_and(|motion| motion.is_moving(now))
    }

    /// The panel as drawn at `now`, surface-local.
    pub(crate) fn panel_at(&self, now: Instant) -> Rect {
        let target = self.placement.panel;
        self.motion
            .map_or(target, |motion| motion.panel_at(target, now))
    }

    /// Where the card at `offset` in `cards` is drawn inside `panel`, the panel as drawn.
    ///
    /// Cards keep their place against the panel's top and inline-start edges, so the cards that
    /// were already shown stay put while the panel grows or shrinks at its far end. A card added
    /// by the move fades in as the panel uncovers it.
    pub(crate) fn drawn_card(&self, offset: usize, panel: Rect, rtl: bool) -> DrawnCard {
        let target = self.placement.panel;
        let x = if rtl {
            panel.right().saturating_sub(target.width)
        } else {
            panel.x
        };
        let origin = (x, panel.y);
        let added = self.motion.is_some() && offset >= self.kept;
        let opacity = match self.cards.get(offset) {
            Some(card) if added && card.card.width > 0 => {
                let left = x + card.card.x;
                let right = left + card.card.width;
                let shown = right.min(panel.right()).saturating_sub(left.max(panel.x));
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "card widths are a few hundred pixels"
                )]
                let covered = shown as f32 / card.card.width as f32;
                ((covered - 0.5) * 2.0).clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        DrawnCard { origin, opacity }
    }

    /// The window whose card is at `(x, y)`, surface-local.
    pub(crate) fn window_at(&self, x: f32, y: f32) -> Option<u64> {
        let (PickerHit::Card(index) | PickerHit::Close(index)) = self.hit(x, y)?;
        self.windows.get(index).copied()
    }

    fn hit(&self, x: f32, y: f32) -> Option<PickerHit> {
        let panel = self.placement.panel;
        if !Bounds::from(panel).contains(x, y) {
            return None;
        }
        let local_x = x - thornyui::geometry::coordinate(panel.x);
        let local_y = y - thornyui::geometry::coordinate(panel.y);
        for (offset, card) in self.cards.iter().enumerate() {
            let index = self.first_visible + offset;
            if Bounds::from(card.close).contains(local_x, local_y) {
                return Some(PickerHit::Close(index));
            }
            if Bounds::from(card.card).contains(local_x, local_y) {
                return Some(PickerHit::Card(index));
            }
        }
        None
    }
}

impl Shell {
    /// Opens or retargets the window picker for `key`'s group.
    ///
    /// `pinned` is set by clicks and keys: such a picker stays open and takes keyboard focus.
    pub(crate) fn open_picker(
        &mut self,
        display: DisplayId,
        key: GroupKey,
        pinned: bool,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(group) = self.group(display, &key).cloned() else {
            return;
        };
        if group.windows.is_empty() {
            return;
        }
        self.queue_picker_icons(display, &group, cx);
        let anchor = self
            .panels
            .get(&display)
            .and_then(|panel| {
                let index = panel
                    .groups
                    .iter()
                    .position(|candidate| candidate.key == key)?;
                panel.bar.target_of(index)
            })
            .map_or(8, |rect| rect.x + rect.width / 2);
        let shown_here = self
            .picker
            .as_ref()
            .filter(|picker| picker.display == display)
            .map(|picker| picker.group == key);
        if let Some(same_group) = shown_here {
            if !same_group {
                self.move_picker(key, group.windows, anchor, cx);
            }
            if let Some(picker) = &mut self.picker
                && pinned
                && !picker.pinned
            {
                picker.pinned = true;
                cx.set_keyboard_focus(picker.surface, true);
            }
            return;
        }
        self.close_all_menus(cx);
        self.close_picker(cx);
        self.build_picker(display, key, group.windows, 0, 0, pinned, anchor, cx);
    }

    /// Shows `key`'s windows in the open picker, moved above the button centred at `anchor`.
    ///
    /// The surface stays, so moving along the taskbar carries one picker from button to button
    /// instead of closing and reopening it.
    fn move_picker(
        &mut self,
        key: GroupKey,
        windows: Vec<u64>,
        anchor: u32,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(timer) = self.picker_hide_timer.take() {
            cx.cancel_timer(timer);
        }
        if let Some(picker) = &mut self.picker {
            picker.group = key;
        }
        let windows = windows.into_iter().take(MAX_PREVIEW_CARDS).collect();
        self.refit_picker(windows, 0, 0, anchor, cx);
    }

    /// Shows `windows` in the open picker and fits its panel to them, centred at `anchor`.
    ///
    /// For the transition the surface grows to hold both the panel's old and new places, and
    /// [`Self::settle_picker`] fits it to the new panel after. Reduced motion skips it.
    fn refit_picker(
        &mut self,
        windows: Vec<u64>,
        selected: usize,
        first_visible: usize,
        anchor: u32,
        cx: &mut ShellContext<'_>,
    ) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let animate = !self.preferences.reduced_motion;
        let output_size = self
            .picker
            .as_ref()
            .and_then(|picker| self.output_size(picker.display, cx));
        let Some(picker) = &mut self.picker else {
            return;
        };
        let now = Instant::now();
        let lay_out = |first| {
            layout::picker_layout(
                picker.work_area,
                anchor,
                &windows,
                first,
                title_row,
                direction,
            )
        };
        let mut reflowed = lay_out(first_visible);
        let last_page = last_page_start(windows.len(), reflowed.columns, reflowed.capacity);
        if first_visible > last_page {
            reflowed = lay_out(last_page);
        }
        let (output_width, output_height) =
            output_size.unwrap_or((picker.work_area.right(), picker.work_area.bottom()));
        let margin = if picker.shaped { SHADOW_MARGIN } else { 0 };
        let settled = layout::popup_surface(reflowed.panel, margin, output_width, output_height);
        if animate {
            let drawn = picker.panel_at(now);
            let (motion, covering) = PanelMotion::start(picker.placement, drawn, settled, now);
            picker.placement = covering;
            picker.motion = Some(motion);
            picker.kept = picker.cards.len();
            cx.schedule_after(
                panel_motion::DURATION,
                TimerAction::PickerSettle(picker.session),
            );
        } else {
            picker.placement = settled;
            picker.motion = None;
        }
        picker.windows = windows;
        picker.selected = selected;
        picker.first_visible = first_visible.min(last_page);
        picker.columns = reflowed.columns;
        picker.capacity = reflowed.capacity;
        picker.cards = reflowed.cards;
        picker.anchor_centre = anchor;
        picker.hovered = None;
        picker.pressed = None;
        let (surface, rect) = (picker.surface, picker.placement.surface);
        cx.place_layer(surface, rect);
        cx.mark_dirty(surface);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one picker of already-resolved inputs"
    )]
    fn build_picker(
        &mut self,
        display: DisplayId,
        key: GroupKey,
        windows: Vec<u64>,
        selected: usize,
        first_visible: usize,
        pinned: bool,
        anchor_centre: u32,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(work_area) = self.work_area(display, cx) else {
            return;
        };
        let (output_width, output_height) = self
            .output_size(display, cx)
            .unwrap_or((work_area.right(), work_area.bottom()));
        let windows: Vec<u64> = windows.into_iter().take(MAX_PREVIEW_CARDS).collect();
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let picker_layout = layout::picker_layout(
            work_area,
            anchor_centre,
            &windows,
            first_visible,
            title_row,
            direction,
        );
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        let placement =
            layout::popup_surface(picker_layout.panel, margin, output_width, output_height);
        let radius = if shaped {
            thornyui::theme::PANEL_RADIUS
        } else {
            0
        };
        let session = self.next_preview_id;
        self.next_preview_id = self.next_preview_id.saturating_add(1);
        let surface = cx.open_layer(popup_layer_spec(
            display,
            PICKER_NAMESPACE,
            placement.surface,
            LayerKeyboard::OnDemand,
            Some(rounded_rect_region(placement.panel, radius)),
            self.strings().a11y_picker.clone(),
            true,
            true,
        ));
        if pinned {
            cx.set_keyboard_focus(surface, true);
        }
        self.surface_roles
            .insert(surface, SurfaceRole::Picker(session));
        let windows_count = windows.len();
        self.picker = Some(PickerState {
            display,
            group: key,
            windows,
            selected: selected.min(windows_count.saturating_sub(1)),
            pinned,
            first_visible: first_visible.min(windows_count.saturating_sub(1)),
            columns: picker_layout.columns,
            capacity: picker_layout.capacity,
            shaped,
            work_area,
            anchor_centre,
            placement,
            cards: picker_layout.cards,
            session,
            surface,
            pointer_inside: false,
            hovered: None,
            pressed: None,
            motion: None,
            kept: 0,
        });
    }

    /// Fits the picker's surface to its panel once its move or resize has ended.
    pub(crate) fn settle_picker(&mut self, session: u64, cx: &mut ShellContext<'_>) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        if picker.session != session || picker.is_moving(Instant::now()) {
            return;
        }
        let Some(motion) = picker.motion.take() else {
            return;
        };
        picker.placement = motion.settled;
        let (surface, rect) = (picker.surface, picker.placement.surface);
        cx.place_layer(surface, rect);
    }

    /// The window images this picker's next commit should declare, in surface coordinates, for
    /// the panel as drawn at `now`.
    pub(crate) fn picker_previews(
        picker: &PickerState,
        now: Instant,
        rtl: bool,
    ) -> Vec<PreviewRequest> {
        let panel = picker.panel_at(now);
        picker
            .cards
            .iter()
            .enumerate()
            .filter(|(_, card)| !card.preview.is_empty())
            .filter_map(|(offset, card)| {
                let drawn = picker.drawn_card(offset, panel, rtl);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the opacity is clamped to 0..=1 before scaling"
                )]
                let opacity = (drawn.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                (opacity > 0).then(|| PreviewRequest {
                    window: card.window,
                    slot: Rect::new(
                        drawn.origin.0 + card.preview.x,
                        drawn.origin.1 + card.preview.y,
                        card.preview.width,
                        card.preview.height,
                    ),
                    opacity,
                })
            })
            .collect()
    }

    /// Closes the picker, ending its preview session and keyboard focus.
    pub(crate) fn close_picker(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(timer) = self.picker_hide_timer.take() {
            cx.cancel_timer(timer);
        }
        let Some(picker) = self.picker.take() else {
            return;
        };
        self.dismiss_surface(picker.surface, cx);
    }

    fn queue_picker_icons(
        &mut self,
        display: DisplayId,
        group: &crate::model::groups::TaskGroup,
        cx: &mut ShellContext<'_>,
    ) {
        let scale = self.panels.get(&display).map_or(1.0, |panel| panel.scale);
        let mut picker_icons = vec![group.icon.clone()];
        for &window_id in &group.windows {
            if let Some(target) = self.window(window_id) {
                picker_icons.push(crate::switcher::icons::window_icon(
                    target,
                    Some(&group.icon),
                ));
            }
        }
        self.queue_icons(picker_icons, layout::PICKER_ICON, scale, cx);
    }

    /// Reconciles the open picker with the current group: drops closed windows, keeps the
    /// selection where possible and closes when none remain.
    pub(crate) fn refresh_picker(&mut self, cx: &mut ShellContext<'_>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let display = picker.display;
        let key = picker.group.clone();
        let selected_window = picker.windows.get(picker.selected).copied();
        let selected_index = picker.selected;
        let first_visible = picker.first_visible;
        let pinned = picker.pinned;
        let anchor_centre = picker.anchor_centre;
        let Some(group) = self.group(display, &key).cloned() else {
            self.close_picker(cx);
            return;
        };
        if group.windows.is_empty() {
            self.close_picker(cx);
            return;
        }
        self.queue_picker_icons(display, &group, cx);
        let unchanged = self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.windows == group.windows);
        if unchanged {
            return;
        }
        let shown: Vec<u64> = group
            .windows
            .iter()
            .copied()
            .take(MAX_PREVIEW_CARDS)
            .collect();
        let selected = selected_window
            .and_then(|window| shown.iter().position(|id| *id == window))
            .unwrap_or_else(|| selected_index.min(shown.len().saturating_sub(1)));
        let only_removals = self
            .picker
            .as_ref()
            .is_some_and(|picker| shown.iter().all(|id| picker.windows.contains(id)));
        if only_removals {
            // The surface stays, so closing one window resizes the picker without reopening it.
            self.refit_picker(shown, selected, first_visible, anchor_centre, cx);
            self.picker_reveal(cx);
        } else {
            self.close_picker(cx);
            self.build_picker(
                display,
                key,
                group.windows,
                selected,
                first_visible,
                pinned,
                anchor_centre,
                cx,
            );
        }
    }

    /// Pages the cards so the selected window is among them.
    fn picker_reveal(&mut self, cx: &mut ShellContext<'_>) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let Some(picker) = &mut self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let row_start = picker.selected - picker.selected % columns;
        let first = if picker.selected < picker.first_visible {
            row_start
        } else if picker.selected >= picker.first_visible + picker.capacity {
            (row_start + columns).saturating_sub(picker.capacity)
        } else {
            return;
        };
        let reflowed = layout::picker_layout(
            picker.work_area,
            picker.anchor_centre,
            &picker.windows,
            first,
            title_row,
            direction,
        );
        picker.first_visible = first;
        picker.cards = reflowed.cards;
        cx.mark_dirty(picker.surface);
    }

    /// Schedules the hover-opened picker to close unless the pointer returns in time.
    pub(crate) fn picker_schedule_hide(&mut self, cx: &mut ShellContext<'_>) {
        if self
            .picker
            .as_ref()
            .is_none_or(|picker| picker.pinned || picker.pointer_inside)
        {
            return;
        }
        if let Some(timer) = self.picker_hide_timer.take() {
            cx.cancel_timer(timer);
        }
        self.picker_hide_timer = Some(cx.schedule_after(HOVER_TRAVEL, TimerAction::PickerHide));
    }

    fn picker_pointer(&mut self, inside: bool, cx: &mut ShellContext<'_>) {
        if let Some(picker) = &mut self.picker {
            picker.pointer_inside = inside;
        }
        if inside {
            if let Some(timer) = self.picker_hide_timer.take() {
                cx.cancel_timer(timer);
            }
        } else {
            self.picker_schedule_hide(cx);
        }
    }

    pub(crate) fn picker_pointer_event(&mut self, event: PointerEvent, cx: &mut ShellContext<'_>) {
        match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => {
                let Some(picker) = &mut self.picker else {
                    return;
                };
                let inside = Bounds::from(picker.placement.panel).contains(x, y);
                let hit = picker.hit(x, y);
                let dirty = picker.hovered != hit;
                picker.hovered = hit;
                let surface = picker.surface;
                let select = match hit {
                    Some(PickerHit::Card(index) | PickerHit::Close(index)) => Some(index),
                    None => None,
                };
                self.picker_pointer(inside, cx);
                if let Some(index) = select {
                    self.picker_select(index, cx);
                }
                if dirty {
                    cx.mark_dirty(surface);
                }
            }
            PointerEvent::Leave => {
                if let Some(picker) = &mut self.picker {
                    let surface = picker.surface;
                    if picker.hovered.take().is_some() {
                        cx.mark_dirty(surface);
                    }
                }
                self.picker_pointer(false, cx);
            }
            PointerEvent::Press {
                button: PointerButton::Left,
                x,
                y,
            } => {
                if let Some(picker) = &mut self.picker {
                    picker.pressed = picker.hit(x, y);
                }
            }
            PointerEvent::Release {
                button: PointerButton::Left,
                x,
                y,
            } => {
                let release = self.picker.as_mut().and_then(|picker| {
                    let pressed = picker.pressed.take()?;
                    (picker.hit(x, y) == Some(pressed)).then_some(pressed)
                });
                match release {
                    Some(PickerHit::Close(index)) => self.picker_close_window(index, cx),
                    Some(PickerHit::Card(index)) => self.picker_activate(index, cx),
                    None => {}
                }
            }
            PointerEvent::Scroll(scroll) => {
                if let Some(down) = scroll.down() {
                    self.picker_scroll(down, cx);
                }
            }
            _ => {}
        }
    }

    fn picker_select(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        if let Some(picker) = &mut self.picker
            && picker.selected != index
            && index < picker.windows.len()
        {
            picker.selected = index;
            let surface = picker.surface;
            self.picker_reveal(cx);
            cx.mark_dirty(surface);
        }
    }

    /// Pages the visible cards by one row from the wheel, leaving the selection alone.
    fn picker_scroll(&mut self, down: bool, cx: &mut ShellContext<'_>) {
        let title_row = self.theme.picker_title_height();
        let direction = self.locale.direction;
        let Some(picker) = &mut self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let furthest = last_page_start(picker.windows.len(), columns, picker.capacity);
        let first = if down {
            (picker.first_visible + columns).min(furthest)
        } else {
            picker.first_visible.saturating_sub(columns)
        };
        if first == picker.first_visible {
            return;
        }
        let reflowed = layout::picker_layout(
            picker.work_area,
            picker.anchor_centre,
            &picker.windows,
            first,
            title_row,
            direction,
        );
        picker.first_visible = first;
        picker.cards = reflowed.cards;
        cx.mark_dirty(picker.surface);
    }

    pub(crate) fn picker_activate(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        let Some(window) = self
            .picker
            .as_ref()
            .and_then(|p| p.windows.get(index).copied())
        else {
            return;
        };
        self.close_picker(cx);
        // A window that disappeared stays dismissed; the compositor refuses unknown IDs.
        if self.window(window).is_some() {
            self.window_action(WindowAction::Activate, Some(window), cx);
        }
    }

    pub(crate) fn picker_close_window(&mut self, index: usize, cx: &mut ShellContext<'_>) {
        let Some(window) = self
            .picker
            .as_ref()
            .and_then(|p| p.windows.get(index).copied())
        else {
            return;
        };
        self.window_action(WindowAction::Close, Some(window), cx);
    }

    pub(crate) fn picker_key(&mut self, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let columns = picker.columns.max(1);
        let last = picker.windows.len().saturating_sub(1);
        let selected = picker.selected;
        let previous = selected.saturating_sub(1);
        let next = (selected + 1).min(last);
        // Cards run in reading order, so the arrows follow it.
        let (left, right) = if self.theme.is_rtl() {
            (next, previous)
        } else {
            (previous, next)
        };
        match event.key {
            "escape" => self.close_picker(cx),
            "left" => self.picker_select(left, cx),
            "right" => self.picker_select(right, cx),
            "up" => self.picker_select(selected.saturating_sub(columns), cx),
            "down" => self.picker_select((selected + columns).min(last), cx),
            "home" => self.picker_select(0, cx),
            "end" => self.picker_select(last, cx),
            "enter" => self.picker_activate(selected, cx),
            "delete" => self.picker_close_window(selected, cx),
            _ => {}
        }
    }
}
