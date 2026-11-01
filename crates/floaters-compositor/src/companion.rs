//! The compositor owns the optional shell child; dropping the session stops and reaps it.
use anyhow::{Context, Result};
use std::{
    ffi::OsStr,
    process::{Child, Command},
};

pub(crate) struct Companion(Child);
impl Companion {
    pub(crate) fn start(enabled: bool, socket: &OsStr) -> Result<Option<Self>> {
        if !enabled {
            return Ok(None);
        }
        let executable = std::env::current_exe()?.with_file_name("floaters-shell");
        let child = Command::new(&executable)
            .env("WAYLAND_DISPLAY", socket)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .env("XDG_CURRENT_DESKTOP", "Floaters")
            .spawn()
            .with_context(|| {
                format!(
                    "start {}; build with cargo build --workspace --bins",
                    executable.display()
                )
            })?;
        Ok(Some(Self(child)))
    }
}
impl Drop for Companion {
    fn drop(&mut self) {
        match self.0.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => tracing::warn!(?error, "query shell child"),
        }
        if let Err(error) = self.0.kill() {
            tracing::warn!(?error, "stop shell child");
        }
        if let Err(error) = self.0.wait() {
            tracing::warn!(?error, "reap shell child");
        }
    }
}
