//! Single-owner window placement, stacking, focus, workspaces and output migration.

use crate::{MAX_OUTPUTS, MAX_WINDOWS, PolicyError, Rect, ResizeEdge, SizeConstraints};
use std::collections::BTreeMap;

/// How far each cascaded new window sits below and right of the previous one, about one title
/// bar, in logical pixels.
pub const CASCADE_STEP: u32 = 32;

/// Output identity supplied by the platform backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OutputId(pub u32);
/// Workspace identity. All 256 values are valid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct WorkspaceId(pub u8);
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
    id: WindowId,
    output: OutputId,
    workspace: WorkspaceId,
    geometry: Rect,
    restore_geometry: Rect,
    placement: Placement,
    fullscreen_restore: Placement,
    minimized: bool,
    always_on_top: bool,
    unsized_restore: bool,
    parent: Option<WindowId>,
    size_constraints: SizeConstraints,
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
struct Output {
    bounds: Rect,
    work_area: Rect,
}

#[derive(Debug)]
struct Slot {
    generation: u64,
    window: Option<Window>,
}

/// Owns policy state. Stacking order is bottom to top, with always-on-top windows in a band
/// above the rest; focus never waits for animation.
///
/// A window stacks above its parent and shares its band. Applications ignore input, even close
/// requests, on a window whose modal dialog is open, so a dialog must never end up hidden behind
/// the window it blocks.
#[derive(Debug)]
pub struct WindowManager {
    slots: Vec<Slot>,
    stack: Vec<WindowId>,
    outputs: BTreeMap<OutputId, Output>,
    workspace: WorkspaceId,
    focused: Option<WindowId>,
    limit: usize,
}
impl WindowManager {
    /// Bounds capacity to [`MAX_WINDOWS`]; zero disables window admission.
    pub fn new(window_limit: usize) -> Self {
        Self {
            slots: Vec::new(),
            stack: Vec::new(),
            outputs: BTreeMap::new(),
            workspace: WorkspaceId::default(),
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
                Self::fit(window, output);
            }
        }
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
    /// Current workspace.
    pub fn workspace(&self) -> WorkspaceId {
        self.workspace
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
    fn window_mut(&mut self, id: WindowId) -> Result<&mut Window, PolicyError> {
        self.slots
            .get_mut(id.slot)
            .filter(|slot| slot.generation == id.generation)
            .and_then(|slot| slot.window.as_mut())
            .ok_or(PolicyError::UnknownWindow)
    }
    /// Whether the window participates in the current scene and hit testing.
    pub fn is_visible(&self, id: WindowId) -> bool {
        self.window(id).is_some_and(|w| {
            !w.minimized && w.workspace == self.workspace && self.outputs.contains_key(&w.output)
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
        if workspace == self.workspace {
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
        let parent = self.window_mut(id)?.parent;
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
    fn lineage(&self, id: WindowId) -> impl Iterator<Item = WindowId> + '_ {
        std::iter::successors(Some(id), |id| self.window(*id)?.parent)
    }
    /// `id` and its descendants in stacking order.
    fn family(&self, id: WindowId) -> Vec<WindowId> {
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
        self.workspace = self.window_mut(id)?.workspace;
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
    fn raise(&mut self, id: WindowId) {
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
        let output = self.window(id).ok_or(PolicyError::UnknownWindow)?.output;
        let output = self
            .outputs
            .get(&output)
            .copied()
            .ok_or(PolicyError::UnknownOutput)?;
        let window = self.window_mut(id)?;
        if window.placement == Placement::Floating {
            window.restore_geometry = window.geometry;
        }
        window.placement = placement;
        Self::apply_placement(window, output);
        self.focus(id)
    }
    /// Enters fullscreen without changing focus or minimization, or restores the saved placement.
    /// Repeated requests for the current state preserve the saved normal placement.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn set_fullscreen(&mut self, id: WindowId, fullscreen: bool) -> Result<(), PolicyError> {
        let output = self.window(id).ok_or(PolicyError::UnknownWindow)?.output;
        let output = self
            .outputs
            .get(&output)
            .copied()
            .ok_or(PolicyError::UnknownOutput)?;
        let window = self.window_mut(id)?;
        if fullscreen && window.placement != Placement::Fullscreen {
            window.fullscreen_restore = window.placement;
            window.placement = Placement::Fullscreen;
        } else if !fullscreen && window.placement == Placement::Fullscreen {
            window.placement = window.fullscreen_restore;
        }
        Self::apply_placement(window, output);
        Ok(())
    }
    /// Enters fullscreen on `output`, which becomes the window's output. The geometry it returns
    /// to keeps its position relative to the work area and fits the new one.
    ///
    /// # Errors
    /// Returns [`PolicyError::UnknownWindow`] or [`PolicyError::UnknownOutput`].
    pub fn fullscreen_on(&mut self, id: WindowId, output: OutputId) -> Result<(), PolicyError> {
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
        self.set_fullscreen(id, true)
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
    /// Switches workspace and selects its topmost visible window.
    pub fn switch_workspace(&mut self, workspace: WorkspaceId) {
        self.workspace = workspace;
        self.focused = None;
        self.repair_focus();
    }
    /// Selects the next eligible Alt-Tab window without changing stacking order.
    /// Commit with [`Self::focus`] after the modifier is released.
    pub fn cycle_candidate(&self, current: Option<WindowId>, backwards: bool) -> Option<WindowId> {
        let eligible: Vec<_> = self
            .windows()
            .rev()
            .filter(|w| w.workspace == self.workspace && self.outputs.contains_key(&w.output))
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
            for slot in &mut self.slots {
                if let Some(window) = &mut slot.window
                    && window.output == output
                {
                    window.output = id;
                    Self::fit(window, area);
                }
            }
        }
        self.repair_focus();
        Ok(())
    }
    fn repair_focus(&mut self) {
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
    fn fit(window: &mut Window, output: Output) {
        window.restore_geometry = window
            .size_constraints
            .fit_to(window.restore_geometry, output.work_area);
        Self::apply_placement(window, output);
    }
    fn apply_placement(window: &mut Window, output: Output) {
        let area = output.work_area;
        window.geometry = match window.placement {
            Placement::Floating => window.restore_geometry,
            Placement::Maximized => area,
            Placement::Snapped(snap) => snap.geometry(area),
            Placement::Fullscreen => output.bounds,
        };
    }
}
fn translated(rect: Rect, dx: i64, dy: i64) -> Option<Rect> {
    let x = i32::try_from(i64::from(rect.x()).checked_add(dx)?).ok()?;
    let y = i32::try_from(i64::from(rect.y()).checked_add(dy)?).ok()?;
    Rect::new(x, y, rect.width(), rect.height()).ok()
}
impl Snap {
    /// Half or quarter of the supplied work area, with odd pixels assigned to the right and bottom.
    /// Halves split a landscape area into left and right and a portrait one (taller than wide)
    /// into top and bottom.
    #[expect(
        clippy::missing_panics_doc,
        reason = "subrectangles of a validated area have positive dimensions and representable edges"
    )]
    pub fn geometry(self, area: Rect) -> Rect {
        let portrait = area.height() > area.width();
        // Which side the rectangle takes, and whether it spans the area along each axis.
        let (right, bottom, full_width, full_height) = match self {
            Self::Left => (false, false, portrait, !portrait),
            Self::Right => (!portrait, portrait, portrait, !portrait),
            Self::TopLeft => (false, false, false, false),
            Self::TopRight => (true, false, false, false),
            Self::BottomLeft => (false, true, false, false),
            Self::BottomRight => (true, true, false, false),
        };
        let left_width = (area.width() / 2).max(1);
        let top_height = (area.height() / 2).max(1);
        let dx = if right {
            left_width.min(area.width().saturating_sub(1))
        } else {
            0
        };
        let dy = if bottom {
            top_height.min(area.height().saturating_sub(1))
        } else {
            0
        };
        let width = if full_width {
            area.width()
        } else if right {
            area.width() - dx
        } else {
            left_width
        };
        let height = if full_height {
            area.height()
        } else if bottom {
            area.height() - dy
        } else {
            top_height
        };
        Rect::new(
            i32::try_from(i64::from(area.x()) + i64::from(dx)).expect("inside valid area"),
            i32::try_from(i64::from(area.y()) + i64::from(dy)).expect("inside valid area"),
            width,
            height,
        )
        .expect("subrectangle of valid area")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn desktop() -> WindowManager {
        let mut m = WindowManager::new(4);
        m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1040).unwrap())
            .unwrap();
        m
    }
    fn create(m: &mut WindowManager) -> WindowId {
        m.create_window(
            OutputId(1),
            WorkspaceId(0),
            Rect::new(10, 20, 800, 600).unwrap(),
        )
        .unwrap()
    }
    fn stack(m: &WindowManager) -> Vec<WindowId> {
        m.windows().map(Window::id).collect()
    }
    #[test]
    fn a_dialog_stays_above_its_parent_and_hands_it_the_focus() {
        let mut m = desktop();
        let [main, other, dialog] = [(); 3].map(|()| create(&mut m));
        m.set_parent(dialog, Some(main)).unwrap();
        assert_eq!(stack(&m), [main, other, dialog]);
        m.focus(main).unwrap();
        assert_eq!(stack(&m), [other, main, dialog]);
        assert_eq!(m.focused(), Some(main));
        m.focus(other).unwrap();
        m.focus(dialog).unwrap();
        assert_eq!(stack(&m), [other, main, dialog]);
        // Another window on top doesn't take the focus the dialog leaves behind.
        m.set_always_on_top(other, true).unwrap();
        assert_eq!(stack(&m), [main, dialog, other]);
        m.remove_window(dialog).unwrap();
        assert_eq!(m.focused(), Some(main));
    }
    #[test]
    fn a_dialog_minimizes_and_returns_with_its_parent() {
        let mut m = desktop();
        let [main, dialog, nested] = [(); 3].map(|()| create(&mut m));
        m.set_parent(dialog, Some(main)).unwrap();
        m.set_parent(nested, Some(dialog)).unwrap();
        let visible = |m: &WindowManager| [main, dialog, nested].map(|id| m.is_visible(id));
        m.minimize(main).unwrap();
        assert_eq!(visible(&m), [false; 3]);
        m.restore(nested).unwrap();
        assert_eq!(visible(&m), [true; 3]);
        // A dialog minimized on its own still blocks its parent, so using the parent brings it back.
        m.minimize(dialog).unwrap();
        assert_eq!(visible(&m), [true, false, false]);
        assert_eq!(m.focused(), Some(main));
        m.focus(main).unwrap();
        assert_eq!(visible(&m), [true; 3]);
    }
    #[test]
    fn parents_share_their_band_and_never_form_a_cycle() {
        let mut m = desktop();
        let [dialog, main, other, nested] = [(); 4].map(|()| create(&mut m));
        // Adopting a window that sits below its new parent moves only that window.
        m.set_parent(dialog, Some(main)).unwrap();
        assert_eq!(stack(&m), [main, dialog, other, nested]);
        m.set_parent(nested, Some(dialog)).unwrap();
        m.set_always_on_top(main, true).unwrap();
        assert_eq!(stack(&m), [other, main, dialog, nested]);
        m.focus(other).unwrap();
        assert_eq!(stack(&m), [other, main, dialog, nested]);
        for parent in [main, nested] {
            assert_eq!(
                m.set_parent(main, Some(parent)),
                Err(PolicyError::ParentCycle)
            );
        }
        m.remove_window(dialog).unwrap();
        assert_eq!(m.window(nested).unwrap().parent(), Some(main));
        m.remove_window(main).unwrap();
        assert_eq!(m.window(nested).unwrap().parent(), None);
        assert_eq!(
            m.set_parent(nested, Some(main)),
            Err(PolicyError::UnknownWindow)
        );
    }
    #[test]
    fn resize_constraints_keep_opposite_edges_and_fit_small_outputs() {
        let mut m = desktop();
        let id = create(&mut m);
        let constraints = SizeConstraints::new(200, 100, Some(500), Some(400)).unwrap();
        m.set_size_constraints(id, constraints).unwrap();
        m.resize(
            id,
            Rect::new(100, 200, 50, 50).unwrap(),
            ResizeEdge::TopLeft,
        )
        .unwrap();
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Rect::new(-50, 150, 200, 100).unwrap()
        );
        m.resize(
            id,
            Rect::new(400, 200, 50, 50).unwrap(),
            ResizeEdge::TopLeft,
        )
        .unwrap();
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Rect::new(250, 150, 200, 100).unwrap()
        );
        m.resize(
            id,
            Rect::new(400, 200, 1000, 600).unwrap(),
            ResizeEdge::BottomRight,
        )
        .unwrap();
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Rect::new(400, 200, 500, 400).unwrap()
        );
        m.add_output(OutputId(1), Rect::new(-100, -100, 50, 40).unwrap())
            .unwrap();
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Rect::new(-100, -100, 50, 40).unwrap()
        );
        assert!(SizeConstraints::new(200, 1, Some(100), None).is_err());
        assert!(SizeConstraints::new(0, 0, Some(0), None).is_err());
        assert!(SizeConstraints::new(u32::MAX, 1, None, None).is_err());
    }

    #[test]
    fn moving_an_output_carries_its_windows_along() {
        let mut m = desktop();
        let id = create(&mut m);
        let maximized = create(&mut m);
        m.maximize(maximized).unwrap();
        let moved = Rect::new(-1920, 200, 1920, 1040).unwrap();
        m.move_output(OutputId(1), moved, moved).unwrap();
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Rect::new(-1910, 220, 800, 600).unwrap()
        );
        assert_eq!(m.window(maximized).unwrap().geometry(), moved);
        assert_eq!(
            m.move_output(OutputId(2), moved, moved),
            Err(PolicyError::UnknownOutput)
        );
    }

    #[test]
    fn resizing_past_the_taskbar_keeps_the_top_edge() {
        let mut m = desktop();
        m.add_output_with_work_area(
            OutputId(1),
            Rect::new(0, 0, 1280, 800).unwrap(),
            Rect::new(0, 0, 1280, 756).unwrap(),
        )
        .unwrap();
        let id = m
            .create_window(
                OutputId(1),
                WorkspaceId(0),
                Rect::new(100, 100, 500, 400).unwrap(),
            )
            .unwrap();
        for height in [656, 675, 700, 850, 700, 675, 656, 640] {
            m.resize(
                id,
                Rect::new(100, 100, 500, height).unwrap(),
                ResizeEdge::Bottom,
            )
            .unwrap();
            assert_eq!(
                m.window(id).unwrap().geometry(),
                Rect::new(100, 100, 500, height).unwrap(),
                "requested height {height}",
            );
        }
    }

    #[test]
    fn resize_edges_and_corners_can_extend_beyond_output_bounds() {
        use ResizeEdge::{Bottom, BottomLeft, BottomRight, Left, Right, Top, TopLeft, TopRight};
        let mut m = desktop();
        m.add_output_with_work_area(
            OutputId(1),
            Rect::new(-640, -340, 1080, 780).unwrap(),
            Rect::new(-600, -300, 1000, 700).unwrap(),
        )
        .unwrap();
        let id = m
            .create_window(
                OutputId(1),
                WorkspaceId(0),
                Rect::new(-400, -100, 300, 200).unwrap(),
            )
            .unwrap();
        for (edge, requested) in [
            (Left, [-900, -100, 800, 200]),
            (Right, [-400, -100, 1200, 200]),
            (Top, [-400, -600, 300, 700]),
            (Bottom, [-400, -100, 300, 900]),
            (TopLeft, [-900, -600, 800, 700]),
            (TopRight, [-400, -600, 1200, 700]),
            (BottomLeft, [-900, -100, 800, 900]),
            (BottomRight, [-400, -100, 1200, 900]),
        ] {
            let [x, y, width, height] = requested;
            let requested = Rect::new(
                x,
                y,
                u32::try_from(width).unwrap(),
                u32::try_from(height).unwrap(),
            )
            .unwrap();
            m.resize(id, requested, edge).unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), requested, "{edge:?}");
        }
    }

    #[test]
    fn floating_geometry_survives_constraints_and_placement_restoration_offscreen() {
        let mut m = desktop();
        let id = create(&mut m);
        let other = create(&mut m);
        let other_geometry = m.window(other).unwrap().geometry();
        for geometry in [
            Rect::new(-300, -20, 800, 600).unwrap(),
            Rect::new(1800, 1000, 800, 600).unwrap(),
            Rect::new(-300, -200, 2400, 1600).unwrap(),
        ] {
            m.move_resize(id, OutputId(1), geometry).unwrap();
            m.set_size_constraints(id, SizeConstraints::default())
                .unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), geometry);
            assert_eq!(m.focused(), Some(other));
            m.maximize(id).unwrap();
            m.restore(id).unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), geometry);
            m.snap(id, Snap::Left).unwrap();
            m.restore(id).unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), geometry);
            m.set_fullscreen(id, true).unwrap();
            m.set_size_constraints(id, SizeConstraints::default())
                .unwrap();
            m.set_fullscreen(id, false).unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), geometry);
            m.minimize(id).unwrap();
            m.restore(id).unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), geometry);
            assert_eq!(m.window(other).unwrap().geometry(), other_geometry);
            m.focus(other).unwrap();
        }
    }
    #[test]
    fn fullscreen_retains_placement_focus_and_minimization() {
        let mut m = desktop();
        let full = Rect::new(0, 0, 1920, 1080).unwrap();
        m.add_output_with_work_area(OutputId(1), full, Rect::new(0, 0, 1920, 1040).unwrap())
            .unwrap();
        let id = create(&mut m);
        let other = create(&mut m);
        let original = m.window(id).unwrap().geometry();
        for placement in [
            Placement::Floating,
            Placement::Maximized,
            Placement::Snapped(Snap::TopRight),
        ] {
            match placement {
                Placement::Floating => m.move_resize(id, OutputId(1), original).unwrap(),
                Placement::Maximized => m.maximize(id).unwrap(),
                Placement::Snapped(snap) => m.snap(id, snap).unwrap(),
                Placement::Fullscreen => unreachable!(),
            }
            let prior = m.window(id).unwrap().geometry();
            m.focus(other).unwrap();
            m.minimize(id).unwrap();
            m.set_fullscreen(id, true).unwrap();
            m.set_fullscreen(id, true).unwrap();
            assert_eq!(m.window(id).unwrap().geometry(), full);
            assert_eq!(m.window(id).unwrap().placement(), Placement::Fullscreen);
            assert_eq!(m.focused(), Some(other));
            assert!(m.window(id).unwrap().minimized());
            m.restore(id).unwrap();
            assert_eq!(m.window(id).unwrap().placement(), Placement::Fullscreen);
            m.restore(id).unwrap();
            assert_eq!(m.window(id).unwrap().placement(), placement);
            assert_eq!(m.window(id).unwrap().geometry(), prior);
        }
    }
    #[test]
    fn fullscreen_on_another_output_moves_the_window_there() {
        let mut m = desktop();
        let full = Rect::new(0, 0, 1920, 1080).unwrap();
        let side = Rect::new(1920, -509, 1080, 1920).unwrap();
        m.add_output(OutputId(1), full).unwrap();
        m.add_output(OutputId(2), side).unwrap();
        let id = create(&mut m);
        m.move_resize(id, OutputId(1), Rect::new(100, 200, 800, 600).unwrap())
            .unwrap();
        m.fullscreen_on(id, OutputId(2)).unwrap();
        assert_eq!(m.window(id).unwrap().output(), OutputId(2));
        assert_eq!(m.window(id).unwrap().geometry(), side);
        // A request for the other output moves a window that is already fullscreen.
        m.fullscreen_on(id, OutputId(1)).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), full);
        m.fullscreen_on(id, OutputId(2)).unwrap();
        m.set_fullscreen(id, false).unwrap();
        let window = m.window(id).unwrap();
        assert_eq!(window.placement(), Placement::Floating);
        assert_eq!(window.geometry(), Rect::new(2020, -309, 800, 600).unwrap());
        assert_eq!(
            m.fullscreen_on(id, OutputId(9)),
            Err(PolicyError::UnknownOutput)
        );
    }
    #[test]
    fn headless_windows_retain_quota_workspace_and_constraints() {
        let mut m = desktop();
        let id = create(&mut m);
        m.remove_output(OutputId(1)).unwrap();
        m.switch_workspace(WorkspaceId(1));
        let before = m.window(id).unwrap().geometry();
        assert_eq!(m.restore(id), Err(PolicyError::UnknownOutput));
        assert_eq!(m.window(id).unwrap().geometry(), before);
        assert_eq!(m.workspace(), WorkspaceId(1));
        assert_eq!(m.cycle_candidate(Some(id), false), None);
        m.set_size_constraints(
            id,
            SizeConstraints::new(50, 50, Some(100), Some(100)).unwrap(),
        )
        .unwrap();
        m.add_output(OutputId(2), Rect::new(0, 0, 1024, 768).unwrap())
            .unwrap();
        assert_eq!(m.focused(), None);
        m.switch_workspace(WorkspaceId(0));
        assert_eq!(m.focused(), Some(id));
        assert_eq!(m.window(id).unwrap().geometry().width(), 100);
        for _ in 0..3 {
            m.create_window(OutputId(2), WorkspaceId(0), before)
                .unwrap();
        }
        m.remove_output(OutputId(2)).unwrap();
        m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1040).unwrap())
            .unwrap();
        assert_eq!(
            m.create_window(OutputId(1), WorkspaceId(0), before),
            Err(PolicyError::Capacity)
        );
    }
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "The trace checks invariants across dependent desktop operations"
    )]
    fn desktop_trace_preserves_focus_geometry_capacity_and_rejected_operations() {
        #[derive(Debug, PartialEq, Eq)]
        struct WindowState {
            id: WindowId,
            output: OutputId,
            workspace: WorkspaceId,
            geometry: Rect,
            placement: Placement,
            minimized: bool,
            constraints: SizeConstraints,
        }
        #[derive(Debug, PartialEq, Eq)]
        struct Snapshot {
            windows: Vec<WindowState>,
            focused: Option<WindowId>,
            workspace: WorkspaceId,
            outputs: Vec<(OutputId, Option<Rect>, Option<Rect>)>,
        }
        fn snapshot(desktop: &WindowManager) -> Snapshot {
            Snapshot {
                windows: desktop
                    .windows()
                    .map(|window| WindowState {
                        id: window.id(),
                        output: window.output(),
                        workspace: window.workspace(),
                        geometry: window.geometry(),
                        placement: window.placement(),
                        minimized: window.minimized(),
                        constraints: window.size_constraints(),
                    })
                    .collect(),
                focused: desktop.focused(),
                workspace: desktop.workspace(),
                outputs: (0..4)
                    .map(|value| {
                        let id = OutputId(value);
                        (id, desktop.work_area(id), desktop.output_bounds(id))
                    })
                    .collect(),
            }
        }
        let mut desktop = WindowManager::new(16);
        let mut random = 0x9e37_79b9_7f4a_7c15_u64;
        let mut stale = None;
        let mut successful_actions = [0; 13];
        for _ in 0..8000 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let output = OutputId(u32::try_from(random % 4).unwrap());
            let workspace = WorkspaceId(u8::try_from((random >> 8) % 4).unwrap());
            let windows: Vec<_> = desktop.windows().map(Window::id).collect();
            let current = usize::try_from((random >> 16) % 16).unwrap();
            let id = windows.get(current).copied().or(stale);
            let action = usize::try_from((random >> 32) % 13).unwrap();
            let x = i32::try_from((random >> 40) % 2000).unwrap() - 1000;
            let geometry = Rect::new(x, -100, 600, 400).unwrap();
            let before = snapshot(&desktop);
            let outcome = match action {
                0 => desktop.add_output_with_work_area(
                    output,
                    Rect::new(x, -100, 1000, 800).unwrap(),
                    Rect::new(x, -100, 1000, 760).unwrap(),
                ),
                1 => desktop.remove_output(output),
                2 => desktop
                    .create_window(output, workspace, geometry)
                    .map(|_| ()),
                3 => id.map_or(Ok(()), |id| {
                    desktop.remove_window(id)?;
                    stale = Some(id);
                    Ok(())
                }),
                4 => id.map_or(Ok(()), |id| desktop.focus(id)),
                5 => id.map_or(Ok(()), |id| desktop.minimize(id)),
                6 => id.map_or(Ok(()), |id| desktop.restore(id)),
                7 => id.map_or(Ok(()), |id| desktop.maximize(id)),
                8 => id.map_or(Ok(()), |id| desktop.snap(id, Snap::BottomRight)),
                9 => id.map_or(Ok(()), |id| desktop.set_fullscreen(id, random & 1 == 0)),
                10 => {
                    desktop.switch_workspace(workspace);
                    Ok(())
                }
                11 => id.map_or(Ok(()), |id| desktop.move_resize(id, output, geometry)),
                12 => id.map_or(Ok(()), |id| {
                    desktop.resize(id, geometry, ResizeEdge::TopLeft)
                }),
                _ => unreachable!(),
            };
            if outcome.is_err() {
                assert_eq!(
                    snapshot(&desktop),
                    before,
                    "rejected action {action} changed state"
                );
            } else {
                successful_actions[action] += 1;
            }
            assert!(desktop.windows().count() <= 16);
            assert!(desktop.focused().is_none_or(|id| desktop.is_visible(id)));
            let mut identities = std::collections::HashSet::new();
            for window in desktop.windows() {
                assert!(identities.insert(window.id()));
                let geometry = window.geometry();
                assert!(
                    Rect::new(
                        geometry.x(),
                        geometry.y(),
                        geometry.width(),
                        geometry.height()
                    )
                    .is_ok()
                );
                if let Some(area) = desktop.work_area(window.output()) {
                    let expected = match window.placement() {
                        Placement::Floating => continue,
                        Placement::Fullscreen => desktop.output_bounds(window.output()).unwrap(),
                        Placement::Maximized => area,
                        Placement::Snapped(snap) => snap.geometry(area),
                    };
                    assert_eq!(geometry, expected);
                } else {
                    assert!(!desktop.is_visible(window.id()));
                }
            }
            if let Some(stale) = stale {
                assert!(desktop.window(stale).is_none());
            }
            for backwards in [false, true] {
                if let Some(candidate) = desktop.cycle_candidate(desktop.focused(), backwards) {
                    let window = desktop.window(candidate).unwrap();
                    assert_eq!(window.workspace(), desktop.workspace());
                    assert!(desktop.work_area(window.output()).is_some());
                }
            }
        }
        assert!(successful_actions.into_iter().all(|count| count > 0));
    }
    #[test]
    fn portrait_halves_split_top_and_bottom() {
        let area = Rect::new(1920, 0, 1080, 1872).unwrap();
        assert_eq!(
            Snap::Left.geometry(area),
            Rect::new(1920, 0, 1080, 936).unwrap()
        );
        assert_eq!(
            Snap::Right.geometry(area),
            Rect::new(1920, 936, 1080, 936).unwrap()
        );
        assert_eq!(
            Snap::BottomRight.geometry(area),
            Rect::new(2460, 936, 540, 936).unwrap()
        );
    }
    #[test]
    fn odd_sized_snaps_cover_work_area_without_a_gap() {
        for width in 1..100 {
            for height in 1..100 {
                let area = Rect::new(-50, -50, width, height).unwrap();
                let left = Snap::Left.geometry(area);
                let right = Snap::Right.geometry(area);
                if height > width {
                    assert!(i64::from(left.y()) + i64::from(left.height()) >= i64::from(right.y()));
                    assert_eq!(
                        i64::from(right.y()) + i64::from(right.height()),
                        i64::from(area.y()) + i64::from(height)
                    );
                    assert_eq!((left.width(), right.width()), (width, width));
                } else {
                    assert!(i64::from(left.x()) + i64::from(left.width()) >= i64::from(right.x()));
                    assert_eq!(
                        i64::from(right.x()) + i64::from(right.width()),
                        i64::from(area.x()) + i64::from(width)
                    );
                    assert_eq!((left.height(), right.height()), (height, height));
                }
                for snap in [
                    Snap::TopLeft,
                    Snap::TopRight,
                    Snap::BottomLeft,
                    Snap::BottomRight,
                ] {
                    let rect = snap.geometry(area);
                    assert_eq!(rect.constrained_to(area), rect);
                }
            }
        }
    }
    #[test]
    fn always_on_top_windows_stay_above_raised_and_new_windows() {
        let mut m = desktop();
        let pinned = create(&mut m);
        let below = create(&mut m);
        let order = |m: &WindowManager| m.windows().map(Window::id).collect::<Vec<_>>();
        assert_eq!(order(&m), [pinned, below]);
        m.set_always_on_top(pinned, true).unwrap();
        assert!(m.window(pinned).unwrap().always_on_top());
        assert_eq!(order(&m), [below, pinned]);
        m.focus(below).unwrap();
        assert_eq!(order(&m), [below, pinned], "raising stays under the band");
        assert_eq!(m.focused(), Some(below));
        let newer = create(&mut m);
        assert_eq!(
            order(&m),
            [below, newer, pinned],
            "new windows open under the band"
        );
        let second = create(&mut m);
        m.set_always_on_top(second, true).unwrap();
        assert_eq!(order(&m), [below, newer, pinned, second]);
        m.focus(pinned).unwrap();
        assert_eq!(
            order(&m),
            [below, newer, second, pinned],
            "the band raises within itself"
        );
        m.set_always_on_top(pinned, false).unwrap();
        assert_eq!(order(&m), [below, newer, pinned, second]);
        assert!(
            m.set_always_on_top(
                WindowId {
                    slot: 99,
                    generation: 0
                },
                true
            )
            .is_err()
        );
    }

    #[test]
    fn stale_handles_never_reach_reused_slot() {
        let mut m = desktop();
        let old = create(&mut m);
        m.remove_window(old).unwrap();
        let new = create(&mut m);
        assert_ne!(old, new);
        assert!(m.window(old).is_none());
        assert_eq!(m.focus(old), Err(PolicyError::UnknownWindow));
    }
    #[test]
    fn minimize_keeps_maximized_placement_and_restore_geometry() {
        let mut m = desktop();
        let id = create(&mut m);
        let original = m.window(id).unwrap().geometry();
        m.maximize(id).unwrap();
        m.minimize(id).unwrap();
        assert_eq!(m.focused(), None);
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().placement(), Placement::Maximized);
        m.restore(id).unwrap();
        assert_eq!(m.window(id).unwrap().geometry(), original);
    }
    #[test]
    fn focus_workspace_and_cycle_are_immediate() {
        let mut m = desktop();
        let a = create(&mut m);
        let b = create(&mut m);
        assert_eq!(m.cycle_candidate(Some(b), false), Some(a));
        assert_eq!(m.focused(), Some(b));
        m.minimize(b).unwrap();
        assert_eq!(m.focused(), Some(a));
        m.switch_workspace(WorkspaceId(1));
        assert_eq!(m.focused(), None);
        m.focus(b).unwrap();
        assert_eq!(m.workspace(), WorkspaceId(0));
        assert!(m.is_visible(b));
    }
    #[test]
    fn geometry_boundaries_are_rejected_or_constrained() {
        assert!(Rect::new(i32::MAX, 0, 1, 1).is_err());
        assert!(Rect::new(0, 0, u32::MAX, 1).is_err());
        assert!(Rect::new(0, 0, 0, 1).is_err());
        for x in [i32::MIN, -100, 0, 100, i32::MAX - 1] {
            let rect = Rect::new(x, 0, 1, 1).unwrap();
            let area = Rect::new(-40, -30, 80, 60).unwrap();
            let fit = rect.constrained_to(area);
            assert!(area.contains(f64::from(fit.x()), f64::from(fit.y())));
        }
    }
    #[test]
    fn output_removal_migrates_and_reapplies_snap() {
        let mut m = desktop();
        let id = create(&mut m);
        m.add_output(OutputId(2), Rect::new(-1000, 0, 1000, 800).unwrap())
            .unwrap();
        m.snap(id, Snap::BottomRight).unwrap();
        m.remove_output(OutputId(1)).unwrap();
        let w = m.window(id).unwrap();
        assert_eq!(w.output(), OutputId(2));
        assert_eq!(w.geometry(), Rect::new(-500, 400, 500, 400).unwrap());
        m.remove_output(OutputId(2)).unwrap();
        assert!(!m.is_visible(id));
        assert_eq!(m.focused(), None);
        assert_eq!(m.focus(id), Err(PolicyError::UnknownOutput));
        let area = Rect::new(0, 0, 800, 600).unwrap();
        m.add_output(OutputId(3), area).unwrap();
        assert_eq!(m.window(id).unwrap().output(), OutputId(3));
        assert_eq!(
            m.window(id).unwrap().geometry(),
            Snap::BottomRight.geometry(area)
        );
        assert_eq!(m.focused(), Some(id));
    }
    #[test]
    fn bounded_policy_survives_action_sequences() {
        let mut m = desktop();
        let ids: Vec<_> = (0..4).map(|_| create(&mut m)).collect();
        assert_eq!(
            m.create_window(OutputId(1), WorkspaceId(0), Rect::new(0, 0, 1, 1).unwrap()),
            Err(PolicyError::Capacity)
        );
        for step in 0..2000 {
            let id = ids[step % ids.len()];
            match step % 6 {
                0 => m.minimize(id).unwrap(),
                1 => m.maximize(id).unwrap(),
                2 => m.snap(id, Snap::TopLeft).unwrap(),
                3 => m.restore(id).unwrap(),
                4 => m.switch_workspace(WorkspaceId(1)),
                _ => m.focus(id).unwrap(),
            }
            assert!(m.focused().is_none_or(|focus| m.is_visible(focus)));
            assert!(m.windows().count() <= 4);
        }
    }
    fn open(m: &mut WindowManager, width: u32, height: u32) -> WindowId {
        let (output, geometry) = m.new_window_geometry(width, height).unwrap();
        m.create_window(output, WorkspaceId(0), geometry).unwrap()
    }
    #[test]
    fn new_windows_open_centred_on_the_primary_output() {
        let mut m = WindowManager::new(8);
        m.add_output(OutputId(1), Rect::new(-1024, 0, 1024, 1280).unwrap())
            .unwrap();
        m.add_output_with_work_area(
            OutputId(2),
            Rect::new(0, 0, 1920, 1080).unwrap(),
            Rect::new(0, 0, 1920, 1040).unwrap(),
        )
        .unwrap();
        assert_eq!(m.primary_output(), Some(OutputId(2)));
        assert_eq!(
            m.new_window_geometry(800, 600),
            Some((OutputId(2), Rect::new(560, 220, 800, 600).unwrap()))
        );
        assert_eq!(
            m.new_window_geometry(4000, 4000),
            Some((OutputId(2), Rect::new(0, 0, 1920, 1040).unwrap())),
            "oversized windows shrink to the work area"
        );
        m.remove_output(OutputId(2)).unwrap();
        assert_eq!(
            m.new_window_geometry(800, 600).map(|(output, _)| output),
            Some(OutputId(1)),
            "the first output stands in for a missing primary"
        );
        assert_eq!(m.primary_output(), Some(OutputId(1)));
        assert_eq!(WindowManager::new(1).new_window_geometry(800, 600), None);
    }
    #[test]
    fn new_windows_cascade_past_windows_on_their_spot() {
        let mut m = WindowManager::new(64);
        m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1080).unwrap())
            .unwrap();
        let step = i32::try_from(CASCADE_STEP).unwrap();
        let first = open(&mut m, 800, 600);
        let second = open(&mut m, 800, 600);
        let third = open(&mut m, 400, 300);
        let at = |m: &WindowManager, id| m.window(id).unwrap().geometry();
        assert_eq!(at(&m, first), Rect::new(560, 240, 800, 600).unwrap());
        assert_eq!(
            at(&m, second),
            Rect::new(560 + step, 240 + step, 800, 600).unwrap()
        );
        assert_eq!(
            at(&m, third),
            Rect::new(760 + 2 * step, 390 + 2 * step, 400, 300).unwrap(),
            "a smaller window centred on a bigger one would hide inside it"
        );
        m.remove_window(first).unwrap();
        let reused = open(&mut m, 800, 600);
        assert_eq!(
            at(&m, reused),
            Rect::new(560, 240, 800, 600).unwrap(),
            "a freed spot is reused"
        );
        m.maximize(second).unwrap();
        let fourth = open(&mut m, 800, 600);
        assert_eq!(
            at(&m, fourth),
            Rect::new(560 + step, 240 + step, 800, 600).unwrap(),
            "maximized windows don't hold a spot"
        );
    }
    #[test]
    fn a_window_that_resized_after_opening_still_holds_its_spot() {
        let mut m = WindowManager::new(64);
        m.add_output(OutputId(1), Rect::new(0, 0, 1920, 1080).unwrap())
            .unwrap();
        let step = i32::try_from(CASCADE_STEP).unwrap();
        let first = open(&mut m, 800, 600);
        m.move_resize(first, OutputId(1), Rect::new(560, 240, 1000, 700).unwrap())
            .unwrap();
        let second = open(&mut m, 800, 600);
        assert_eq!(
            m.window(second).unwrap().geometry(),
            Rect::new(560 + step, 240 + step, 800, 600).unwrap()
        );
    }
    #[test]
    fn a_full_cascade_wraps_inside_the_work_area() {
        let mut m = WindowManager::new(64);
        let area = Rect::new(0, 0, 1000, 800).unwrap();
        m.add_output(OutputId(1), area).unwrap();
        // 200 spare pixels a side fit six steps of 32 past the centre.
        let spots: Vec<_> = (0..10)
            .map(|_| {
                let id = open(&mut m, 600, 400);
                let geometry = m.window(id).unwrap().geometry();
                assert_eq!(geometry.constrained_to(area), geometry);
                geometry.x()
            })
            .collect();
        assert_eq!(spots, [200, 232, 264, 296, 328, 360, 392, 200, 232, 264]);
    }
    #[test]
    fn unsized_restore_survives_moves_and_work_area_changes_until_resized_or_confirmed() {
        let mut m = WindowManager::new(8);
        let output = OutputId(1);
        m.add_output(output, Rect::new(0, 0, 1920, 1080).unwrap())
            .unwrap();
        let id = m
            .create_window(output, WorkspaceId(0), Rect::new(0, 0, 1920, 1080).unwrap())
            .unwrap();
        m.maximize(id).unwrap();
        m.mark_restore_unsized(id).unwrap();
        assert!(m.window(id).unwrap().unsized_restore());

        // Taskbar reservation and output movement keep the placeholder unsized.
        m.add_output_with_work_area(
            output,
            Rect::new(0, 0, 1920, 1080).unwrap(),
            Rect::new(0, 0, 1920, 1036).unwrap(),
        )
        .unwrap();
        assert!(m.window(id).unwrap().unsized_restore());
        m.move_output(
            output,
            Rect::new(100, 0, 1920, 1080).unwrap(),
            Rect::new(100, 0, 1920, 1036).unwrap(),
        )
        .unwrap();
        assert!(m.window(id).unwrap().unsized_restore());

        // Restoring and pure-moving keeps it unsized; changing size or confirming clears it.
        m.restore(id).unwrap();
        m.move_resize(id, output, Rect::new(220, 0, 1920, 1036).unwrap())
            .unwrap();
        assert!(m.window(id).unwrap().unsized_restore());
        m.move_resize(id, output, Rect::new(220, 0, 800, 600).unwrap())
            .unwrap();
        assert!(!m.window(id).unwrap().unsized_restore());

        m.mark_restore_unsized(id).unwrap();
        m.resize(
            id,
            Rect::new(220, 0, 700, 500).unwrap(),
            ResizeEdge::BottomRight,
        )
        .unwrap();
        assert!(!m.window(id).unwrap().unsized_restore());

        m.mark_restore_unsized(id).unwrap();
        m.confirm_floating_size(id).unwrap();
        assert!(!m.window(id).unwrap().unsized_restore());
    }
}
