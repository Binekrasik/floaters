# Floaters

Floaters is a Rust Wayland compositor under development. [design-proposal.md](design-proposal.md) describes its intended desktop scope.

The native backend connects libseat, libinput, DRM/KMS, GBM and Vulkan through calloop. The nested backend presents a Vulkan Wayland swapchain inside another compositor. Mutable desktop state and client input stay on the compositor's event-loop thread. Supported clients include native Wayland and X11 applications, using shared-memory or compatible DMA-BUF buffers. Both backends support surface cropping and scaling through `wp_viewporter` version 1, which Wine's native Wayland driver requires. Viewport state applies on surface commits and determines rendering and input bounds. The native backend advertises explicit synchronization when DRM supports syncobj eventfds.

Window controls include click focus, title-bar dragging, server-border resizing, functional caption buttons, maximize/restore/minimize requests, fullscreen, edge/corner snapping, keyboard window cycling, workspaces and show desktop. Both client and server title bars restore maximized and snapped windows under the pointer after a drag moves at least 8 logical pixels from the press position. A single click, a held press or a drag of less than that distance preserves their placement. Floating windows can move and resize beyond output edges and beneath panels while the cursor stays within the outputs. A window that crosses into another output shows on both. New windows open centred on the primary output, shrunk to fit its work area, and cascade 32 pixels down and right past windows already sitting there. Snapped windows report all four edges as tiled, so client decorations drop their rounded corners. XDG decoration negotiation honors the application's preference for client or server decorations and defaults to server decorations when no preference is set. Negotiated server decorations have cached title text and caption glyphs, distinct focused and unfocused colors, caption-button hover highlights and soft floating-window shadows. Their floating borders show directional resize cursors on all four edges and corners, retaining the selected direction during a resize. GTK/libadwaita client decorations control their own resize regions and hover cursors, including input margins outside the visible window geometry. Interactive resizing respects client size limits and anchors the opposite edge. Client pointer coordinates account for content scaling and client-requested X11 window movement. Compositor-owned moves and resizes keep pointer focus off client surfaces. Client cursors use their hotspots.

Desktop window animations use `cubic-bezier(0.143, 0.737, 0.397, 1)` for position, size and opacity by default, sampled using elapsed time. The default durations are 167 ms for minimize, 250 ms for restore, 300 ms for maximize and 250 ms for restore from maximized. [Animation preferences](docs/configuration-usage.md) control enablement, duration scale and easing. The durations below use the default scale of 1. The [reference measurements](docs/window-animations.md) document the Windows 10 footage used to estimate durations and scale endpoints.

Dragging a window to an output edge or corner activates a tiling indicator directly beneath the window. It is a frosted panel with 10-pixel rounded corners, matching the Alt-Tab switcher: a light translucent tint and a fine outline over the blurred content behind it. It uses the `[layer_blur]` filter settings and shows a stronger tint without blur when `layer_blur.enabled` is false. Its rectangle morphs from the window's visible bounds into the target work area over 200 ms. Leaving the activation edge shrinks it back into the moving window over 200 ms. Switching zones or reentering during retraction continues from its current shape. The indicator clears when the drag ends or is cancelled, and its settled bounds match the placement on release.

Minimize fades out while moving toward the window's taskbar button on its output, ending when its bottom edge meets the taskbar's top edge. Restore starts above the current taskbar entry with its bottom edge at the same boundary, then moves to the window's current position and reaches full opacity as its geometry settles. Both use reference scale endpoints independently of travel distance, with an output-bottom fallback when no button is available. Maximizing and restoring from maximized keep settled windows opaque, with most resizing early in the transition. Both request the final client layout immediately and crop native-size content to the animated bounds, anchored at the window's top-left content corner. Exposed space repeats the client's last pixel column, row and corner while its interior stays at native size. Server title bars and caption buttons follow the moving edges at their normal sizes. Opening scales up from 90% over 167 ms with an 83 ms fade-in; closing shrinks to 90% over 120 ms while fading out. Other tiling and fullscreen changes take 200 ms.

Geometry and opacity follow a monotonic clock; interrupted transitions start at their current visual state, including repeated actions before the next frame. Closing windows retain their last rendered content and stacking position until the transition finishes. Pointer hit testing follows animated geometry. Dragging and resizing take over the current visible bounds while opacity continues its transition. Taking over either maximize transition cancels its remaining geometry effect and continues from the current opacity. Wayland popups, X11 menus, tooltips, notifications, shell layers and recovery prompts keep their normal rendering. Animation timers stop when no transitions remain.

The compositor probes Wayland shell clients and X11 windows that advertise EWMH ping support. After a probe goes unanswered for five seconds, focusing a window from that app shows a recovery prompt. Wait dismisses it for fifteen seconds; Escape and Enter also choose Wait. Force quit disconnects the selected Wayland client or terminates its X11 client connection, closing all windows on that connection. A matching pong dismisses the prompt immediately. Other applications and the compositor keep processing events while an app is unresponsive.

Every client connection, buffer and sync point holds an open file in the compositor. At startup Floaters raises its soft open-file limit to the hard limit, and gives the shell and warden the original limit back. When the compositor comes within 32 files of its limit, the point where clients start losing their connections, the same prompt warns with a single OK button. Escape and Enter also dismiss it. It shows again only after the compositor's open files fall below nine tenths of the limit and climb back.

Pointer input cancels when the native session pauses, the nested compositor loses focus, or the grabbed window hides or unmaps. Cancellation releases pressed buttons, dismisses grabbed popups, clears the client's resizing state and cancels drag-and-drop transfers. Placement changes stop active window drags.

Cursor themes use `XCURSOR_THEME` and `XCURSOR_SIZE` when set, then the user's GTK 4 or GTK 3 cursor preferences, then the `default` Xcursor theme at size 24. Theme lookup follows Xcursor search paths and inheritance. The shell and applications launched through it inherit the resolved theme, size and `XCURSOR_PATH`, including user and system icon directories. Xwayland publishes the same defaults through `Gtk/CursorThemeName`, `Gtk/CursorThemeSize`, `Xcursor.theme` and `Xcursor.size`, and its root cursor uses the compositor's default image. Applications retain control of their custom cursor images and explicit overrides. Named cursors support `cursor-shape-v1`, hotspots and animation. Theme images load at startup; Vulkan textures are cached as frames are used. Client-provided drag previews follow the pointer above windows and panels, with surface offsets, subsurfaces and frame callbacks. Previews clear when the drag ends or its surface is destroyed.

Games can lock the pointer or confine it to a surface region through `pointer-constraints-unstable-v1`. Constraints activate inside their region on the focused application, release on focus loss, and follow the client's one-shot or persistent lifetime. Locked pointers receive relative motion, buttons and scrolling while their absolute position stays fixed. Native relative-pointer events include libinput's accelerated and unaccelerated deltas. Xwayland translates these protocols for X11 clients. Nested mode captures the parent pointer and forwards its unaccelerated motion; its timing depends on the parent compositor.

Each native output owns at most one prepared desktop and one outstanding KMS presentation. An asynchronous fence wakeup makes a compositor render eligible for KMS submission when its GPU work completes. Render waits that stay long for three consecutive frames enable one overlapping preparation during presentation; a quick completion restores shallow admission. Shared GPU capacity goes to the output with the oldest admission, with deadlines breaking ties. Stable hardware cursor positions use a separate atomic path that remains available during desktop GPU waits. While three consecutive frames take longer than a refresh interval to render, a prepared desktop waits for its fence in userspace instead of going to KMS with it, so a pending flip doesn't block cursor-only commits for several refreshes. While an output presents every refresh, a desktop frame starts shortly before the next refresh rather than right after the previous one: the lead is the slowest of the last 16 frame costs (CPU render plus GPU completion) with a quarter on top and 1.5 ms of margin, and it grows after frames that miss their refresh. A lead that covers the whole interval renders at once. Ready desktops sample hardware cursor coordinates before KMS submission. Idle outputs submit cursor movement promptly; recently active outputs leave time for client damage to take the slot first. Input events flush in bounded batches before composition. Idle outputs have no recurring repaint timer. These mechanisms do not constitute a measured latency result. [input-latency.md](input-latency.md) describes input delivery, cursor presentation, timing diagnostics and comparison settings.

## Build

Keep the `thornyui` checkout next to `floaters`. The shell uses it as a local Cargo dependency.

Use the toolchain pinned in `rust-toolchain.toml`:

```sh
cargo build --release --locked --workspace --bins --examples
cargo build --workspace --all-targets --locked
cargo test --workspace --locked
```

Development and test builds disable incremental compilation. All profiles retain
source-line debug information for workspace crates and omit it for dependencies,
including vendored crates. Dependency backtraces therefore lack source locations.
Use workspace-wide commands consistently to reuse the same unified dependency
features across builds. Cargo retains artifacts for different profiles, features,
compiler flags and dependency fingerprints; these settings reduce their size but
do not impose a size limit on `target/`.

## Scheduling under load

The native and headless backends open both a compute-only queue and the graphics queue and send each frame to the one expected to finish sooner. Compute composition doesn't wait behind other processes' graphics submissions, but on GPUs such as AMD RDNA its shader waves get compute units only after graphics waves do: when applications saturate both queues, or shade heavily on the graphics queue, compute composition slows to tens of milliseconds while graphics composition only waits for the graphics queue. The active queue's estimate follows its frames' submission-to-completion times. Every 100 ms while frames are drawn, the other queue runs a 4096-invocation probe dispatch; its queue wait plus its execution time per invocation, scaled to the pixels recent frames draw, estimates a frame there. Composition switches when that estimate is under half the active one and at least 1 ms lower, at most every 250 ms, and the log records `adaptive composition switched lanes`. Device-local images that both queues use carry timeline-semaphore waits; DMA-BUFs keep implicit synchronization. Devices without a compute-only queue, format-less storage image access for every composited format, partially bound descriptors or timeline semaphores fall back to the graphics pipeline. `--composition compute` or `--composition graphics` pins one queue for comparison. `--check` and the startup log report the selection as `Vulkan composition queue composition=Adaptive`, `Compute` or `Graphics`. Each output may have two submissions in flight on each queue, so a stalled output doesn't take the submission slots of another, and compositor images request high memory priority through `VK_EXT_memory_priority` when the driver offers it. The nested backend presents through a Vulkan swapchain and always uses the graphics queue. ThornyUI renders the shell through wgpu on its own Vulkan context, with OpenGL ES and CPU fallbacks.

Both compositor backends request high system-wide GPU queue priority through `VK_KHR_global_priority` or `VK_EXT_global_priority`. The event-loop thread requests CPU nice level -10 after starting workers and the shell. Application renderers retain normal GPU priority, and shell-launched applications retain the shell's CPU priority. Unfinished client commits wait on event sources while their current surface state remains available for composition. Startup logs report the granted GPU and CPU priorities and warn when permissions or driver support prevent elevation.

On drivers that require `CAP_SYS_NICE` for high GPU priority, grant it to the built compositor executable:

```sh
sudo setcap cap_sys_nice=ep ./target/release/floaters
./target/release/floaters --check
```

The probe should report `compositor GPU scheduling priority="high"`. Reapply the capability after rebuilding the executable. `sudo setcap -r ./target/release/floaters` removes it. Floaters falls back to normal scheduling when elevation is unavailable. GPU preemption, memory pressure and driver stalls still affect presentation; priority does not guarantee every refresh under arbitrary application load.

## Run inside a Wayland desktop

```sh
./target/debug/floaters --backend wayland --socket wayland-floaters
```

Start a client from another terminal:

```sh
WAYLAND_DISPLAY=wayland-floaters ./target/debug/examples/window
```

`--wayland` is an alias for `--backend wayland`. The parent compositor determines nested presentation timing; this backend cannot establish native input-to-photon latency.

Nested Vulkan requires `VK_EXT_surface_maintenance1` and `VK_EXT_swapchain_maintenance1`. An owned worker queues presentation, and presentation fences permit nonblocking retirement of resized swapchains. Acquired image ages preserve unchanged pixels. The nested backend advertises no `wp_presentation` global because it has no parent display timestamps. Native presentation feedback follows KMS completions and surface visibility.

The compositor limits clients to 1,024 surfaces each and 8,192 surfaces in total, with at most 64 subsurface ancestors. Visible surfaces receive frame callbacks; empty native frames pace callbacks at the output refresh interval.

## X11 applications

Install Xwayland with the `Xwayland` executable on `PATH`. Both backends start a private rootless X server by default. Applications opened through the Floaters launcher inherit its `DISPLAY`, including X11 terminals and their child applications. Native Wayland applications continue to use `WAYLAND_DISPLAY`.

The startup log reports `Xwayland ready display=:N`. Use that display value when launching X11 applications from a terminal outside the Floaters session. The parent desktop's `DISPLAY` refers to its own X server. A manually started `floaters-shell` also needs Floaters' `DISPLAY` to launch X11 applications. `--no-xwayland` disables the X server. A missing executable logs a warning and leaves Wayland applications available.

X11 windows support desktop focus, taskbar titles and application classes, caption controls, interactive move/resize, size limits, maximize, fullscreen, minimize, workspaces and close. Override-redirect menus retain X11 positioning and receive pointer input. The root window publishes each output's work area in `_GTK_WORKAREAS_D0` and the primary output's in `_NET_WORKAREA`, so X11 notifications and popups that position themselves, such as Steam's, stay clear of the taskbar. When a work area changes, for example when the taskbar switches to compact, Floaters briefly moves the RandR primary output away and back so clients that only re-read the work area after a RandR screen change, such as Steam, see the new one. Clipboard data transfers between X11 and Wayland applications in both directions. Primary-selection bridging and cross-protocol drag and drop are unfinished. An Xwayland failure removes its windows and leaves Wayland clients running; restoring X11 support requires restarting Floaters.

DMA-BUF version 4 feedback identifies the Vulkan GPU and supported formats, allowing Xwayland to initialize accelerated Glamor and direct-rendering GLX. X11 buffers use the same synchronization, Vulkan imports, native scanout eligibility and presentation scheduling as Wayland buffers. Floaters adds no X11-specific frame timer or buffer queue. [Xwayland's architecture](https://wayland.freedesktop.org/docs/book/Xwayland.html) describes its use of Glamor for acceleration. Physical X11 input-to-photon latency has not been measured.

## Run on a local virtual terminal

An active local seat and available DRM device are required:

```sh
./target/release/floaters --check
./target/release/floaters --socket wayland-floaters
```

`--check` queries DRM connectors and Vulkan capabilities without modesetting, and logs each connector's name (`DP-1`, `HDMI-A-1`), EDID make, model, serial, size, refresh range and HDR support, and whether it is VRR-capable. `--device /dev/dri/cardN` selects a primary DRM device. Both backends require a valid `XDG_RUNTIME_DIR`.

On a kmscon console, such as Fedora's default virtual terminals, kmscon holds the display. When the native backend finds kmscon among its parent processes, it asks kmscon to release the display before opening the DRM device. On exit it hands the display back, first waiting until the terminal Floaters started from is active again. Under tmux on kmscon this detection does not work, so launch through `kmscon-launch-gui floaters ...`.

Ctrl+Alt+F1 through Ctrl+Alt+F12 switch to the corresponding virtual terminal. Return with Ctrl+Alt+Fn for the terminal where Floaters is running. The native backend pauses input and DRM while away and resumes when its terminal becomes active. Ctrl+Alt+Delete or Ctrl+Alt+Escape exits Floaters and releases the seat so the launching terminal accepts keyboard input again. SIGTERM and SIGINT exit the same way.

Floaters also runs under [uwsm](https://github.com/Vladimir-csp/uwsm), for example with `uwsm start -- floaters --backend drm --shell`. It publishes `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP` and `XDG_SESSION_TYPE` to the systemd and D-Bus activation environment, which is what uwsm waits for, and uwsm then starts `graphical-session.target` and with it services such as the desktop portal. When Floaters runs in uwsm's `wayland-wm@*.service` unit, Ctrl+Alt+Delete runs `uwsm stop` so the session's units stop in order; if that fails, Floaters exits directly. The warden registers its polkit agent for the session `XDG_SESSION_ID` names when it runs outside a login session, as it does under uwsm. VT switching requires the native DRM backend; nested mode leaves VT switching to the parent compositor.

Use `--max-refresh-rate` to select each monitor's highest advertised refresh rate at its preferred resolution and scan type:

```sh
./target/release/floaters --backend drm --max-refresh-rate --socket wayland-floaters
```

Each monitor selects its own rate and has an independent frame scheduler. The option also applies to newly connected monitors. Without it, Floaters selects each monitor's preferred mode. If no mode is marked preferred, the first advertised mode supplies the resolution and scan type. The native startup log reports the connector, selected resolution and refresh rate in millihertz. `--max-refresh-rate` requires the DRM backend.

Native pointer comparison settings are `--pointer-accel flat|adaptive` and `--pointer-speed -1..1`. Device logs report the actual libinput settings. `--latency-trace` reports bounded timing percentiles and presentation counters. `--frame-trace` logs every completed native flip with its stage timings. `--perf-overlay` draws a 216 by 112 pixel panel in the top-left corner of the primary output (the one at the desktop origin) on the DRM and headless backends. It shows presented desktop frames over the last second, the mean frame time over the last half second and the maximum over the graph, a bar graph of the last 100 frame times scaled to four refresh intervals (green up to 1.25 intervals, yellow up to 2.5, red beyond, with a white cap on bars cut off at the top), the compositor's mean cost per frame (CPU render plus GPU completion) and GPU execution time, the composition queue in use, and the share of the last half second the GPU's graphics and compute engines were busy across every DRM client this user can read in `/proc`, plus `gpu_busy_percent`. A frame time runs from the later of the previous desktop presentation and the frame's first damage to its presentation, so idle gaps don't show as spikes. Frames that only redraw the overlay are not counted; the overlay redraws at most every 50 ms while other frames are presented and every 500 ms otherwise. See [input-latency.md](input-latency.md) for metric definitions and measurement limits.

Floaters watches `~/.config/floaters/config.toml` for live decoration colors and animation preferences. `--config PATH` selects another source, and `--safe-mode` selects safe defaults. Settings clients use version-2 IPC, asynchronous transaction receipts and leased previews. Output rules arrange displays; `floatersctl config outputs` lists connected outputs, their modes and which settings each can change, and changes that could hide the desktop run as a 15-second trial that the compositor's own "Keep these display settings?" card confirms or reverts. See [configuration usage](docs/configuration-usage.md) for supported fields, persistence and recovery, and `floatersctl config capabilities` for backend gates.

Native touchpads enable tap-to-click automatically: one-finger taps left-click, two-finger taps right-click and three-finger taps middle-click, where supported by the device. Two-finger scrolling uses natural scrolling, so content follows your fingers. These settings also apply to newly connected touchpads. Nested mode uses the parent compositor's touchpad settings.

## Shell

`--shell` starts the separate `floaters-shell` process, which draws a taskbar, static wallpaper, Metro-style Start, window pickers and context menus on each output:

```sh
./target/release/floaters --shell --max-refresh-rate --socket wayland-floaters
```

For an isolated window inside your current Wayland desktop:

```sh
./target/release/floaters --wayland --shell --socket wayland-floaters
```

The 44-pixel taskbar holds Start and Search at the left edge, square application buttons centred on the bar, then the clock and a narrow Show desktop strip at the right edge. One 4-pixel gap spaces it: between the bar's edges and the highlight tiles, between neighbouring tiles, and from the screen edge to Start; Search and the application buttons stay two gaps apart when the buttons crowd toward it. The application buttons move aside when centring them would cover Search or the clock. Start shows the mark in `crates/floaters-shell/assets/start.png`, and the Search and overflow marks draw slightly larger than it so the three look the same size. Pinned applications keep their order, and running applications follow in first-opened order. Windows of one application group onto one button by their desktop entry; a window whose identity is ambiguous keeps its own button. A short pill marks a running group, a long accent pill marks the focused group, and a dot beside the pill means several windows.

Taskbar icons move along arcs timed as under gravity: a rise slows into its peak, hangs there, and falls back faster, and the icon gives a little as it lands instead of bouncing. A new button rises in from below the taskbar's bottom edge after its neighbours start making room, settles onto its place and lights its pill once it has landed; the entrance takes about two thirds of a second. A button that goes lifts a little and falls out, and its neighbours close the gap after it. Window changes play one small gesture on a button: launching and new windows hop, minimizing nods down, restoring hops, maximizing swells and leaving maximized shrinks. A press sinks the icon 3 pixels into its tile (2 on the compact taskbar) and the release lifts it back without overshooting. A launching pin pulses its bottom pill until its window maps.

Right-click the taskbar's empty space or its clock, or press Shift+F10 on another control during taskbar navigation, for the taskbar's own menu. Its **Compact taskbar** switch, saved as `[experimental] compact_taskbar` in `shell.toml`, shortens the taskbar to 32 pixels with a 2-pixel gap, 22-pixel icons and a single-line locale date and time (`date, time`). Flipping a switch in any menu, including a tray application's check and radio rows, leaves the menu open until a click elsewhere or Escape closes it; the taskbar's menu moves along with the taskbar's edge.

| Input on an application button | Result |
| --- | --- |
| Click, no windows | Launch, with a bounded pending mark |
| Click, one window | Activate or restore it; click the focused window to minimize it |
| Click, several windows | Open the window picker |
| Hover for 350 ms | Open the preview panel |
| Middle-click | Start a new instance when the desktop entry allows it |
| Right-click or Shift+F10 | Open the context menu |
| Drag a pinned button | Reorder pins after 8 pixels of travel |

The notification area sits before the clock. Applications that show a tray icon through `StatusNotifierItem` (Steam, Discord, network and Bluetooth applets, and anything using libappindicator or KStatusNotifierItem) register with the shell, which serves `org.kde.StatusNotifierWatcher` on the session bus, or registers as a host with another watcher when one already runs. Icons go in a drawer that opens above a chevron beside the clock; the chevron turns over as the drawer opens and closes. Pinned icons sit on the taskbar between the chevron and the clock. Clicking an icon activates its application, a middle click runs its secondary action, the wheel scrolls it, and a right click shows the application's own menu followed by **Pin to taskbar** or **Unpin from taskbar**. Dragging an icon sideways reorders it, dragging a drawer icon onto the taskbar pins it there, and dragging a pinned icon up off the taskbar unpins it. Pins and the drawer's order persist in `shell.toml`. Icons whose application reports them passive stay hidden, and pinned icons that do not fit wait in the drawer.

When buttons do not fit, the rest move behind an overflow button whose list reaches every group and its actions. Overflowed windows minimize toward that button. Maximized and snapped windows leave space for the taskbar; fullscreen windows cover it. Panels stay outside Alt+Tab and normal window actions.

Click **Start** or tap Super to open Start above the taskbar. Clicking **Search** opens it with the search field active, and typing anywhere in Start searches installed applications by name and keyword. Enter launches the selected result. Escape clears a non-empty query, then closes Start. The left column lists applications alphabetically, and the right column holds named groups of static tiles. Narrow outputs show Apps and Pinned tabs instead. Both columns scroll with the wheel, touchpad momentum and overlay scrollbars. Tab moves between regions, arrow keys move within one, Home and End reach its ends, and Page Up and Page Down move a page. Control with Up or Down jumps between letters.

Right-click an application or tile to pin it, resize a tile, move it to another group or rename a group. Tiles also move by dragging, or from the keyboard with **Move tile**, the arrow keys, Enter to commit and Escape to cancel. A missing application stays on its tile, which offers replacement or removal. Start pins and taskbar pins are independent. Taskbar pins, tiles, appearance, clock and wallpaper persist in `shell.toml`; see [Shell settings](docs/shell-settings.md).

Window pickers show compositor-drawn live previews and a close control per window. Arrow keys and hover move the selection, Enter or a click activates, and Escape dismisses. Menus use the same keyboard handling. Outside clicks close a popup without reaching the application underneath; a click on the taskbar beside an open menu closes the menu and also acts on the taskbar. Switching workspace, opening Alt+Tab or removing the output closes shell popups and releases their keyboard focus. Super+T focuses the taskbar for keyboard navigation, and Escape returns focus. Super+1 through Super+9 act like clicking the matching application button. Right-clicking a server-drawn title bar, or an application asking for its window menu through `xdg_toplevel.show_window_menu`, opens a menu at the pointer with the taskbar's rows for that window and an **Always on top** switch. Windows kept on top stack above all other windows and among themselves as usual.

Start opens with a 120 ms fade and 8-pixel rise and closes in 90 ms. Menus rise 6 pixels over 140 ms and close in 90 ms, taskbar tooltips rise 3 pixels over 110 ms and close in 70 ms, and pickers fade in 80 ms. The compositor runs these transitions and they follow its animation duration scale. Inside Start, the search field, the list and the tile board rise into place one after another, tiles follow in a short stagger and glide to new places when the board reflows. Inside a menu, rows fade in one after another and each row fades its own highlight in and out where it stands. `reduced_motion` makes them immediate and snaps taskbar icon animations, and input works from the first frame.

The shell draws the Alt+Tab panel on two transparent `floaters-switcher` layer surfaces per output. These surfaces receive no input. The compositor shows one between the blurred backdrop and the live previews while a switcher session is open. The shell prepares both opening directions on hidden surfaces, so warm Alt+Tab and Alt+Shift+Tab sessions show the panel and previews together on their first frame. During a session, the primary surface updates and the second keeps its prepared contents.

Each buffer names its panel contents through a private Wayland protocol on the connection that commits it. The compositor matches live previews and pointer targets to that buffer's layout while the shell catches up. Selection and activation stay in the compositor; the highlight repaints through the shell. A stalled shell falls back to live previews and a plain selection tint.

The taskbar, Start and pickers are acrylic in ThornyUI's look: a dense neutral tint with a fine grain over compositor layer blur inside a solid one-pixel edge, the same edge the Alt+Tab panel has, with flat rounded highlight tiles on the taskbar. The taskbar has that edge along its top. The grain covers each panel up to its rounded corners, and the compositor dithers what it composites, so the blur seen through a tint shades smoothly instead of in bands. Menus, taskbar tooltips and the keyboard layout switcher use a nearly solid tint with the same edge and a soft shadow, and draw their rows with ThornyUI's menu component: compact rows, outlined 16-pixel icons, hairline separators between groups of actions, a muted red highlight on destructive rows, and a small switch on toggles whose knob slides over when flipped. High contrast and the strong and opaque materials keep ThornyUI's heavier fills, and opaque mode and high contrast drop the grain. Rounded panels tell the compositor their shape through a private Wayland protocol; a compositor without it gets rectangular panels with no transparent margins. Opaque mode paints solid fills and turns blur off for those panels. Panels also use opaque fills when their output has blur disabled or excluded by namespace. Under load the compositor shows recent captures of each panel's blur instead of filtering every frame, so panels keep their look. `[layer_blur]` in the compositor's TOML config controls namespace selection, saturation, size, pass count, contrast, and additive RGB color bias. These settings reload live. See [Configuration](docs/configuration-usage.md) for defaults, ranges, and rendering costs. `scripts/layer-blur-smoke.py --release` checks live reload and shell transparency in isolated Cage with Vulkan validation.

The shell subscribes to desktop snapshots over IPC and requests a redraw when a window, focus or the Alt+Tab session changes. ThornyUI draws the shell's surfaces and the Alt+Tab panel on demand through wgpu, Vulkan first with OpenGL ES and CPU fallbacks, and presents them on the layer surfaces with alpha for compositor blur. The shell keeps its last desktop snapshot when an IPC request times out during a VT switch or another compositor stall, and polls snapshots every 250 ms while it is not subscribed. The subscription and taskbar layout updates resume when the compositor responds. Window actions are not replayed after a timeout because the compositor may already have applied them.

Application discovery reads XDG desktop entries on background work, repeats when the application directories change, respects hidden entries and desktop visibility, and launches desktop files through `gio launch`. Install GIO for desktop application launching. Shell text uses the bundled Instrument Sans with system font fallbacks. The compositor starts the shell with the Floaters Wayland display, `XDG_SESSION_TYPE=wayland` and `XDG_CURRENT_DESKTOP=Floaters`; applications inherit these settings even when Floaters starts from a virtual terminal. Applications with an existing instance on the session bus can reuse that instance.

The shell exposes accessible roles, names, selection and click/context-menu actions through an AccessKit AT-SPI bridge. English, Czech, German, French, Arabic and Hebrew labels are bundled; Arabic and Hebrew mirror shell layouts. The clock uses locale date/time data, and controls grow with the text size preference. `scripts/accessibility-smoke.py --release` checks the real AT-SPI tree and actions on a private D-Bus session; `scripts/shell-locale-smoke.py --release` checks Arabic layouts at 200% text size.

Shell views use `thornyui` for scene rendering, controls, panel materials, typography, glyphs, image loading and analytic shadows. Start is a `thornyui-widgets` view: it uses the library's text field, buttons, scroll views and spinner beside its own rows, tiles and tile board, and keeps hover, scrolling, carets and motion across rebuilds. Menus, including the display settings' dropdowns, draw with ThornyUI's menu component. The taskbar, pickers and switcher supply their own state, layout and input handlers. Run `cargo doc --no-deps --open` in the `thornyui` checkout to browse the library API.

The shell redraws when its content or pointer hover changes. It can restart independently; closing it releases panel reservations and leaves application windows functional. Without `--shell`, the compositor starts `floaters-shell --switcher-only` at startup, which draws only the Alt+Tab panel and maps no taskbar and reserves no screen space; a missing `floaters-shell` binary only logs a warning. If the shell has exited when Alt+Tab next opens, the compositor starts a switcher-only shell in its place, at most once every two seconds. To start it manually against a running compositor:

```sh
WAYLAND_DISPLAY=wayland-floaters ./target/release/floaters-shell
```

## Prompts

`floaters-warden` draws the session's authentication and permission dialogs. It is a prototype of [docs/security-prompter.md](docs/security-prompter.md). The compositor starts it next to the shell and restarts it at most every two seconds. It gets a private connection through `WAYLAND_SOCKET`, and only that connection sees `floaters_prompt_manager_v1`. While a prompt is active the compositor is in secure mode. Each output then shows only the compositor's cursor, the prompt and a snapshot of its desktop, taken when secure mode starts, heavily blurred and darkened. Clients keep running, but nothing they draw shows until secure mode ends. All input goes to the prompt, and only VT and keyboard layout switching still work.

The dialog is a card in the `thornyui` dark theme. Its header shows the kind of request (such as superuser access) and the requester, and dragging it with the mouse, a finger or a stylus moves the prompt like a window; the prompt stays inside its output and keeps its place until secure mode ends. The close button in its top right corner cancels the prompt, as Escape does. A superuser password step names the account it authenticates. Its list offers the other accounts polkit accepts and "Other user", where the user types an account name; polkit only accepts the accounts it listed, so the dialog refuses any other name. A hidden password field shows the active keyboard layout at its end, and clicking it switches to the next layout. A warning appears while Caps Lock is on.

The warden registers as the polkit authentication agent through `/run/polkit/agent-helper.socket`. It also answers oo7-daemon's `org.gnome.keyring.SystemPrompter` calls and implements `org.freedesktop.impl.portal.Access` and `org.freedesktop.impl.portal.ScreenCast` on `org.freedesktop.impl.portal.desktop.floaters`. For `xdg-desktop-portal` to route requests to Floaters, run `sudo ./scripts/install-portal.sh` (or `sudo ./scripts/uninstall-portal.sh` to remove; both honor `PREFIX` and `DESTDIR`), which installs `data/floaters.portal` into `/usr/share/xdg-desktop-portal/portals/` and `data/floaters-portals.conf` into `/usr/share/xdg-desktop-portal/` and restarts `xdg-desktop-portal.service`. ScreenCast opens its source picker as an always-on-top popup on the regular desktop without entering secure mode, then streams the chosen monitor or window to PipeWire over `ext-image-copy-capture-v1`, `ext-image-capture-source-v1`, `ext-foreign-toplevel-list-v1`, `wl_output` v4 and `zwp_linux_dmabuf_v1` (or `wl_shm`). It listens on `$XDG_RUNTIME_DIR/floaters/prompter.sock` for `floaters-askpass` (set `SSH_ASKPASS` to it) and `pinentry-floaters` (set `pinentry-program` in `gpg-agent.conf`). Nested sessions register only the portal and askpass sources, because the host desktop already holds polkit and the keyring prompter. The passkey step mapping sits behind the `passkeys` Cargo feature, and nothing registers it.

The prototype activates every prompt immediately, and it has no `[prompts]` configuration yet. `floaters --test-prompt` has the warden show a two-step test prompt at startup, which offers the warden's account and root, and `scripts/secure-prompt-smoke.py` uses it to check secure mode.

## Controls

| Input | Action |
| --- | --- |
| Ctrl+Alt+Delete or Ctrl+Alt+Escape | Exit the compositor |
| Ctrl+Alt+F1 through Ctrl+Alt+F12 | Switch virtual terminal on the native DRM backend |
| Alt+F4 | Request close |
| Alt+Tab or Alt+Shift+Tab | Open the window switcher and cycle forward or backward |
| Super+Space or Super+Shift+Space | Switch keyboard layout, cycling forward or backward while Super is held |
| Alt+F11 | Toggle fullscreen |
| Super+Left or Super+Right | Snap to the left or right half, or the top or bottom half on a portrait output |
| Super+Up | Toggle maximize |
| Super+Down | Restore, or minimize a floating window |
| Ctrl+Super+Left or Ctrl+Super+Right | Switch workspace |
| Super+D | Toggle show desktop |
| Super+Shift+S | Take a screenshot of a rectangle |
| Tap Super, with `--shell` | Open or close Start |
| Super+T, with `--shell` | Focus the taskbar for keyboard navigation |
| Super+1 through Super+9, with `--shell` | Act like clicking that application button |
| Super+left mouse drag anywhere on a window | Move the window |
| Super+right mouse drag anywhere on a floating window | Resize from the starting quadrant's corner, fixed until release |
| Double-click a title bar | Toggle maximize |
| Drag a title bar to an edge or corner | Snap or maximize; on a portrait output a side edge snaps to the pointer's half |

Super+Shift+S freezes every output and dims it. Drag a rectangle on one output to take it, click
without dragging to take the whole output under the pointer, or press Escape or another mouse button
to cancel. Floaters saves the picture as a PNG named after the local time in `~/Pictures/Screenshots`
and puts it on the clipboard as `image/png` for Wayland and X11 applications. The picture leaves out
the cursor. Applications receive no input until the screenshot ends. Open popups such as Start stay
in the picture, and the shortcut also works while Alt is held for Alt+Tab, freezing the switcher.

Window moves use the grabbing cursor, including title-bar drags. Super+right-drag uses the
selected corner's diagonal resize cursor. Each drag ends when its initiating mouse button is
released; releasing Super or another mouse button keeps the drag active.

Alt+Tab shows a centered grid in a rounded translucent dark panel with the shell's grain for windows
on the current workspace, including minimized windows and windows on other outputs. Each card has a live preview, title, application
icon and close button. Icons come from desktop entries and installed PNG/SVG icon themes, with a
built-in fallback. The switcher works with or without `--shell` and appears on the output under the
pointer. Start opened with Super, the Super+Space layout switcher and Super+T also use that output. Preview containers match that output's aspect ratio and fit each window's content inside.
Large window lists keep the selected row visible and show a row counter.
The panel uses the compositor's `[layer_blur]` filter settings and enable switch, including live reload.
Titles, controls and live thumbnails remain sharp above the blurred background.
The panel and live previews cast soft shadows.

Selection and input stay in the compositor, so switching, activating and canceling never wait on the
shell. The compositor publishes each session through the snapshot IPC and draws the live previews and
blur itself; `floaters-shell` paints the panel, titles, icons and close buttons on its overlay surface.
A shell that exits, or that stops presenting for 150 ms while its chrome is out of date, leaves the switcher
working with the blurred backdrop and live previews and a plain tint marking the selection until a shell
presents again.

Hold Alt and press Tab, Shift+Tab or the arrow keys, or move the pointer over a card, to change the
selection. Release Alt, press Enter or click a card to activate it. Escape or a click outside cancels.
Click a card's close button, or press Delete or Alt+F4, to request close. Opening, dismissing and
changing the selection are immediate. Activating a minimized window through the switcher restores
it without an animation.

### Keyboard layouts

The keymap's layouts come from the system's layout configuration: the `XKB_DEFAULT_*` environment
variables, then the `XKBLAYOUT`, `XKBVARIANT`, `XKBMODEL` and `XKBOPTIONS` that systemd-localed writes to
`/etc/vconsole.conf`, then its `/etc/X11/xorg.conf.d/00-keyboard.conf`. `localectl set-x11-keymap us,cz`
selects two layouts there. The `[keyboard]` section of the compositor's configuration overrides them
field by field and reloads live; see [Configuration](docs/configuration-usage.md#keyboard-layouts).

Super+Space switches layouts the way Alt+Tab switches windows. The layouts stay in most-recently-used
order, so a quick Super+Space toggles between the two latest. Holding Super and pressing Space again
moves further down the list, Shift+Space moves back, and releasing Super makes the selection active.
Escape cancels. With `--shell`, a centered popup lists the configured layouts while Super is held.
Selection and input stay in the compositor, which publishes the layouts, the active one and the open
session in the snapshot's `keyboard` field. With a single layout, Super+Space reaches the focused
application.

## Private IPC

The compositor creates an owner-only Unix socket next to its Wayland socket, named `WAYLAND_SOCKET.floaters-ipc`. `floatersctl` supports snapshots, activation, window actions, workspace selection and exit:

```sh
./target/debug/floatersctl --socket "$XDG_RUNTIME_DIR/wayland-floaters.floaters-ipc" snapshot
./target/debug/floatersctl --socket "$XDG_RUNTIME_DIR/wayland-floaters.floaters-ipc" maximize 1
```

The versioned JSON contract lives in `floaters-ipc`. Window IDs are opaque and session-scoped. Snapshots include output work areas, visible layer metadata, an `animating` flag for window transitions and the open Alt+Tab session. Connections have bounded buffers and a two-second timeout. Preview requests are unfinished.

## Visual verification

The smoke test creates an isolated headless Cage display, starts real Vulkan and GTK shared-memory clients, injects input through the compositor's shared seat handlers and saves screenshots. It checks caption controls, snapping, fullscreen, workspace switching, show desktop, Alt-Tab, resizing, application clicks, close and Ctrl+Alt+Delete shutdown. With `--shell`, it also pauses the test compositor beyond the IPC timeout and checks that the same shell process recovers and opens its launcher. Every smoke test and benchmark that starts a compositor gives it a private D-Bus session bus (`dbus-broker-launch`), so test shells, the warden and the activation environment never reach the desktop's own session bus.

It requires host GPU access, `cage`, `grim` and `zenity`:

```sh
python3 scripts/visual-smoke.py
```

`--release` selects the optimized compositor and example client. `--artifacts PATH` selects a fresh output directory. Synthetic input requires the explicit `--test-input` flag and is accepted only by the nested backend. The test enables Vulkan validation layers.

`--shell` also checks desktop-entry launching, taskbar activation/minimize/restore/close, launcher dismissal, show desktop, reserved work areas and shell restart:

```sh
python3 scripts/visual-smoke.py --release --shell
```

The Alt+Tab test checks translucent chrome, live blur reload, rounded Wayland, X11 and minimized
Vulkan previews, title and icon pixels, workspace filtering, keyboard and mouse selection,
close buttons, immediate activation, a stopped shell falling back to the plain tint without losing
Tab or Escape, switching after the shell dies mid-session and the panel's return with a replacement
shell. With or without `--shell` the panel comes from `floaters-shell`; without `--shell` the check also
confirms a switcher-only shell starts at compositor startup and reserves no screen space. Each run writes
`timing.json` with per-session frame decisions and selection-to-highlight lag from the compositor's
`floaters::switcher_chrome` trace, and asserts that warm sessions show chrome on their first frame.
It requires Cage, grim, Xwayland, Python Pillow and GTK 3 PyGObject:

```sh
python3 scripts/alt-tab-smoke.py --release --shell
```

The screenshot test selects a rectangle over a Vulkan client on the headless backend and compares
the saved PNG with the presented frame and with what `wl-paste` reads from the clipboard. It also
checks Escape, a click without a drag, and that Start and Alt+Tab stay open during a screenshot. It then starts the compositor under a small open-file
limit, connects idle clients until the warning shows and dismisses it with Enter. It requires
Python Pillow and wl-clipboard:

```sh
python3 scripts/screenshot-smoke.py --release
```

The keyboard layout test types into a GTK client through Super+Space switches, checks the popup's
position and pixels, cancellation, Shift+Space and a live `[keyboard]` reload. It requires Cage, grim,
Python Pillow and GTK 3 PyGObject:

```sh
python3 scripts/keyboard-layout-smoke.py --release
```

The Chromium decoration test starts the compositor with `XDG_SESSION_TYPE=tty` and opens Chromium through the shell launcher with an isolated profile and desktop settings. It checks that the application inherits a Wayland session, requests and receives client decorations, and maximizes and restores through its own title-bar buttons. It requires `chromium-browser`, GIO and `gsettings` with the GNOME desktop schemas in addition to Cage and grim:

```sh
python3 scripts/chromium-decoration-smoke.py --release
```

Chromium and Helium tab dragging uses `xdg_toplevel_drag_v1`. The tab test checks moving a
single-tab window, repeated detachment and reinsertion, drops into another window, merging
a window's last tab and input after release. It uses a temporary browser profile and requires
Cage, grim and a Chromium browser. `--browser` selects its executable; Helium is the default.

```sh
python3 scripts/chromium-tab-smoke.py --release --shell --browser helium-browser-bin
```

To check shell startup on DRM, run the native smoke test from an active local virtual terminal:

```sh
python3 scripts/native-shell-smoke.py --release --max-refresh-rate
```

It checks taskbar mapping on every output, reserved work areas, a Vulkan client, clean shutdown and restoration of the console display mode, keyboard mode and terminal attributes. Logs and an IPC snapshot are saved in the reported artifact directory. It uses the monitor directly and requires an active local seat with an available DRM device. To check VT switching and shortcut shutdown, run Floaters from a local terminal, switch away with Ctrl+Alt+Fn, return to its terminal, verify client input, then exit with Ctrl+Alt+Delete and type at the console prompt.

Xwayland shutdown ownership has regression tests that require its executable and local Unix sockets, without taking control of the seat or display:

```sh
cargo test --locked -p floaters-compositor xwm_shutdown -- --ignored
```

The cursor smoke test checks GTK drag-preview placement and movement, drop data transfer and client-disconnect cleanup with pixel assertions. It requires Python Pillow and GTK 3 PyGObject in addition to Cage and grim:

```sh
python3 scripts/cursor-smoke.py
```

The cursor-defaults test checks launcher environment inheritance, XSETTINGS, X resources and cursor pixels, sizes and hotspots in GTK 3, GTK 4, SDL and Xlib applications. It checks GTK preferences and environment overrides with themes installed in a temporary home directory, and preserves custom client cursors on both Wayland and X11. It requires the cursor smoke dependencies, GTK 4 PyGObject, SDL2, Xwayland, libXcursor, `xrdb` and `gsettings`:

```sh
python3 scripts/cursor-defaults-smoke.py --release
```

The offscreen pixel test checks solid colors and texture sampling against the actual GPU:

```sh
cargo test -p floaters-vulkan --test pixels --locked -- --ignored
```

The Xwayland smoke test checks X11 desktop-entry launching, keyboard input, menu pixels and clicks, clipboard transfers in both directions, window controls, client fullscreen requests, unmap/remap, the work areas GDK reads from the root window, accelerated GLX and Xwayland failure cleanup. It requires Xwayland, `glxinfo`, `glxgears`, `gio`, `xprop`, Python Pillow and GTK 3 PyGObject, plus Cage and grim:

```sh
python3 scripts/xwayland-smoke.py --release
```

The tray smoke test registers three single-colour tray icons on its private session bus beside isolated Cage. It checks a pin from `shell.toml`, the chevron's drawer, activation, an application's menu row, a check row that leaves its menu open, unpinning from the menu and dragging an icon from the drawer onto the taskbar. It requires `dbus-broker-launch`, Python Pillow and GObject introspection, plus Cage and grim:

```sh
python3 scripts/tray-smoke.py --release
```

The window-drag smoke test checks Wayland and X11 custom title bars, X11 server title bars, double-click maximize/restore, clicks and pointer jitter in maximized and snapped placement, the grab position during drag restoration, client resize requests and pointer input after release. Captured pixels check every tiling zone, the indicator's position beneath window content, retraction, reentry and cleanup on release. It checks movement beyond all four output edges, resizing offscreen windows larger than the output, and cursor limits during resizing. It checks that cursor updates stay suppressed while dragging and resume after release. It also checks that moving and resizing windows block hover on X11 and Wayland windows underneath, and that those windows receive input when exposed after release. The test requires Cage, Xwayland, grim, Python Pillow and GTK 3 PyGObject:

```sh
python3 scripts/window-drag-smoke.py --release
```

The window-resize test checks cursor pixels and all eight resize directions on Wayland and X11 server decorations and GTK 3, GTK 4 and libadwaita client decorations. It also checks Super+mouse movement, the grabbing cursor during title-bar movement, all four locked Super+right-drag corners, minimum sizes, fixed-size windows and application clicks after resizing. Add `--shell` to check resizing beneath the taskbar and back into the work area. It requires the window-drag test dependencies, grim, xprop, GTK 4 and libadwaita PyGObject bindings:

```sh
python3 scripts/window-resize-smoke.py --release
```

The Calculator resize test checks that floating windows adopt committed client sizes after pending compositor configures settle. It switches GNOME Calculator between Basic and Programming modes, compares client and compositor geometry, and drags its edges and corner after each switch. It also interrupts a resize by focusing another parent-display window and checks that border control recovers. It requires GNOME Calculator, Cage, grim and GTK 3 PyGObject bindings, and uses temporary application data and settings:

```sh
python3 scripts/calculator-resize-smoke.py --release --shell
```

The Prism startup test checks that server decorations and committed content sizes agree before
pointer input, then clicks the setup wizard's Finish button and the main window's Add Instance
button. It also checks the new instance dialog. It requires Prism Launcher, Cage and grim and
uses temporary application settings without accounts or game instances:

```sh
python3 scripts/prism-startup-smoke.py --release --shell
```

The Electron drag test runs a blank local app with CSS drag and no-drag regions in fresh profiles. It checks X11 and Wayland title-bar movement, maximized and snapped restoration, border resizing, release and title-bar button input. It requires an Electron runtime plus the window-drag test dependencies:

```sh
python3 scripts/electron-drag-smoke.py --release --electron /path/to/electron
```

The pointer-lock test runs SDL clients through two nested Floaters seats. It checks Wayland and X11 pointer capture, unaccelerated relative motion through the parent backend, movement beyond output edges and release. It requires the SDL2 runtime, Cage and Xwayland:

```sh
python3 scripts/pointer-lock-smoke.py --release
```

The output configuration test runs headless Floaters with two simulated outputs. `--headless-output` takes `WxH@HZ`, more modes after commas (the first is preferred and active), and the flags `;vrr`, `;hdr` and `;edid=MAKE:MODEL[:SERIAL]`, which set what `config.outputs` reports for the output. The test checks `config.outputs`, moves an output with a window on it, rejects an overlapping layout, confirms a mode change by clicking the card, lets a disable trial time out, confirms with Enter, rotates an output by 90 degrees, sets a 10 percent overscan, turns on variable refresh, selects a colour profile, and captures outputs. With `--test-input`, `floatersctl capture OUTPUT PATH` writes a headless output's last presented frame to a new PNG file. It requires a Vulkan render node and Python Pillow:

```sh
cargo build -p floaters-compositor -p floaters-vulkan --example window
python3 scripts/output-config-smoke.py
```

## Remaining scope

Remaining shell work includes wallpaper, pinned applications and application grouping, a clock, application-discovery refresh and file-based shell preferences. Other unfinished work includes Snap Assist, Task View, Aero Shake, rounded shadow masks, output scaling, complete layer-shell popup and focus handling, text input and shell events.

The following protocol extensions are planned:

| Protocol | Planned functionality |
| --- | --- |
| `wp_fractional_scale_manager_v1` | Per-surface fractional scale preferences for sharp UI on scaled and mixed-DPI displays. |
| `zwp_text_input_manager_v3` | Desktop input methods, text composition and candidate-window placement. |
| `ext_data_control_manager_v1`, `zwlr_data_control_manager_v1` | Clipboard management and background clipboard synchronization. |
| `xdg_toplevel_icon_manager_v1` | Application-provided per-window icons for shell UI. |
| `wp_color_manager_v1` | Surface and output color descriptions, including HDR and wide-gamut negotiation. |
| `xdg_toplevel_tag_manager_v1` | Stable window tags for persistent window rules. |
| `wp_content_type_manager_v1` | Game, video and photo hints for compositor and display policy. |

Native VT switching, suspend/resume and output hotplug need hardware acceptance testing. Native and nested Vulkan resource ownership need further stress testing. Native input-dispatch and physical input-to-photon latency remain unmeasured. [The synthetic latency pipeline](docs/latency-testing.md) measures mouse injection to client response pixels in an isolated background session, or hardware presentation feedback on an available native seat, with graphics, compute or combined Vulkan load. Nested software timing observations and verification limits are recorded in [input-latency.md](input-latency.md).
