//! Where frames go and input comes from: DRM, a parent Wayland session, or offscreen buffers.
pub(crate) mod drm;
pub(crate) mod headless;
pub(crate) mod kmscon;
pub(crate) mod nested;
