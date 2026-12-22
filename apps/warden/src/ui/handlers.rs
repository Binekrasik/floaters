//! Wayland events, routed to the dialog and the picker.
use super::{Runtime, dialog::Message, keys};
use crate::{
    prompt::Action,
    screencast::{
        PickerAnswer,
        capture::{CaptureFrameTag, CaptureSessionTag, ToplevelTag},
    },
};
use floaters_protocols::client::{
    floaters_prompt_manager_v1::FloatersPromptManagerV1,
    floaters_prompt_v1::{self, FloatersPromptV1},
};
use smithay_client_toolkit::{
    compositor::CompositorHandler,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{
            KeyEvent as SctkKeyEvent, KeyboardHandler, Keymap, Modifiers as SctkModifiers,
            RawModifiers,
        },
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
    },
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
        xdg::window::{Window, WindowConfigure, WindowHandler},
    },
    shm::{Shm, ShmHandler},
};
use thornyui_app::{Input, Size, WindowId};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{
        wl_buffer::WlBuffer, wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer,
        wl_seat::WlSeat, wl_shm_pool::WlShmPool, wl_surface::WlSurface, wl_touch::WlTouch,
    },
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
};

impl CompositorHandler for Runtime {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        factor: i32,
    ) {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.layer.wl_surface() == surface)
        {
            active.scale = factor.max(1);
            active.needs_draw = true;
            if let Some((width, height)) = active.size {
                #[expect(clippy::cast_precision_loss, reason = "small integers")]
                active.host.resized(
                    WindowId::MAIN,
                    Size::new(width as f32, height as f32),
                    active.scale as f32,
                );
            }
        } else if let Some(picker) = self
            .picker
            .as_mut()
            .filter(|picker| picker.window.wl_surface() == surface)
        {
            picker.scale = factor.max(1);
            picker.needs_draw = true;
            if let Some((width, height)) = picker.size {
                #[expect(clippy::cast_precision_loss, reason = "small integers")]
                picker.host.resized(
                    WindowId::MAIN,
                    Size::new(width as f32, height as f32),
                    picker.scale as f32,
                );
            }
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wayland_client::protocol::wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.layer.wl_surface() == surface)
        {
            active.frame_pending = false;
        } else if let Some(picker) = self
            .picker
            .as_mut()
            .filter(|picker| picker.window.wl_surface() == surface)
        {
            picker.frame_pending = false;
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl LayerShellHandler for Runtime {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if let Some(active) = self.active.as_ref().filter(|active| active.layer == *layer) {
            tracing::warn!("the compositor closed the prompt surface");
            self.hub.act(active.id, active.revision, Action::Cancel);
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
        if let Some(active) = self.active.as_mut().filter(|active| active.layer == *layer) {
            let (width, height) = configure.new_size;
            let size = (
                if width == 0 {
                    active.requested.0
                } else {
                    width
                },
                if height == 0 {
                    active.requested.1
                } else {
                    height
                },
            );
            active.size = Some(size);
            active.needs_draw = true;
            #[expect(clippy::cast_precision_loss, reason = "small integers")]
            active.host.resized(
                WindowId::MAIN,
                Size::new(size.0 as f32, size.1 as f32),
                active.scale as f32,
            );
        }
    }
}

impl WindowHandler for Runtime {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.window == *window)
        {
            self.close_picker(PickerAnswer::Cancelled);
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        _: WindowConfigure,
        _: u32,
    ) {
        // The picker has a fixed size, its content's, whatever size the compositor suggests.
        if let Some(picker) = self
            .picker
            .as_mut()
            .filter(|picker| picker.window == *window)
            && picker.size != Some(picker.requested)
        {
            let size = picker.requested;
            picker.size = Some(size);
            picker.needs_draw = true;
            #[expect(clippy::cast_precision_loss, reason = "small integers")]
            picker.host.resized(
                WindowId::MAIN,
                Size::new(size.0 as f32, size.1 as f32),
                picker.scale as f32,
            );
        }
    }
}

impl SeatHandler for Runtime {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard if self.keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => self.keyboard = Some(keyboard),
                    Err(error) => tracing::warn!(%error, "bind the keyboard"),
                }
            }
            Capability::Pointer if self.pointer.is_none() => {
                match self.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => self.pointer = Some(pointer),
                    Err(error) => tracing::warn!(%error, "bind the pointer"),
                }
            }
            Capability::Touch if self.touch.is_none() => match self.seats.get_touch(qh, &seat) {
                Ok(touch) => self.touch = Some(touch),
                Err(error) => tracing::warn!(%error, "bind the touchscreen"),
            },
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.keyboard.take() {
                    keyboard.release();
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self.pointer.take() {
                    pointer.release();
                }
            }
            Capability::Touch => {
                if let Some(touch) = self.touch.take() {
                    touch.release();
                }
                if !self.touches.is_empty() {
                    self.touches.clear();
                    self.input(Input::TouchCancel);
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl KeyboardHandler for Runtime {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[smithay_client_toolkit::seat::keyboard::Keysym],
    ) {
        if self.is_active_surface(surface)
            && let Some(active) = &mut self.active
        {
            active.host.focus(WindowId::MAIN, true);
        } else if self.is_picker_surface(surface)
            && let Some(picker) = &mut self.picker
        {
            picker.host.focus(WindowId::MAIN, true);
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
    ) {
        if self.is_active_surface(surface)
            && let Some(active) = &mut self.active
        {
            active.host.focus(WindowId::MAIN, false);
        } else if self.is_picker_surface(surface)
            && let Some(picker) = &mut self.picker
        {
            picker.host.focus(WindowId::MAIN, false);
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.input(Input::Key(floaters_ui::keys::key_event(
            &event,
            true,
            false,
            self.modifiers,
        )));
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.input(Input::Key(floaters_ui::keys::key_event(
            &event,
            true,
            true,
            self.modifiers,
        )));
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: SctkKeyEvent,
    ) {
        self.input(Input::Key(floaters_ui::keys::key_event(
            &event,
            false,
            false,
            self.modifiers,
        )));
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        self.modifiers = floaters_ui::keys::modifiers(modifiers);
        let changed = self.caps_lock != modifiers.caps_lock || self.layout != layout;
        self.caps_lock = modifiers.caps_lock;
        self.layout = layout;
        self.input(Input::Modifiers(self.modifiers));
        if changed {
            let message = self.keyboard_message();
            if let Some(active) = &self.active {
                let _ = active.host.proxy().send(message);
            }
        }
    }

    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.layouts = keys::layouts(&keymap.as_string());
        let message = self.keyboard_message();
        if let Some(active) = &self.active {
            let _ = active.host.proxy().send(message);
        }
    }
}

impl PointerHandler for Runtime {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if !self.is_active_surface(&event.surface) && !self.is_picker_surface(&event.surface) {
                continue;
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "surface coordinates are small"
            )]
            let (x, y) = (event.position.0 as f32, event.position.1 as f32);
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.input_for(&event.surface, Input::PointerMoved { x, y });
                }
                PointerEventKind::Leave { .. } => {
                    self.input_for(&event.surface, Input::PointerLeft);
                }
                PointerEventKind::Press { button, .. }
                | PointerEventKind::Release { button, .. } => {
                    let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                    if let PointerEventKind::Press { serial, .. } = event.kind {
                        self.press_serial = Some(serial);
                    }
                    self.input_for(&event.surface, Input::PointerMoved { x, y });
                    self.input_for(
                        &event.surface,
                        Input::PointerButton {
                            button: keys::pointer_button(button),
                            pressed,
                        },
                    );
                }
                PointerEventKind::Axis {
                    time,
                    horizontal,
                    vertical,
                    ..
                } => {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "scroll deltas are small logical values"
                    )]
                    let scroll = Input::Scroll {
                        delta_x: horizontal.absolute as f32,
                        delta_y: vertical.absolute as f32,
                        unit: thornyui_app::ScrollUnit::Pixels,
                        source: thornyui_app::ScrollSource::Wheel,
                        stop_x: horizontal.stop,
                        stop_y: vertical.stop,
                        time_ms: time,
                    };
                    self.input_for(&event.surface, scroll);
                }
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "touch surface coordinates are small logical positions"
)]
impl TouchHandler for Runtime {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        serial: u32,
        time: u32,
        surface: WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        if self.is_active_surface(&surface) {
            self.touches.insert(id);
            self.press_serial = Some(serial);
            if let Some(active) = &mut self.active {
                active.host.input(
                    WindowId::MAIN,
                    Input::TouchDown {
                        id,
                        x: position.0 as f32,
                        y: position.1 as f32,
                        time_ms: time,
                    },
                );
            }
        } else if self.is_picker_surface(&surface) {
            self.picker_touches.insert(id);
            self.press_serial = Some(serial);
            if let Some(picker) = &mut self.picker {
                picker.host.input(
                    WindowId::MAIN,
                    Input::TouchDown {
                        id,
                        x: position.0 as f32,
                        y: position.1 as f32,
                        time_ms: time,
                    },
                );
            }
        }
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: u32,
        time: u32,
        id: i32,
    ) {
        if self.touches.remove(&id)
            && let Some(active) = &mut self.active
        {
            active
                .host
                .input(WindowId::MAIN, Input::TouchUp { id, time_ms: time });
        } else if self.picker_touches.remove(&id)
            && let Some(picker) = &mut self.picker
        {
            picker
                .host
                .input(WindowId::MAIN, Input::TouchUp { id, time_ms: time });
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        time: u32,
        id: i32,
        position: (f64, f64),
    ) {
        if self.touches.contains(&id)
            && let Some(active) = &mut self.active
        {
            active.host.input(
                WindowId::MAIN,
                Input::TouchMotion {
                    id,
                    x: position.0 as f32,
                    y: position.1 as f32,
                    time_ms: time,
                },
            );
        } else if self.picker_touches.contains(&id)
            && let Some(picker) = &mut self.picker
        {
            picker.host.input(
                WindowId::MAIN,
                Input::TouchMotion {
                    id,
                    x: position.0 as f32,
                    y: position.1 as f32,
                    time_ms: time,
                },
            );
        }
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64) {}

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch) {
        if !self.touches.is_empty() {
            self.touches.clear();
            self.input(Input::TouchCancel);
        }
    }
}

impl OutputHandler for Runtime {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.capture.catalog_dirty = true;
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.capture.catalog_dirty = true;
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {
        self.capture.catalog_dirty = true;
    }
}

impl ShmHandler for Runtime {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Runtime {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![OutputState, SeatState];
}

impl Dispatch<FloatersPromptManagerV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &FloatersPromptManagerV1,
        _: <FloatersPromptManagerV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<FloatersPromptV1, ()> for Runtime {
    fn event(
        runtime: &mut Self,
        prompt: &FloatersPromptV1,
        event: floaters_prompt_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(active) = runtime
            .active
            .as_mut()
            .filter(|active| active.prompt.as_ref() == Some(prompt))
        else {
            return;
        };
        match event {
            floaters_prompt_v1::Event::Activated => {
                tracing::info!(id = %active.id, "secure mode active");
                let _ = active.host.proxy().send(Message::Activated);
            }
            floaters_prompt_v1::Event::Deferred => {
                tracing::info!(id = %active.id, "prompt deferred until the user opens it");
            }
            floaters_prompt_v1::Event::Closed { reason } => {
                tracing::warn!(id = %active.id, ?reason, "the compositor ended the prompt");
                let (id, revision) = (active.id, active.revision);
                runtime.hub.act(id, revision, Action::Cancel);
            }
            floaters_prompt_v1::Event::Ping { serial } => prompt.pong(serial),
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Runtime {
    fn event(
        runtime: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        runtime.capture.handle_toplevel_list_event(event);
    }

    wayland_client::event_created_child!(Runtime, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, {
            // Wayland requires a unique tag for each server-created toplevel handle; the macro
            // cannot access `runtime`, so we use a process-wide monotonic counter.
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            ToplevelTag(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        })
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ToplevelTag> for Runtime {
    fn event(
        runtime: &mut Self,
        _: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        tag: &ToplevelTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        runtime.capture.handle_toplevel_event(*tag, event);
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &ExtOutputImageCaptureSourceManagerV1,
        _: <ExtOutputImageCaptureSourceManagerV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelImageCaptureSourceManagerV1,
        _: <ExtForeignToplevelImageCaptureSourceManagerV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCaptureSourceV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &ExtImageCaptureSourceV1,
        _: <ExtImageCaptureSourceV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &ExtImageCopyCaptureManagerV1,
        _: <ExtImageCopyCaptureManagerV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, CaptureSessionTag> for Runtime {
    fn event(
        runtime: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        tag: &CaptureSessionTag,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        runtime
            .capture
            .handle_session_event(*tag, event, runtime.shm.wl_shm(), qh);
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u64> for Runtime {
    fn event(
        runtime: &mut Self,
        _: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        stream_id: &u64,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        runtime
            .capture
            .handle_cursor_session_event(*stream_id, &event, runtime.shm.wl_shm(), qh);
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, CaptureFrameTag> for Runtime {
    fn event(
        runtime: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        tag: &CaptureFrameTag,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        runtime
            .capture
            .handle_frame_event(*tag, &event, runtime.shm.wl_shm(), qh);
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: <ZwpLinuxDmabufV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        _: <ZwpLinuxBufferParamsV1 as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &WlShmPool,
        _: <WlShmPool as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for Runtime {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: <WlBuffer as wayland_client::Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
