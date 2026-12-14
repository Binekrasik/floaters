//! `ScreenCast` capture coordination between the D-Bus portal backend, Wayland capture client,
//! `PipeWire` video streams and the regular-desktop source picker UI.
pub mod capture;
pub mod pipewire;

use std::sync::{Arc, Mutex, PoisonError};

/// Portal source type bitmask (`org.freedesktop.impl.portal.ScreenCast`).
pub const SOURCE_TYPE_MONITOR: u32 = 1;
/// Window capture source type bit.
pub const SOURCE_TYPE_WINDOW: u32 = 2;

/// Portal cursor mode bitmask (`org.freedesktop.impl.portal.ScreenCast`).
pub const CURSOR_MODE_HIDDEN: u32 = 1;
/// Cursor composited into the video stream.
pub const CURSOR_MODE_EMBEDDED: u32 = 2;
/// Cursor sent separately via `PipeWire` `SPA_META_Cursor`.
pub const CURSOR_MODE_METADATA: u32 = 4;

/// How the cursor is represented in a screencast stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorMode {
    /// Cursor is omitted from the stream.
    Hidden,
    /// Cursor is composited directly onto frames (`paint_cursors`).
    Embedded,
    /// Cursor position and bitmap are sent as `PipeWire` metadata.
    Metadata,
}

impl CursorMode {
    /// Converts a portal `cursor_mode` bitmask value.
    pub const fn from_portal(bits: u32) -> Option<Self> {
        match bits {
            CURSOR_MODE_HIDDEN => Some(Self::Hidden),
            CURSOR_MODE_EMBEDDED => Some(Self::Embedded),
            CURSOR_MODE_METADATA => Some(Self::Metadata),
            _ => None,
        }
    }
}

/// Information about a live output advertised by `wl_output` v4 + `zxdg_output_v1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    /// Wayland `wl_output` global name.
    pub global_name: u32,
    /// Connector name (e.g. `DP-1`, `HEADLESS-1`).
    pub name: String,
    /// Human-readable description from `wl_output.description`.
    pub description: String,
    /// Logical top-left position on the desktop.
    pub position: (i32, i32),
    /// Logical size in pixels.
    pub size: (u32, u32),
    /// Mode refresh rate in millihertz (0 if unknown).
    pub refresh_mhz: u32,
}

impl OutputInfo {
    /// Display title for the picker row.
    pub fn label(&self) -> String {
        if !self.description.is_empty() {
            self.description.clone()
        } else if !self.name.is_empty() {
            self.name.clone()
        } else {
            format!("Display {}", self.global_name)
        }
    }

    /// Secondary detail line for the picker row.
    pub fn detail(&self) -> String {
        let (w, h) = self.size;
        if !self.name.is_empty() && self.name != self.label() {
            format!("{}  {w} × {h}", self.name)
        } else {
            format!("{w} × {h}")
        }
    }
}

/// App ID of the source picker window, which the picker leaves out of its window list.
pub const PICKER_APP_ID: &str = "floaters-portal-picker";

/// Information about a live mapped toplevel from `ext-foreign-toplevel-list-v1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// Stable unique identifier from `ext_foreign_toplevel_handle_v1.identifier`.
    pub identifier: String,
    /// Current window title.
    pub title: String,
    /// Application ID.
    pub app_id: String,
}

impl WindowInfo {
    /// Display title for the picker row.
    pub fn label(&self) -> String {
        if !self.title.is_empty() {
            self.title.clone()
        } else if !self.app_id.is_empty() {
            self.app_id.clone()
        } else {
            String::from("Untitled window")
        }
    }

    /// Secondary detail line for the picker row.
    pub fn detail(&self) -> String {
        if !self.app_id.is_empty() && self.app_id != self.label() {
            self.app_id.clone()
        } else {
            String::from("Application window")
        }
    }
}

/// Snapshot of available capture sources on the compositor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceCatalog {
    /// Connected outputs in order.
    pub outputs: Vec<OutputInfo>,
    /// Mapped toplevel windows in order.
    pub windows: Vec<WindowInfo>,
}

/// One source chosen by the user or restored from `restore_data`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectedSource {
    /// Output connector name (matching `wl_output.name`).
    Monitor(String),
    /// Foreign toplevel handle identifier.
    Window(String),
}

/// Request from the `ScreenCast` portal backend to show the source picker dialog.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the ScreenCast SelectSources boolean options"
)]
pub struct PickerRequest {
    /// Human-readable requester name (e.g. "OBS Studio").
    pub requester_name: String,
    /// Allow selecting outputs.
    pub allow_monitors: bool,
    /// Allow selecting windows.
    pub allow_windows: bool,
    /// Allow selecting more than one source.
    pub multiple: bool,
    /// Whether the requester asked for persistent permission (`persist_mode > 0`).
    pub persist_requested: bool,
    /// Channel carrying the user's decision back to the D-Bus method handler.
    pub reply: async_channel::Sender<PickerAnswer>,
}

/// User's response from the source picker dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerAnswer {
    /// User clicked Select with one or more sources.
    Selected {
        /// Chosen sources.
        sources: Vec<SelectedSource>,
        /// Whether the user allowed persisting the selection.
        persist: bool,
    },
    /// User clicked Close, the top-right close button, or Escape (or the portal closed the request).
    Cancelled,
}

/// Metadata returned once a `PipeWire` stream has a node ID.
#[derive(Clone, Debug)]
pub struct StartedStream {
    /// Local stream ID used to stop the stream on session close.
    pub stream_id: u64,
    /// `PipeWire` node ID.
    pub node_id: u32,
    /// `PipeWire` `object.serial`.
    pub object_serial: u64,
    /// Portal `source_type` (`1` = monitor, `2` = window).
    pub source_type: u32,
    /// Output logical position (monitors only).
    pub position: Option<(i32, i32)>,
    /// Logical dimensions `(width, height)`.
    pub size: (i32, i32),
}

/// Commands sent from the D-Bus `ScreenCast` backend to the Wayland event loop.
#[derive(Debug)]
pub enum ScreencastCommand {
    /// Show the regular-desktop source picker dialog.
    OpenPicker(PickerRequest),
    /// Dismiss the currently open picker dialog (e.g. `Request.Close`).
    CancelPicker,
    /// Start capturing `source` and streaming it to `PipeWire`.
    StartStream {
        /// Which monitor or window to capture.
        source: SelectedSource,
        /// Cursor handling mode.
        cursor_mode: CursorMode,
        /// Reply channel receiving node metadata once `PipeWire` assigns a node ID.
        reply: async_channel::Sender<Result<StartedStream, String>>,
        /// Notified if the source stops or `PipeWire` fails while streaming.
        closed: async_channel::Sender<()>,
    },
    /// Stop an active stream and destroy its `PipeWire` node.
    StopStream(u64),
}

type Waker = Arc<dyn Fn() + Send + Sync>;

struct Inner {
    catalog: Mutex<SourceCatalog>,
    commands: Mutex<Vec<ScreencastCommand>>,
    waker: Mutex<Option<Waker>>,
}

/// Thread-safe handle shared between the D-Bus `ScreenCast` backend and the Wayland UI/capture loop.
#[derive(Clone)]
pub struct ScreencastHub {
    inner: Arc<Inner>,
}

impl Default for ScreencastHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreencastHub {
    /// Creates an empty screencast hub.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                catalog: Mutex::new(SourceCatalog::default()),
                commands: Mutex::new(Vec::new()),
                waker: Mutex::new(None),
            }),
        }
    }

    /// Registers the waker that nudges the Wayland event loop when commands arrive.
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        *self
            .inner
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(waker));
    }

    /// Replaces the live catalog of outputs and mapped toplevels.
    pub fn set_catalog(&self, catalog: SourceCatalog) {
        *self
            .inner
            .catalog
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = catalog;
    }

    /// Returns a snapshot of the current outputs and mapped toplevels.
    pub fn catalog(&self) -> SourceCatalog {
        self.inner
            .catalog
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Queues `command` for the Wayland event loop and wakes it.
    pub fn send(&self, command: ScreencastCommand) {
        self.inner
            .commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(command);
        let waker = self
            .inner
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    /// Drains all pending commands on the Wayland thread.
    pub fn drain_commands(&self) -> Vec<ScreencastCommand> {
        std::mem::take(
            &mut *self
                .inner
                .commands
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}
