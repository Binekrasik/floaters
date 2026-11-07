//! Wayland callbacks update shell state; the outer event loop owns drawing and retry scheduling.
use crate::{Shell, ui};
use floaters_ipc::WindowAction;
use smithay_client_toolkit::{
    compositor::CompositorHandler,
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, QueueHandle,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};

impl CompositorHandler for Shell {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(panel) = self
            .panels
            .iter_mut()
            .find(|panel| panel.window.layer.wl_surface() == surface)
        {
            panel.frame_done();
        } else if let Some(launcher) = self
            .launcher
            .as_mut()
            .filter(|launcher| launcher.surface.window.layer.wl_surface() == surface)
        {
            launcher.surface.frame_done();
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.create_panel(output);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.panels.retain(|panel| panel.output != output);
        if self
            .launcher
            .as_ref()
            .is_some_and(|launcher| launcher.surface.output == output)
        {
            self.close_launcher();
        }
    }
}

impl LayerShellHandler for Shell {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self
            .launcher
            .as_ref()
            .is_some_and(|launcher| launcher.surface.window.layer == *layer)
        {
            self.close_launcher();
        } else {
            self.panels.retain(|panel| panel.window.layer != *layer);
        }
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let surface = self
            .panels
            .iter_mut()
            .find(|panel| panel.window.layer == *layer)
            .or_else(|| {
                self.launcher
                    .as_mut()
                    .filter(|launcher| launcher.surface.window.layer == *layer)
                    .map(|launcher| &mut launcher.surface)
            });
        if let Some(surface) = surface
            && let Err(error) = surface.configure(configure.new_size)
        {
            self.failure = Some(error);
            self.exit = true;
        }
    }
}

impl SeatHandler for Shell {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        queue: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            match self.seat_state.get_keyboard(queue, &seat, None) {
                Ok(keyboard) => self.keyboard = Some(keyboard),
                Err(error) => {
                    self.failure = Some(error.into());
                    self.exit = true;
                }
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat_state.get_pointer(queue, &seat) {
                Ok(pointer) => self.pointer = Some(pointer),
                Err(error) => {
                    self.failure = Some(error.into());
                    self.exit = true;
                }
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
        }
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            pointer.release();
            self.hover = None;
            self.pressed = None;
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for Shell {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if self
            .launcher
            .as_ref()
            .is_some_and(|launcher| launcher.surface.window.layer.wl_surface() == surface)
        {
            self.close_launcher();
        }
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        if self.launcher.is_none() {
            return;
        }
        match event.keysym {
            Keysym::Escape => self.close_launcher(),
            Keysym::Return | Keysym::KP_Enter => self.launch_selected(),
            Keysym::Up => self.move_selection(-1),
            Keysym::Down => self.move_selection(1),
            Keysym::Page_Up => self.move_selection(-8),
            Keysym::Page_Down => self.move_selection(8),
            _ => {
                if let Some(launcher) = &mut self.launcher {
                    if event.keysym == Keysym::BackSpace {
                        launcher.query.pop();
                    } else if let Some(text) = event.utf8 {
                        let remaining = 128usize.saturating_sub(launcher.query.chars().count());
                        launcher.query.extend(
                            text.chars()
                                .filter(|character| !character.is_control())
                                .take(remaining),
                        );
                    }
                    launcher.selected = 0;
                    launcher.first = 0;
                    launcher.status = None;
                    launcher.surface.dirty = true;
                }
            }
        }
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _: u32,
    ) {
    }
    fn repeat_key(
        &mut self,
        connection: &Connection,
        queue: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.press_key(connection, queue, keyboard, serial, event);
    }
}

impl PointerHandler for Shell {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.hover = Some((event.surface.clone(), event.position));
                    self.dirty_panels();
                }
                PointerEventKind::Leave { .. } => {
                    self.hover = None;
                    self.dirty_panels();
                }
                PointerEventKind::Press {
                    button: 0x110 | 0x111,
                    ..
                } => {
                    self.pressed = Some(event.surface.clone());
                }
                PointerEventKind::Release { button, .. } => {
                    if self.pressed.take().as_ref() == Some(&event.surface) {
                        self.click(&event.surface, event.position, button);
                    }
                }
                PointerEventKind::Axis { vertical, .. }
                    if self.launcher.as_ref().is_some_and(|launcher| {
                        launcher.surface.window.layer.wl_surface() == &event.surface
                    }) && vertical.absolute != 0.0 =>
                {
                    self.move_selection(if vertical.absolute > 0.0 { 1 } else { -1 });
                }
                PointerEventKind::Press { .. } | PointerEventKind::Axis { .. } => {}
            }
        }
    }
}

impl Shell {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Pointer row indices are clipped to the configured launcher rectangle"
    )]
    fn click(&mut self, surface: &wl_surface::WlSurface, position: (f64, f64), button: u32) {
        if let Some(panel) = self
            .panels
            .iter()
            .find(|panel| panel.window.layer.wl_surface() == surface)
        {
            let size = panel.window.size.get();
            if button == 0x110 && position.0 < 72.0 {
                self.toggle_launcher(panel.output.clone());
            } else if button == 0x110 && position.0 >= f64::from(size.0.saturating_sub(90)) {
                self.action(WindowAction::ShowDesktop, None);
            } else if let Some(task) = ui::task_buttons(&self.snapshot, size.0)
                .iter()
                .find(|task| task.rect.contains(position))
            {
                let active = self.snapshot.focused == Some(task.id)
                    && self
                        .snapshot
                        .windows
                        .iter()
                        .any(|window| window.id == task.id && !window.minimized);
                let action = if button == 0x111 {
                    WindowAction::Close
                } else if active {
                    WindowAction::Minimize
                } else {
                    WindowAction::Activate
                };
                self.action(action, Some(task.id));
            }
            return;
        }
        if button == 0x110
            && let Some(launcher) = &mut self.launcher
            && launcher.surface.window.layer.wl_surface() == surface
            && position.1 >= f64::from(ui::LIST_TOP)
            && position.1 < f64::from(launcher.surface.window.size.get().1.saturating_sub(36))
        {
            let row = ((position.1 - f64::from(ui::LIST_TOP)) / f64::from(ui::ROW_HEIGHT)).floor()
                as usize;
            launcher.selected = launcher.first.saturating_add(row);
            self.launch_selected();
        }
    }
}

delegate_compositor!(Shell);
delegate_output!(Shell);
delegate_seat!(Shell);
delegate_keyboard!(Shell);
delegate_pointer!(Shell);
delegate_layer!(Shell);
delegate_registry!(Shell);
delegate_shm!(Shell);
impl ShmHandler for Shell {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
impl ProvidesRegistryState for Shell {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}
