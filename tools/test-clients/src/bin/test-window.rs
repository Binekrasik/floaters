//! Accelerated Wayland client for visually checking composition, decorations and resize.
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::renderer::{Bind, Frame, Renderer, Texture},
    utils::{Rectangle, Transform},
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::wayland::EventLoopBuilderExtWayland,
    window::{Window, WindowId},
};

#[derive(Default)]
struct Demo {
    window: Option<Rc<Window>>,
    renderer: Option<VulkanRenderer>,
    dirty: bool,
    failure: Option<Box<dyn std::error::Error>>,
}
impl Demo {
    fn draw(&mut self) -> Result<bool, Box<dyn std::error::Error>> {
        let renderer = self.renderer.as_mut().ok_or("renderer is unavailable")?;
        let Some(mut target) = renderer.acquire_window()? else {
            return Ok(false);
        };
        let mut framebuffer = renderer.bind(&mut target)?;
        let width = i32::try_from(framebuffer.width())?;
        let height = i32::try_from(framebuffer.height())?;
        let mut frame =
            renderer.render(&mut framebuffer, (width, height).into(), Transform::Normal)?;
        frame.clear(
            [0.08, 0.11, 0.16, 1.0].into(),
            &[Rectangle::from_size((width, height).into())],
        )?;
        for (index, color) in [
            [0.0, 0.45, 0.85, 1.0],
            [0.0, 0.68, 0.48, 1.0],
            [0.95, 0.65, 0.15, 1.0],
            [0.85, 0.18, 0.25, 1.0],
        ]
        .into_iter()
        .enumerate()
        {
            let col = i32::try_from(index % 2)?;
            let row = i32::try_from(index / 2)?;
            let size = ((width / 2 - 36).max(1), (height / 2 - 36).max(1));
            frame.draw_solid(
                Rectangle::new(
                    (24 + col * width / 2, 24 + row * height / 2).into(),
                    size.into(),
                ),
                &[Rectangle::from_size(size.into())],
                color.into(),
            )?;
        }
        let _completion = frame.finish()?;
        Ok(true)
    }
}
impl ApplicationHandler for Demo {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let window = Rc::new(
                event_loop.create_window(
                    Window::default_attributes()
                        .with_title("Floaters Vulkan client")
                        .with_inner_size(winit::dpi::LogicalSize::new(640, 400)),
                )?,
            );
            self.renderer = Some(VulkanRenderer::new_window(Rc::clone(&window))?);
            self.window = Some(window);
            self.dirty = true;
            Ok(())
        })();
        if let Err(error) = result {
            self.failure = Some(error);
            event_loop.exit();
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => self.dirty = true,
            WindowEvent::RedrawRequested => match self.draw() {
                Ok(finished) => self.dirty = !finished,
                Err(error) => {
                    self.failure = Some(error);
                    event_loop.exit();
                }
            },
            _ => {}
        }
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.dirty {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(1),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::builder().with_wayland().build()?;
    let mut application = Demo::default();
    event_loop.run_app(&mut application)?;
    application.failure.map_or(Ok(()), Err)
}
