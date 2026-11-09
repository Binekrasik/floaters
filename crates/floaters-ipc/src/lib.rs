//! Versioned, bounded desktop commands and snapshots. Window IDs are opaque and never reused in a session.
use serde::{Deserialize, Serialize};

pub mod config;
pub mod config_cli;

/// Current wire contract version.
pub const VERSION: u32 = 1;
/// Maximum encoded request bytes, including the trailing newline.
pub const MAX_REQUEST: usize = 65_536;
/// Maximum encoded response bytes.
pub const MAX_RESPONSE: usize = 1_048_576;

/// One newline-delimited JSON request per connection.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Contract version, checked before executing a command.
    pub version: u32,
    /// Command to execute.
    pub command: Command,
}
/// Supported desktop operations.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Obtain current windows, outputs and focus after connection or shell restart.
    Snapshot,
    /// Keep the connection open and receive the current snapshot, then one more each time it
    /// changes. Each snapshot is a [`Response`] on its own newline-terminated line. Changes
    /// within one compositor IPC turn (about 4 ms) arrive as one snapshot.
    Watch,
    /// Apply an action to a window, or to the focused window when omitted.
    Action {
        /// Requested operation.
        action: WindowAction,
        /// Opaque window ID.
        window: Option<u64>,
    },
    /// Switch the active workspace.
    Workspace {
        /// Workspace index, from 0 to 255.
        index: u8,
    },
    /// Publish the painted taskbar layout for one output.
    Taskbar {
        /// Output identity from the desktop snapshot.
        output: u32,
        /// Pill rectangles used as minimize and restore endpoints.
        layout: TaskbarLayout,
    },
    /// Stop the compositor cleanly.
    Exit,
    /// Inject test events, available only with explicit nested `--test-input` mode.
    TestInput {
        /// Input to route through the shared seat handlers.
        event: TestInput,
    },
}
/// Taskbar pills in layer-local logical pixels, bounded by the panel surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskbarLayout {
    /// Workspace whose windows appear on this taskbar.
    pub workspace: u8,
    /// At most 512 visible taskbar buttons.
    pub buttons: Vec<TaskbarButton>,
}
/// One painted taskbar button and its window identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskbarButton {
    /// Opaque window ID from the desktop snapshot.
    pub window: u64,
    /// Layer-local x/y/width/height in logical pixels.
    pub geometry: [u32; 4],
}
/// Window actions accepted from the shell and command-line tools.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowAction {
    /// Focus, raise and unminimize.
    Activate,
    /// Request that the application closes.
    Close,
    /// Hide without losing placement.
    Minimize,
    /// Toggle maximized placement.
    Maximize,
    /// Restore floating placement.
    Restore,
    /// Toggle fullscreen placement.
    Fullscreen,
    /// Place in the left work-area half.
    SnapLeft,
    /// Place in the right work-area half.
    SnapRight,
    /// Toggle all visible windows out of view.
    ShowDesktop,
    /// Focus the next window.
    Cycle,
}
/// Synthetic input for isolated interactive tests.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TestInput {
    /// Absolute position in nested logical pixels.
    Motion {
        /// Horizontal position.
        x: f64,
        /// Vertical position.
        y: f64,
    },
    /// Relative motion with separate accelerated and unaccelerated deltas.
    RelativeMotion {
        /// Accelerated horizontal delta.
        dx: f64,
        /// Accelerated vertical delta.
        dy: f64,
        /// Unaccelerated horizontal delta.
        dx_unaccel: f64,
        /// Unaccelerated vertical delta.
        dy_unaccel: f64,
    },
    /// Linux button code and state.
    Button {
        /// Linux BTN_* code.
        code: u32,
        /// True for press, false for release.
        pressed: bool,
    },
    /// Linux evdev keyboard code and state.
    Key {
        /// Linux KEY_* code, before the XKB offset.
        code: u32,
        /// True for press, false for release.
        pressed: bool,
    },
}
/// Response shared by all commands.
#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    /// Contract version.
    pub version: u32,
    /// Error when a command was rejected.
    pub error: Option<String>,
    /// Current desktop state when requested.
    pub snapshot: Option<Snapshot>,
}
/// Current desktop state, sufficient to rebuild shell state after a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Active workspace.
    pub workspace: u8,
    /// Whether window animations are still running.
    #[serde(default)]
    pub animating: bool,
    /// Focused opaque window ID.
    pub focused: Option<u64>,
    /// Windows in bottom-to-top stacking order.
    pub windows: Vec<Window>,
    /// Connected output logical areas.
    pub outputs: Vec<Output>,
    /// Visible layer surfaces, including shell panels and launchers.
    #[serde(default)]
    pub layers: Vec<Layer>,
    /// The open Alt+Tab switcher session, drawn by the shell.
    #[serde(default)]
    pub switcher: Option<Switcher>,
    /// The session the next Alt+Tab would open, so the shell can draw it before it is needed.
    /// Absent while a session is open or window animations are running.
    #[serde(default)]
    pub next_switcher: Option<Switcher>,
    /// The session the next Alt+Shift+Tab would open; published under the same conditions as
    /// [`Snapshot::next_switcher`].
    #[serde(default)]
    pub next_switcher_reverse: Option<Switcher>,
}
/// Window metadata without buffer contents or compositor internals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// Session-scoped opaque identity.
    pub id: u64,
    /// Application-provided title, bounded to 128 characters.
    pub title: String,
    /// Application identity, bounded to 128 characters.
    pub app_id: String,
    /// Assigned workspace.
    pub workspace: u8,
    /// Assigned output.
    pub output: u32,
    /// Current target rectangle, x/y/width/height in logical pixels.
    pub geometry: [i64; 4],
    /// Whether the window is minimized.
    pub minimized: bool,
    /// Placement name.
    pub placement: String,
}
/// An output and its current logical area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    /// Output identity.
    pub id: u32,
    /// Current logical bounds, x/y/width/height.
    pub geometry: [i64; 4],
    /// Available normal-window area after panel reservations, in logical pixels.
    pub work_area: [i64; 4],
}

/// The current Alt+Tab session: enough for the shell to draw the panel, cards and controls.
///
/// Rectangles are x/y/width/height in logical pixels relative to the origin of [`Switcher::output`],
/// so they match a layer surface anchored to that whole output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switcher {
    /// Output the switcher appears on, by identity from [`Snapshot::outputs`].
    pub output: u32,
    /// Opaque identity of everything on the panel except the selection. Two
    /// states with the same value draw the same panel, cards, titles and controls.
    pub chrome: u64,
    /// Selected opaque window ID.
    pub selected: u64,
    /// Window whose close button the pointer is over.
    pub close_hover: Option<u64>,
    /// Panel rectangle; the compositor blurs behind it with a 10 px corner radius.
    pub panel: [u32; 4],
    /// Row counter when the windows take more rows than fit, such as "2 / 5".
    pub page: Option<String>,
    /// Visible cards in reading order.
    pub cards: Vec<SwitcherCard>,
}

/// One switcher card. Window titles and application identity come from [`Snapshot::windows`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitcherCard {
    /// Opaque window ID.
    pub window: u64,
    /// Card rectangle.
    pub geometry: [u32; 4],
    /// Close button rectangle.
    pub close: [u32; 4],
    /// Window content rectangle, which the compositor fills with a live image.
    pub preview: [u32; 4],
}

/// Mapped layer metadata without surface handles or pixel contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer {
    /// Client-supplied layer namespace, bounded to 128 characters.
    pub namespace: String,
    /// Assigned output identity.
    pub output: u32,
    /// Global logical x/y/width/height.
    pub geometry: [i64; 4],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_without_animation_status_remain_compatible() {
        let snapshot: Snapshot =
            serde_json::from_str(r#"{"workspace":0,"focused":null,"windows":[],"outputs":[]}"#)
                .unwrap();
        assert!(!snapshot.animating);
        assert_eq!(snapshot.switcher, None);
    }

    #[test]
    fn a_full_switcher_fits_a_snapshot_response() {
        // Cards are at least 1 px tall and wide; a real layout stays far below this count.
        let switcher = Switcher {
            output: u32::MAX,
            chrome: u64::MAX,
            selected: u64::MAX,
            close_hover: Some(u64::MAX),
            panel: [16_000, 16_000, 16_000, 16_000],
            page: Some("1024 / 1024".to_owned()),
            cards: (0..1024)
                .map(|index| SwitcherCard {
                    window: u64::MAX - index,
                    geometry: [16_000, 16_000, 284, 150],
                    close: [16_000, 16_000, 32, 32],
                    preview: [16_000, 16_000, 274, 108],
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&switcher).unwrap();
        assert!(bytes.len() < MAX_RESPONSE / 2);
        let parsed: Switcher = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed, switcher);
    }

    #[test]
    fn full_taskbar_layout_fits_a_single_bounded_request() {
        let request = Request {
            version: VERSION,
            command: Command::Taskbar {
                output: u32::MAX,
                layout: TaskbarLayout {
                    workspace: u8::MAX,
                    buttons: (0..512)
                        .map(|index| TaskbarButton {
                            window: u64::MAX - index,
                            geometry: [16_000, 0, 16, 44],
                        })
                        .collect(),
                },
            },
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!(bytes.len() < MAX_REQUEST);
        let parsed: Request = serde_json::from_slice(&bytes).unwrap();
        let Command::Taskbar { layout, .. } = parsed.command else {
            panic!("taskbar request")
        };
        assert_eq!(layout.buttons.len(), 512);
    }
}
