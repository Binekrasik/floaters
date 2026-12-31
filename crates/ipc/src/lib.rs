//! Versioned, bounded desktop commands and snapshots. Window IDs are opaque and never reused in a session.
use serde::{Deserialize, Serialize};

pub mod arrangement;
pub mod client;
pub mod config;
pub mod outputs;

pub use client::default_socket_path;

/// Current wire contract version.
pub const VERSION: u32 = 1;
/// Maximum encoded request bytes, including the trailing newline.
pub const MAX_REQUEST: usize = 65_536;
/// Maximum encoded response bytes.
pub const MAX_RESPONSE: usize = 1_048_576;
/// Shell integration contract this crate describes.
///
/// A compositor publishes the contract it implements in [`ShellIntegration::contract`]. A shell
/// treats every capability in it as absent on a compositor reporting a lower value.
pub const SHELL_CONTRACT: u32 = 1;
/// Most window previews one shell surface holds through `floaters_shell_surface_effects_v1`.
pub const MAX_PREVIEW_CARDS: usize = 64;
/// Shortcut events retained in [`ShellIntegration::shortcuts`].
pub const MAX_RECENT_SHORTCUTS: usize = 16;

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
        /// Zero-based place in [`Snapshot::workspaces`]. Any place past the last one creates one
        /// workspace at the end, unless the last one is still empty.
        index: u32,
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
    /// Write an output's last presented frame to a new PNG file, available only on the headless
    /// backend with `--test-input`.
    Capture {
        /// Connector name, such as `Headless-1`.
        output: String,
        /// Absolute path of a file that doesn't exist yet.
        path: String,
    },
}
/// Taskbar pills in layer-local logical pixels, bounded by the panel surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskbarLayout {
    /// Workspace whose windows appear on this taskbar.
    pub workspace: u32,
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
    /// Toggle keeping the window above windows that are not kept on top.
    AlwaysOnTop,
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
    /// Vertical wheel movement at the pointer.
    Wheel {
        /// Movement in 120ths of a notch; positive scrolls down.
        v120: i32,
    },
    /// Linux evdev keyboard code and state.
    Key {
        /// Linux KEY_* code, before the XKB offset.
        code: u32,
        /// True for press, false for release.
        pressed: bool,
    },
    /// Multi-touch contact start in nested logical pixels.
    TouchDown {
        /// Multi-touch slot identifier.
        slot: u32,
        /// Horizontal position.
        x: f64,
        /// Vertical position.
        y: f64,
    },
    /// Multi-touch contact movement in nested logical pixels.
    TouchMotion {
        /// Multi-touch slot identifier.
        slot: u32,
        /// Horizontal position.
        x: f64,
        /// Vertical position.
        y: f64,
    },
    /// Multi-touch contact lift.
    TouchUp {
        /// Multi-touch slot identifier.
        slot: u32,
    },
    /// End of a logically grouped set of touch events.
    TouchFrame,
    /// Cancel all active touch points.
    TouchCancel,
    /// Two fingers scroll on a simulated touchpad, in the open overview only. No distance means
    /// that they lift.
    TouchpadScroll {
        /// Horizontal distance in logical pixels; positive scrolls right.
        dx: f64,
        /// Vertical distance in logical pixels; positive scrolls down.
        dy: f64,
    },
    /// Two fingers start to move apart or together on a simulated touchpad.
    PinchBegin,
    /// The pinching fingers move.
    PinchUpdate {
        /// Horizontal movement of their middle since the last event, in logical pixels.
        dx: f64,
        /// Vertical movement of their middle since the last event, in logical pixels.
        dy: f64,
        /// How far apart they are compared to when they started.
        scale: f64,
    },
    /// The pinching fingers lift.
    PinchEnd,
    /// Fingers start a swipe on a simulated touchpad.
    SwipeBegin {
        /// How many fingers touch it.
        fingers: u32,
    },
    /// The swiping fingers move, in libinput's unaccelerated touchpad units.
    SwipeUpdate {
        /// Horizontal movement since the last event, to the right.
        dx: f64,
        /// Vertical movement since the last event, downwards.
        dy: f64,
    },
    /// The swiping fingers lift.
    SwipeEnd {
        /// Whether the touchpad took the swipe back, as when another finger joins it.
        cancelled: bool,
    },
    /// Stylus proximity enter or leave in nested logical pixels.
    StylusProximity {
        /// Horizontal position.
        x: f64,
        /// Vertical position.
        y: f64,
        /// True when entering proximity, false when leaving.
        in_proximity: bool,
    },
    /// Stylus movement and optional artist-mode axes in nested logical pixels.
    StylusMotion {
        /// Horizontal position.
        x: f64,
        /// Vertical position.
        y: f64,
        /// Normalized contact pressure in `0.0..=1.0`.
        #[serde(default)]
        pressure: Option<f64>,
        /// X tilt angle in degrees (`-90.0..=90.0`).
        #[serde(default)]
        tilt_x: Option<f64>,
        /// Y tilt angle in degrees (`-90.0..=90.0`).
        #[serde(default)]
        tilt_y: Option<f64>,
        /// Normalized hover distance in `0.0..=1.0`.
        #[serde(default)]
        distance: Option<f64>,
    },
    /// Stylus tip contact state change in nested logical pixels.
    StylusTip {
        /// Horizontal position.
        x: f64,
        /// Vertical position.
        y: f64,
        /// True when the tip lands on the screen, false when lifted.
        down: bool,
        /// Optional normalized pressure on tip contact or release.
        #[serde(default)]
        pressure: Option<f64>,
    },
    /// Stylus barrel or tool button state change.
    StylusButton {
        /// Linux `BTN_STYLUS` or button code.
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
    /// Identity of the active workspace, one of [`Snapshot::workspaces`].
    pub workspace: u32,
    /// Identities of every workspace, left to right.
    #[serde(default)]
    pub workspaces: Vec<u32>,
    /// Whether the workspace overview is open.
    #[serde(default)]
    pub overview: bool,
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
    /// Shell contract, effect capabilities and recent shortcuts. Zeroed by an older compositor.
    #[serde(default)]
    pub shell: ShellIntegration,
    /// Keyboard layouts and the open Super+Space layout switcher.
    #[serde(default)]
    pub keyboard: KeyboardLayouts,
}
/// The keymap's layouts, the active one and the open Super+Space switcher session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardLayouts {
    /// Layouts in keymap order. Indices elsewhere refer to this list.
    pub layouts: Vec<KeyboardLayout>,
    /// Index of the active layout.
    pub active: u32,
    /// The switcher session while Super is held after Super+Space, drawn by the shell.
    pub switcher: Option<LayoutSwitcher>,
}
/// One layout of the keymap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardLayout {
    /// XKB layout name such as `cz`, empty when the keymap came from XKB's built-in defaults.
    pub layout: String,
    /// XKB variant such as `qwerty`, empty for the layout's default variant.
    pub variant: String,
    /// Human-readable name from the XKB data, such as `Czech (QWERTY)`.
    pub name: String,
}
/// An open layout switcher session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutSwitcher {
    /// Output to show the switcher on, by identity from [`Snapshot::outputs`], when one is known.
    pub output: Option<u32>,
    /// Layout indices from the most to the least recently used, fixed for the session.
    pub order: Vec<u32>,
    /// Selected layout index, which becomes active when Super is released.
    pub selected: u32,
}
/// What the compositor offers its shell and what is in effect now.
///
/// Republished through the snapshot watch on every change, including configuration reloads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellIntegration {
    /// Implemented contract version; zero means none of the shell extensions exist.
    pub contract: u32,
    /// Whether surfaces can set a rounded blur region through `floaters_shell_surface_v1`.
    pub shaped_regions: bool,
    /// Whether backdrop blur is enabled in the active configuration.
    pub blur_enabled: bool,
    /// Layer namespaces selected for backdrop blur.
    pub blur_namespaces: Vec<String>,
    /// The newest shortcuts for the shell to handle, oldest first, at most
    /// [`MAX_RECENT_SHORTCUTS`]. Compare [`ShortcutEvent::sequence`] to skip ones already handled.
    pub shortcuts: Vec<ShortcutEvent>,
}
/// A shell shortcut the compositor consumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShortcutEvent {
    /// Increases by one per event for the compositor's lifetime.
    pub sequence: u64,
    /// The output Start or the taskbar should act on, when one is known.
    pub output: Option<u32>,
    /// What the user pressed.
    pub shortcut: ShellShortcut,
}
/// Keyboard shortcuts and window menu requests the compositor hands to the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShellShortcut {
    /// A Super tap that no other key or pointer binding consumed.
    Start,
    /// Super+T, to enter taskbar navigation.
    Taskbar,
    /// Super+1 through Super+9.
    ActivateApp {
        /// Zero-based button index, 0 through 8.
        index: u8,
    },
    /// A right click on a window's title bar, or the application asking for its window menu.
    WindowMenu {
        /// The window, by opaque identity from [`Snapshot::windows`].
        window: u64,
        /// Where the menu opens, in logical pixels relative to the origin of
        /// [`ShortcutEvent::output`].
        x: i32,
        /// Where the menu opens, as for `x`.
        y: i32,
    },
    /// The volume up key, or a headphone's button or wheel. Repeats while held.
    VolumeUp,
    /// The volume down key, as for [`ShellShortcut::VolumeUp`].
    VolumeDown,
    /// The volume up or down key was let go of.
    VolumeReleased,
    /// The mute key, which mutes the default output or unmutes it.
    VolumeMute,
    /// The microphone mute key, as for [`ShellShortcut::VolumeMute`].
    MicrophoneMute,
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
    /// Identity of the assigned workspace.
    pub workspace: u32,
    /// Assigned output.
    pub output: u32,
    /// Current target rectangle, x/y/width/height in logical pixels.
    pub geometry: [i64; 4],
    /// Whether the window is minimized.
    pub minimized: bool,
    /// Placement name.
    pub placement: String,
    /// Whether the window stays above windows that are not kept on top.
    #[serde(default)]
    pub always_on_top: bool,
    /// Theme icon name supplied by the application via `xdg_toplevel_icon_v1`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_name: Option<String>,
    /// Absolute path to a compositor-cached PNG decoded from `xdg_toplevel_icon_v1`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_path: Option<String>,
    /// The process that owns the window. Unknown for X11 windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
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
    /// Connector name such as `DP-1`, empty when unknown. Stable across sessions.
    #[serde(default)]
    pub name: String,
}

/// The current Alt+Tab session: enough for the shell to draw the panel, cards and controls.
///
/// Rectangles are x/y/width/height in logical pixels relative to the origin of [`Switcher::output`],
/// so they match a layer surface anchored to that whole output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switcher {
    /// Output the switcher appears on, by identity from [`Snapshot::outputs`].
    pub output: u32,
    /// Opaque identity of everything on the panel except the selection, hover and press
    /// included. Two
    /// states with the same value draw the same panel, cards, titles and controls.
    pub chrome: u64,
    /// Opaque ID of the window the keyboard selected.
    pub selected: u64,
    /// Window whose card the pointer, stylus or finger is over, close button included.
    #[serde(default)]
    pub hover: Option<u64>,
    /// Window whose card is held down, while the press would still activate it.
    #[serde(default)]
    pub pressed: Option<u64>,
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
    /// Whether the compositor currently blurs behind this surface, apart from load suspension.
    #[serde(default)]
    pub blurred: bool,
    /// Window IDs of the previews this surface's last commit declared.
    #[serde(default)]
    pub previews: Vec<u64>,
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
            hover: Some(u64::MAX),
            pressed: None,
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
    fn snapshots_without_shell_integration_report_no_contract() {
        let snapshot: Snapshot =
            serde_json::from_str(r#"{"workspace":0,"focused":null,"windows":[],"outputs":[]}"#)
                .unwrap();
        assert_eq!(snapshot.shell, ShellIntegration::default());
        assert_eq!(snapshot.shell.contract, 0);
    }

    #[test]
    fn shell_commands_round_trip_with_their_wire_names() {
        let encoded = serde_json::to_value(ShellShortcut::ActivateApp { index: 2 }).unwrap();
        assert_eq!(encoded["type"], "activate_app");
        assert_eq!(encoded["index"], 2);
    }

    #[test]
    fn full_taskbar_layout_fits_a_single_bounded_request() {
        let request = Request {
            version: VERSION,
            command: Command::Taskbar {
                output: u32::MAX,
                layout: TaskbarLayout {
                    workspace: u32::MAX,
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

    #[test]
    fn touch_and_stylus_test_input_events_round_trip() {
        for json in [
            r#"{"type":"touch_down","slot":0,"x":120.5,"y":240.0}"#,
            r#"{"type":"touch_motion","slot":1,"x":140.0,"y":250.0}"#,
            r#"{"type":"touch_up","slot":0}"#,
            r#"{"type":"touch_frame"}"#,
            r#"{"type":"touch_cancel"}"#,
            r#"{"type":"swipe_begin","fingers":3}"#,
            r#"{"type":"swipe_update","dx":-12.5,"dy":3.0}"#,
            r#"{"type":"swipe_end","cancelled":false}"#,
            r#"{"type":"stylus_proximity","x":300.0,"y":200.0,"in_proximity":true}"#,
            r#"{"type":"stylus_motion","x":310.0,"y":210.0,"pressure":0.5,"tilt_x":10.0,"tilt_y":-5.0}"#,
            r#"{"type":"stylus_tip","x":310.0,"y":210.0,"down":true,"pressure":0.75}"#,
            r#"{"type":"stylus_button","code":331,"pressed":true}"#,
        ] {
            let parsed: TestInput = serde_json::from_str(json).expect(json);
            let encoded = serde_json::to_string(&parsed).expect(json);
            let reparsed: TestInput = serde_json::from_str(&encoded).expect(json);
            assert_eq!(
                serde_json::to_value(&parsed).unwrap(),
                serde_json::to_value(&reparsed).unwrap()
            );
        }
    }
}
