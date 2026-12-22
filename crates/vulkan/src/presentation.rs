//! Presentation targets guarantee native handle ownership beyond individual handle borrows.
#![allow(
    unsafe_code,
    reason = "The unsafe target contract guarantees native object lifetimes through swapchain retirement"
)]

/// An owned target that reports its latest configured physical size, or zero while unconfigured.
///
/// # Safety
/// The window and display handles must identify the same native objects for the target's lifetime.
/// The implementation must retain both objects. Safe methods and external aliases must not destroy
/// or replace either object while any owning reference to this target remains.
pub unsafe trait PresentationWindow:
    raw_window_handle::HasDisplayHandle + raw_window_handle::HasWindowHandle
{
    /// Current physical dimensions in pixels.
    fn physical_size(&self) -> (u32, u32);
    /// Whether presentation must preserve premultiplied alpha for translucent UI.
    fn transparent(&self) -> bool {
        false
    }
    /// Runs immediately before presentation, allowing window systems to request frame callbacks.
    fn pre_present_notify(&self) {}
}

// SAFETY: Winit keeps the window and its display live until the retained Window is dropped.
unsafe impl PresentationWindow for winit::window::Window {
    fn physical_size(&self) -> (u32, u32) {
        self.inner_size().into()
    }
    fn pre_present_notify(&self) {
        Self::pre_present_notify(self);
    }
}
