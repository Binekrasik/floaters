//! Single-owner window placement, stacking, focus and output migration.

use crate::{
    MAX_OUTPUTS, MAX_WINDOWS, PolicyError, Rect, ResizeEdge, SizeConstraints,
    tiles::{Split, Splits, split_of},
    workspaces::{WorkspaceId, Workspaces},
};
use std::collections::BTreeMap;

/// How far each cascaded new window sits below and right of the previous one, about one title
/// bar, in logical pixels.
pub const CASCADE_STEP: u32 = 32;

/// Output identity supplied by the platform backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OutputId(pub u32);
/// Generational identity, opaque to protocol clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId {
    slot: usize,
    generation: u64,
}
/// A half or quarter work-area placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Snap {
    /// The first half: the left half of a landscape work area, the top half of a portrait one.
    Left,
    /// The second half: the right half of a landscape work area, the bottom half of a portrait one.
    Right,
    /// Upper left quarter.
    TopLeft,
    /// Upper right quarter.
    TopRight,
    /// Lower left quarter.
    BottomLeft,
    /// Lower right quarter.
    BottomRight,
}
/// Placement remains independent from minimization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// User-positioned rectangle.
    Floating,
    /// Full output work area.
    Maximized,
    /// Half or quarter work area.
    Snapped(Snap),
    /// Entire output, including any reserved work-area margins.
    Fullscreen,
}
/// Managed window policy state.
#[derive(Debug, Clone)]
pub struct Window {
    pub(crate) id: WindowId,
    pub(crate) output: OutputId,
    pub(crate) workspace: WorkspaceId,
    pub(crate) geometry: Rect,
    restore_geometry: Rect,
    pub(crate) placement: Placement,
    pub(crate) fullscreen_restore: Placement,
    minimized: bool,
    always_on_top: bool,
    unsized_restore: bool,
    parent: Option<WindowId>,
    pub(crate) size_constraints: SizeConstraints,
}
impl Window {
    /// Stable handle until removal.
    pub fn id(&self) -> WindowId {
        self.id
    }
    /// Assigned output, which may be disconnected during headless operation.
    pub fn output(&self) -> OutputId {
        self.output
    }
    /// Assigned workspace.
    pub fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
    /// Current target geometry, independent of effects.
    pub fn geometry(&self) -> Rect {
        self.geometry
    }
    /// The floating geometry the window has, or returns to from another placement.
    pub fn restore_geometry(&self) -> Rect {
        self.restore_geometry
    }
    /// Current placement.
    pub fn placement(&self) -> Placement {
        self.placement
    }
    /// Client limits used for interactive floating geometry.
    pub fn size_constraints(&self) -> SizeConstraints {
        self.size_constraints
    }
    /// Whether the window is minimized.
    pub fn minimized(&self) -> bool {
        self.minimized
    }
    /// Whether the window stacks above every window without this flag.
    pub fn always_on_top(&self) -> bool {
        self.always_on_top
    }
    /// The window this one is a dialog or tool window of.
    pub fn parent(&self) -> Option<WindowId> {
        self.parent
    }
    /// Whether `restore_geometry` is a placeholder made up because the window opened maximized
    /// or fullscreen, so the client should pick its own floating size on restore.
    pub fn unsized_restore(&self) -> bool {
        self.unsized_restore
    }
}
#[derive(Debug, Clone, Copy)]
pub(crate) struct Output {
    bounds: Rect,
    pub(crate) work_area: Rect,
}

#[derive(Debug)]
pub(crate) struct Slot {
    generation: u64,
    pub(crate) window: Option<Window>,
}

/// Owns policy state. Stacking order is bottom to top, with always-on-top windows in a band
/// above the rest; focus never waits for animation.
///
/// A window stacks above its parent and shares its band. Applications ignore input, even close
/// requests, on a window whose modal dialog is open, so a dialog must never end up hidden behind
/// the window it blocks.
#[derive(Debug)]
pub struct WindowManager {
    pub(crate) slots: Vec<Slot>,
    stack: Vec<WindowId>,
    pub(crate) outputs: BTreeMap<OutputId, Output>,
    pub(crate) splits: Splits,
    pub(crate) workspaces: Workspaces,
    pub(crate) focused: Option<WindowId>,
    limit: usize,
}
impl WindowManager {
    /// Bounds capacity to [`MAX_WINDOWS`]; zero disables window admission.
    pub fn new(window_limit: usize) -> Self {
        Self {
            slots: Vec::new(),
            stack: Vec::new(),
            outputs: BTreeMap::new(),
            splits: Splits::new(),
            workspaces: Workspaces::new(),
            focused: None,
            limit: window_limit.min(MAX_WINDOWS),
        }
    }
    /// Registers an output whose entire bounds are available for normal windows.
    /// Detached windows migrate to this output and retain their placement.
    ///
    /// # Errors
    /// Returns [`PolicyError::Capacity`] when adding more than [`MAX_OUTPUTS`].
    pub fn add_output(&mut self, id: OutputId, bounds: Rect) -> Result<(), PolicyError> {
        self.add_output_with_work_area(id, bounds, bounds)
    }
    /// Registers output bounds and its reserved work area, then reapplies placement.
    /// Detached windows migrate to this output when no assigned output is active.
    ///
    /// # Errors
    /// Returns [`PolicyError::InvalidGeometry`] when the work area exceeds the bounds,
    /// or [`PolicyError::Capacity`] when adding more than [`MAX_OUTPUTS`].
    pub fn add_output_with_work_area(
        &mut self,
        id: OutputId,
        bounds: Rect,
        work_area: Rect,
    ) -> Result<(), PolicyError> {
        if work_area.constrained_to(bounds) != work_area {
            return Err(PolicyError::InvalidGeometry);
        }
        if !self.outputs.contains_key(&id) && self.outputs.len() == MAX_OUTPUTS {
            return Err(PolicyError::Capacity);
        }
        let output = Output { bounds, work_area };
        self.outputs.insert(id, output);
        for slot in &mut self.slots {
            if let Some(window) = &mut slot.window
                && (window.output == id || !self.outputs.contains_key(&window.output))
            {
                window.output = id;
                let split = split_of(&self.splits, id, window.workspace);
                Self::fit(window, output, split);
            }
        }
        self.splits
            .retain(|(output, _), _| self.outputs.contains_key(output));
        self.repair_focus();
        Ok(())
    }
    /// Moves or resizes a registered output. Windows assigned to it keep their position relative
    /// to the output's origin, then fit the new work area as [`Self::add_output_with_work_area`]
    /// fits them.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownOutput`] for an unregistered output and the errors of
    /// [`Self::add_output_with_work_area`].
    pub fn move_output(
        &mut self,
        id: OutputId,
        bounds: Rect,
        work_area: Rect,
    ) -> Result<(), PolicyError> {
        let old = self
            .outputs
            .get(&id)
            .ok_or(PolicyError::UnknownOutput)?
            .bounds;
        if work_area.constrained_to(bounds) != work_area {
            return Err(PolicyError::InvalidGeometry);
        }
        let dx = i64::from(bounds.x()) - i64::from(old.x());
        let dy = i64::from(bounds.y()) - i64::from(old.y());
        for slot in &mut self.slots {
            if let Some(window) = &mut slot.window
                && window.output == id
            {
                window.restore_geometry =
                    translated(window.restore_geometry, dx, dy).unwrap_or(window.restore_geometry);
            }
        }
        self.add_output_with_work_area(id, bounds, work_area)
    }
    /// Registered outputs in identity order.
    pub fn outputs(&self) -> impl Iterator<Item = OutputId> + '_ {
        self.outputs.keys().copied()
    }
    /// Current work area of an output, excluding reserved margins.
    pub fn work_area(&self, output: OutputId) -> Option<Rect> {
        self.outputs.get(&output).map(|output| output.work_area)
    }
    /// Entire current output bounds, including reserved margins.
    pub fn output_bounds(&self, output: OutputId) -> Option<Rect> {
        self.outputs.get(&output).map(|output| output.bounds)
    }
    /// Current keyboard focus.
    pub fn focused(&self) -> Option<WindowId> {
        self.focused
    }
    /// Iterates windows bottom to top, including minimized and inactive windows.
    pub fn windows(&self) -> impl DoubleEndedIterator<Item = &Window> {
        self.stack.iter().filter_map(|id| self.window(*id))
    }
    /// Resolves a handle only when its generation matches.
    pub fn window(&self, id: WindowId) -> Option<&Window> {
        self.slots
            .get(id.slot)
            .filter(|slot| slot.generation == id.generation)?
            .window
            .as_ref()
    }
    pub(crate) fn window_mut(&mut self, id: WindowId) -> Result<&mut Window, PolicyError> {
        self.slots
            .get_mut(id.slot)
            .filter(|slot| slot.generation == id.generation)
            .and_then(|slot| slot.window.as_mut())
            .ok_or(PolicyError::UnknownWindow)
    }
    /// Whether the window participates in the current scene and hit testing.
    pub fn is_visible(&self, id: WindowId) -> bool {
        self.window(id).is_some_and(|w| {
            !w.minimized && w.workspace == self.workspace() && self.outputs.contains_key(&w.output)
        })
    }
    /// The output at the desktop origin, or the first output when none is there.
    pub fn primary_output(&self) -> Option<OutputId> {
        self.outputs
            .iter()
            .find(|(_, output)| output.bounds.x() == 0 && output.bounds.y() == 0)
            .or_else(|| self.outputs.iter().next())
            .map(|(&id, _)| id)
    }
    /// Where a new window of this size opens: centred in the [primary
    /// output](Self::primary_output)'s work area, shrunk to fit it. While a visible floating window
    /// on that output already has its centre or its top-left corner within half a
    /// [`CASCADE_STEP`] of the spot's, the new window moves one step down and right. Corners
    /// matter because many clients resize right after they open, which moves their centre off
    /// the spot they took. When every step that stays inside the work area is taken, windows
    /// wrap back along the cascade.
    /// `None` without outputs.
    pub fn new_window_geometry(&self, width: u32, height: u32) -> Option<(OutputId, Rect)> {
        let id = self.primary_output()?;
        let area = self.outputs[&id].work_area;
        let width = width.clamp(1, area.width());
        let height = height.clamp(1, area.height());
        let spare_x = i64::from(area.width() - width);
        let spare_y = i64::from(area.height() - height);
        let x = i64::from(area.x()) + spare_x / 2;
        let y = i64::from(area.y()) + spare_y / 2;
        let step = i64::from(CASCADE_STEP);
        let steps = ((spare_x - spare_x / 2) / step).min((spare_y - spare_y / 2) / step) + 1;
        // Doubled centres stay integral; half a step in real pixels is one step doubled.
        let centre = |x: i64, y: i64| (2 * x + i64::from(width), 2 * y + i64::from(height));
        let taken: Vec<_> = self
            .windows()
            .filter(|w| {
                w.output == id && w.placement == Placement::Floating && self.is_visible(w.id)
            })
            .flat_map(|w| {
                let (x, y) = (i64::from(w.geometry.x()), i64::from(w.geometry.y()));
                [
                    (
                        2 * x + i64::from(w.geometry.width()),
                        2 * y + i64::from(w.geometry.height()),
                    ),
                    (2 * x + i64::from(width), 2 * y + i64::from(height)),
                ]
            })
            .collect();
        // A window's corner counts as the centre a new window would have with its corner there.
        // Spots are two steps apart in doubled coordinates, so each window blocks at most two and
        // the search ends within `2 * windows + 1` spots.
        let free = (0..steps).find(|k| {
            let (cx, cy) = centre(x + k * step, y + k * step);
            !taken
                .iter()
                .any(|&(tx, ty)| (tx - cx).abs() < step && (ty - cy).abs() < step)
        });
        let k = free.unwrap_or_else(|| i64::try_from(taken.len() / 2).unwrap_or(0) % steps);
        let x = i32::try_from(x + k * step).ok()?;
        let y = i32::try_from(y + k * step).ok()?;
        Some((id, Rect::new(x, y, width, height).ok()?))
    }
    /// Admits a window, constrains it to its output and focuses it when visible.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownOutput`] or [`PolicyError::Capacity`].
    #[expect(clippy::missing_panics_doc, reason = "slot is inserted before lookup")]
    pub fn create_window(
        &mut self,
        output: OutputId,
        workspace: WorkspaceId,
        geometry: Rect,
    ) -> Result<WindowId, PolicyError> {
        let area = self.work_area(output).ok_or(PolicyError::UnknownOutput)?;
        if self.stack.len() >= self.limit {
            return Err(PolicyError::Capacity);
        }
        let slot = self
            .slots
            .iter()
            .position(|s| s.window.is_none() && s.generation < u64::MAX)
            .unwrap_or(self.slots.len());
        if slot == self.slots.len() {
            if self.slots.len() >= self.limit {
                return Err(PolicyError::Capacity);
            }
            self.slots.push(Slot {
                generation: 0,
                window: None,
            });
        }
        let entry = self.slots.get_mut(slot).expect("slot allocated above");
        let id = WindowId {
            slot,
            generation: entry.generation,
        };
        let geometry = geometry.constrained_to(area);
        entry.window = Some(Window {
            id,
            output,
            workspace,
            geometry,
            restore_geometry: geometry,
            placement: Placement::Floating,
            fullscreen_restore: Placement::Floating,
            minimized: false,
            always_on_top: false,
            unsized_restore: false,
            parent: None,
            size_constraints: SizeConstraints::default(),
        });
        self.stack.push(id);
        self.sort_bands();
        self.workspace_gained_window(workspace);
        if workspace == self.workspace() {
            self.focused = Some(id);
        }
        Ok(id)
    }
    /// Removes a window and invalidates its handle. Its children become children of its parent,
    /// which takes over the focus if the window had it.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles.
    #[expect(
        clippy::missing_panics_doc,
        reason = "window lookup validates the slot immediately above"
    )]
    pub fn remove_window(&mut self, id: WindowId) -> Result<(), PolicyError> {
        let window = self.window_mut(id)?;
        let (parent, workspace) = (window.parent, window.workspace);
        let slot = self.slots.get_mut(id.slot).expect("validated slot");
        slot.window = None;
        slot.generation = slot.generation.saturating_add(1);
        self.stack.retain(|candidate| *candidate != id);
        for slot in &mut self.slots {
            if let Some(window) = &mut slot.window
                && window.parent == Some(id)
            {
                window.parent = parent;
            }
        }
        self.sort_bands();
        if self.focused == Some(id) && parent.is_some() {
            self.focused = parent;
        }
        self.repair_focus();
        self.workspace_lost_window(workspace);
        Ok(())
    }
    /// Makes `id` a dialog or tool window of `parent`, or a window of its own.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles and [`PolicyError::ParentCycle`]
    /// when `parent` is `id` or one of its descendants.
    pub fn set_parent(
        &mut self,
        id: WindowId,
        parent: Option<WindowId>,
    ) -> Result<(), PolicyError> {
        if let Some(parent) = parent {
            self.window(parent).ok_or(PolicyError::UnknownWindow)?;
            if self.lineage(parent).any(|ancestor| ancestor == id) {
                return Err(PolicyError::ParentCycle);
            }
        }
        self.window_mut(id)?.parent = parent;
        let position = |id| self.stack.iter().position(|candidate| *candidate == id);
        if let Some(parent) = parent
            && position(id) < position(parent)
        {
            let family = self.take_family(id);
            let above = self
                .stack
                .iter()
                .position(|candidate| *candidate == parent)
                .map_or(self.stack.len(), |index| index + 1);
            self.stack.splice(above..above, family);
        }
        self.sort_bands();
        Ok(())
    }
    /// `id` and its ancestors, nearest first. [`Self::set_parent`] keeps the chain free of cycles.
    pub(crate) fn lineage(&self, id: WindowId) -> impl Iterator<Item = WindowId> + '_ {
        std::iter::successors(Some(id), |id| self.window(*id)?.parent)
    }
    /// `id` and its descendants in stacking order.
    pub(crate) fn family(&self, id: WindowId) -> Vec<WindowId> {
        self.stack
            .iter()
            .copied()
            .filter(|candidate| self.lineage(*candidate).any(|ancestor| ancestor == id))
            .collect()
    }
    /// Removes the [family](Self::family) of `id` from the stack for reinsertion elsewhere.
    fn take_family(&mut self, id: WindowId) -> Vec<WindowId> {
        let family = self.family(id);
        self.stack.retain(|candidate| !family.contains(candidate));
        family
    }
    /// Lifts always-on-top windows and their descendants above the rest. Both bands keep their
    /// order, so children stay above their parents.
    fn sort_bands(&mut self) {
        let mut stack = std::mem::take(&mut self.stack);
        stack.sort_by_cached_key(|id| {
            self.lineage(*id)
                .any(|id| self.window(id).is_some_and(|window| window.always_on_top))
        });
        self.stack = stack;
    }
    /// Raises and focuses a window, restoring it from minimized state and selecting its workspace.
    /// Its ancestors and descendants come back from minimized state and rise with it.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles or [`PolicyError::UnknownOutput`]
    /// while the assigned output is disconnected.
    pub fn focus(&mut self, id: WindowId) -> Result<(), PolicyError> {
        let output = self.window(id).ok_or(PolicyError::UnknownWindow)?.output;
        if !self.outputs.contains_key(&output) {
            return Err(PolicyError::UnknownOutput);
        }
        let workspace = self.window_mut(id)?.workspace;
        self.enter_workspace(workspace);
        for relative in self.lineage(id).chain(self.family(id)).collect::<Vec<_>>() {
            self.window_mut(relative)?.minimized = false;
        }
        self.raise(id);
        self.focused = Some(id);
        Ok(())
    }
    /// Keeps a window above every window without the flag, or returns it to the normal band.
    /// Either way it ends on top of its band, as if it had just been raised.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles.
    pub fn set_always_on_top(&mut self, id: WindowId, on: bool) -> Result<(), PolicyError> {
        self.window_mut(id)?.always_on_top = on;
        self.raise(id);
        Ok(())
    }
    /// Moves `id` to the top of its stacking band, below its own descendants. The window it
    /// belongs to rises with it.
    pub(crate) fn raise(&mut self, id: WindowId) {
        let mut lineage: Vec<_> = self.lineage(id).collect();
        while let Some(ancestor) = lineage.pop() {
            let family = self.take_family(ancestor);
            self.stack.extend(family);
        }
        self.sort_bands();
    }
    /// Minimizes a window and its descendants without changing placement or saved floating
    /// geometry.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles.
    pub fn minimize(&mut self, id: WindowId) -> Result<(), PolicyError> {
        self.window(id).ok_or(PolicyError::UnknownWindow)?;
        for relative in self.family(id) {
            self.window_mut(relative)?.minimized = true;
        }
        self.repair_focus();
        Ok(())
    }
    /// Unminimizes while retaining placement, exits fullscreen to its saved placement,
    /// or restores a visible normal window to floating geometry.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles or [`PolicyError::UnknownOutput`]
    /// while the assigned output is disconnected.
    pub fn restore(&mut self, id: WindowId) -> Result<(), PolicyError> {
        let minimized = self.window(id).ok_or(PolicyError::UnknownWindow)?.minimized;
        self.focus(id)?;
        let window = self.window_mut(id)?;
        if minimized {
            return Ok(());
        }
        if window.placement == Placement::Fullscreen {
            return self.set_fullscreen(id, false);
        }
        window.placement = Placement::Floating;
        window.geometry = window.restore_geometry;
        Ok(())
    }
    /// Places a window over its output work area.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles or [`PolicyError::UnknownOutput`]
    /// while the assigned output is disconnected.
    pub fn maximize(&mut self, id: WindowId) -> Result<(), PolicyError> {
        self.place(id, Placement::Maximized)
    }
    /// Places a window in a work-area half or quarter.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] for stale handles or [`PolicyError::UnknownOutput`]
    /// while the assigned output is disconnected.
    pub fn snap(&mut self, id: WindowId, snap: Snap) -> Result<(), PolicyError> {
        self.place(id, Placement::Snapped(snap))
    }
    fn place(&mut self, id: WindowId, placement: Placement) -> Result<(), PolicyError> {
        let window = self.window(id).ok_or(PolicyError::UnknownWindow)?;
        let (output_id, workspace) = (window.output, window.workspace);
        let output = self
            .outputs
            .get(&output_id)
            .copied()
            .ok_or(PolicyError::UnknownOutput)?;
        if matches!(placement, Placement::Snapped(_)) {
            self.reset_unused_split(output_id, workspace);
        }
        let split = split_of(&self.splits, output_id, workspace);
        let window = self.window_mut(id)?;
        if window.placement == Placement::Floating {
            window.restore_geometry = window.geometry;
        }
        window.placement = placement;
        Self::apply_placement(window, output, split);
        self.focus(id)
    }
    /// Enters fullscreen without changing focus or minimization, or restores the saved placement.
    /// Repeated requests for the current state preserve the saved normal placement.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn set_fullscreen(&mut self, id: WindowId, fullscreen: bool) -> Result<(), PolicyError> {
        let window = self.window(id).ok_or(PolicyError::UnknownWindow)?;
        let split = split_of(&self.splits, window.output, window.workspace);
        let output = self
            .outputs
            .get(&window.output)
            .copied()
            .ok_or(PolicyError::UnknownOutput)?;
        let window = self.window_mut(id)?;
        if fullscreen && window.placement != Placement::Fullscreen {
            window.fullscreen_restore = window.placement;
            window.placement = Placement::Fullscreen;
        } else if !fullscreen && window.placement == Placement::Fullscreen {
            window.placement = window.fullscreen_restore;
        }
        Self::apply_placement(window, output, split);
        Ok(())
    }
    /// Enters fullscreen on `output`, which becomes the window's output. The geometry it returns
    /// to keeps its position relative to the work area and fits the new one.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn fullscreen_on(&mut self, id: WindowId, output: OutputId) -> Result<(), PolicyError> {
        self.relocate(id, output)?;
        self.set_fullscreen(id, true)
    }
    /// Assigns `id` to `workspace` and `output`, where it keeps its placement.
    pub(crate) fn reassign(
        &mut self,
        id: WindowId,
        workspace: WorkspaceId,
        output: OutputId,
    ) -> Result<(), PolicyError> {
        let target = *self
            .outputs
            .get(&output)
            .ok_or(PolicyError::UnknownOutput)?;
        self.relocate(id, output)?;
        let split = split_of(&self.splits, output, workspace);
        let window = self.window_mut(id)?;
        window.workspace = workspace;
        Self::fit(window, target, split);
        Ok(())
    }
    /// Assigns `id` to `output` without applying its placement there. Its floating geometry keeps
    /// its position relative to the work area and fits the new one.
    pub(crate) fn relocate(&mut self, id: WindowId, output: OutputId) -> Result<(), PolicyError> {
        let area = self.work_area(output).ok_or(PolicyError::UnknownOutput)?;
        let window = self.window(id).ok_or(PolicyError::UnknownWindow)?;
        if window.output != output {
            let old = self.work_area(window.output);
            let window = self.window_mut(id)?;
            if let Some(old) = old {
                let dx = i64::from(area.x()) - i64::from(old.x());
                let dy = i64::from(area.y()) - i64::from(old.y());
                window.restore_geometry =
                    translated(window.restore_geometry, dx, dy).unwrap_or(window.restore_geometry);
            }
            window.restore_geometry = window
                .size_constraints
                .fit_to(window.restore_geometry, area);
            window.output = output;
        }
        Ok(())
    }
    /// Applies interactive geometry immediately and changes placement to floating.
    /// Client size limits apply; position and size are independent of output bounds.
    /// Pure moves (unchanged dimensions) keep [`Window::unsized_restore`] intact; a size change
    /// establishes a concrete floating size.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn move_resize(
        &mut self,
        id: WindowId,
        output: OutputId,
        geometry: Rect,
    ) -> Result<(), PolicyError> {
        self.work_area(output).ok_or(PolicyError::UnknownOutput)?;
        let window = self.window_mut(id)?;
        let constrained = window
            .size_constraints
            .constrain(geometry, ResizeEdge::BottomRight);
        if constrained.width() != window.geometry.width()
            || constrained.height() != window.geometry.height()
        {
            window.unsized_restore = false;
        }
        window.output = output;
        window.geometry = constrained;
        window.restore_geometry = window.geometry;
        window.placement = Placement::Floating;
        Ok(())
    }
    /// Marks `id`'s saved floating geometry as a placeholder, for windows that opened maximized
    /// or fullscreen and have never chosen a floating size yet.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`].
    pub fn mark_restore_unsized(&mut self, id: WindowId) -> Result<(), PolicyError> {
        self.window_mut(id)?.unsized_restore = true;
        Ok(())
    }
    /// Records that `id` now has a concrete floating size, clearing [`Window::unsized_restore`].
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`].
    pub fn confirm_floating_size(&mut self, id: WindowId) -> Result<(), PolicyError> {
        self.window_mut(id)?.unsized_restore = false;
        Ok(())
    }
    /// Applies client size limits to floating and saved restore geometry without fitting to an output.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`].
    pub fn set_size_constraints(
        &mut self,
        id: WindowId,
        constraints: SizeConstraints,
    ) -> Result<(), PolicyError> {
        let window = self.window_mut(id)?;
        window.size_constraints = constraints;
        window.restore_geometry =
            constraints.constrain(window.restore_geometry, ResizeEdge::BottomRight);
        if window.placement == Placement::Floating {
            window.geometry = constraints.constrain(window.geometry, ResizeEdge::BottomRight);
        }
        Ok(())
    }
    /// Applies an interactive floating resize, preserving the opposite grabbed edge.
    /// Client size limits apply beyond output bounds. Focus remains unchanged and geometry changes immediately.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn resize(
        &mut self,
        id: WindowId,
        geometry: Rect,
        edge: ResizeEdge,
    ) -> Result<(), PolicyError> {
        let output = self.window(id).ok_or(PolicyError::UnknownWindow)?.output;
        self.work_area(output).ok_or(PolicyError::UnknownOutput)?;
        let window = self.window_mut(id)?;
        window.geometry = window.size_constraints.constrain(geometry, edge);
        window.restore_geometry = window.geometry;
        window.placement = Placement::Floating;
        window.unsized_restore = false;
        Ok(())
    }
    /// Selects the next eligible Alt-Tab window without changing stacking order.
    /// Commit with [`Self::focus`] after the modifier is released.
    pub fn cycle_candidate(&self, current: Option<WindowId>, backwards: bool) -> Option<WindowId> {
        let eligible: Vec<_> = self
            .windows()
            .rev()
            .filter(|w| w.workspace == self.workspace() && self.outputs.contains_key(&w.output))
            .map(Window::id)
            .collect();
        let index = current.and_then(|id| eligible.iter().position(|candidate| *candidate == id));
        let next = match (index, backwards) {
            (Some(0) | None, true) => eligible.len().checked_sub(1)?,
            (Some(index), true) => index.checked_sub(1)?,
            (Some(index), false) => index.checked_add(1)? % eligible.len(),
            (None, false) => 0,
        };
        eligible.get(next).copied()
    }
    /// Migrates windows to the lowest numbered surviving output.
    /// Without a surviving output, windows retain placement and assignment but become invisible.
    /// The next registered output receives detached windows.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownOutput`] when the output is not registered.
    pub fn remove_output(&mut self, output: OutputId) -> Result<(), PolicyError> {
        if !self.outputs.contains_key(&output) {
            return Err(PolicyError::UnknownOutput);
        }
        let fallback = self
            .outputs
            .iter()
            .find(|(id, _)| **id != output)
            .map(|(id, area)| (*id, *area));
        self.outputs.remove(&output);
        if let Some((id, area)) = fallback {
            self.splits.retain(|(split, _), _| *split != output);
            for slot in &mut self.slots {
                if let Some(window) = &mut slot.window
                    && window.output == output
                {
                    window.output = id;
                    let split = split_of(&self.splits, id, window.workspace);
                    Self::fit(window, area, split);
                }
            }
        }
        self.repair_focus();
        Ok(())
    }
    pub(crate) fn repair_focus(&mut self) {
        if self.focused.is_some_and(|id| self.is_visible(id)) {
            return;
        }
        let focused = self
            .windows()
            .rev()
            .find(|window| self.is_visible(window.id))
            .map(Window::id);
        self.focused = focused;
    }
    fn fit(window: &mut Window, output: Output, split: Split) {
        window.restore_geometry = window
            .size_constraints
            .fit_to(window.restore_geometry, output.work_area);
        Self::apply_placement(window, output, split);
    }
    pub(crate) fn apply_placement(window: &mut Window, output: Output, split: Split) {
        let area = output.work_area;
        window.geometry = match window.placement {
            Placement::Floating => window.restore_geometry,
            Placement::Maximized => area,
            Placement::Snapped(snap) => snap.divided(area, split),
            Placement::Fullscreen => output.bounds,
        };
    }
}
fn translated(rect: Rect, dx: i64, dy: i64) -> Option<Rect> {
    let x = i32::try_from(i64::from(rect.x()).checked_add(dx)?).ok()?;
    let y = i32::try_from(i64::from(rect.y()).checked_add(dy)?).ok()?;
    Rect::new(x, y, rect.width(), rect.height()).ok()
}
#[cfg(test)]
mod tests;
