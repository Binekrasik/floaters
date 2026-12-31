# Desktop, shell, and X11

This document covers day-to-day behavior of the Floaters compositor, its companion shell, secure prompts, display settings utility, X11 support, and private IPC.

## Running Floaters

Floaters has three backends:

- **Native DRM (`--backend drm`, default).** Runs on a local virtual terminal using libseat, libinput, DRM/KMS, GBM, and Vulkan. Requires an active local seat and `XDG_RUNTIME_DIR`.
- **Nested Wayland (`--backend wayland` or `--wayland`).** Presents a Vulkan Wayland swapchain inside another compositor. Requires `VK_EXT_surface_maintenance1` and `VK_EXT_swapchain_maintenance1`. Presentation timing depends on the parent compositor.
- **Headless (`--backend headless`).** Simulates up to 16 outputs on a DRM render node without KMS. Configure outputs with repeatable `--headless-output WxH@HZ[,WxH@HZ...][;vrr][;hdr][;cursor-plane][;direct-scanout][;edid=MAKE:MODEL[:SERIAL]]`. `cursor-plane` moves the pointer on a simulated hardware plane instead of drawing it with the scene. `direct-scanout` shows an eligible fullscreen client buffer on a simulated primary plane without composing it; such an output can't be captured meanwhile.

Useful launch options:

- `--check`: Probes DRM connectors (EDID make, model, serial, physical size, refresh range, HDR, VRR) and Vulkan capabilities without modesetting.
- `--device /dev/dri/cardN`: Selects a primary or render DRM device.
- `--max-refresh-rate`: Picks each monitor's highest advertised refresh rate at its preferred resolution and scan type (DRM only, applies on hotplug too).
- `--composition adaptive|compute|graphics`: Selects the Vulkan composition queue (default `adaptive`; see [input-latency.md](../design/input-latency.md)).
- `--perf-overlay`: Draws a 216x112 frame-time and GPU-busy overlay in the top-left corner of the primary output (DRM and headless).
- `--config PATH` / `--safe-mode`: Overrides the TOML config path or boots with compiled safe defaults.
- `--no-xwayland`: Disables the private Xwayland server.

### Session managers and kmscon

- **uwsm.** Run `uwsm start -- floaters --backend drm --shell`. Floaters exports `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP=Floaters`, and `XDG_SESSION_TYPE=wayland` to the systemd and D-Bus activation environment. When running inside `wayland-wm@*.service`, [logging out](#logging-out) invokes `uwsm stop` so session units shut down cleanly.
- **kmscon.** Floaters detects kmscon among its parent processes, asks it to release the display before opening DRM, and hands it back on exit. Under `tmux` on kmscon, launch via `kmscon-launch-gui floaters ...`.

## Window management

### Placement, decorations, and snapping

- New windows open centered on the primary output, shrunk to fit its work area, and cascade 32 px down and right past existing windows there.
- A window whose client sets no minimum size can't be resized below 180 × 74 px, title bar included, which leaves room for the icon, the title bar buttons and a strip of content. A client maximum smaller than that lowers the limit to it.
- Floating windows can move and resize past output edges and behind panels while the pointer stays inside the outputs. Windows spanning two outputs render on both.
- Fullscreen requests go to the output the client names, or the window's own output. A client may ask for fullscreen or maximized before its window shows; the window then opens that way and picks its own size when it leaves. Clients are told a window is on an output only when its content reaches at least 16 px onto it.
- XDG decoration negotiation respects the client's preference and defaults to server-side decorations when unset. Server decorations are a 34-pixel title bar that looks like ThornyUI's own, drawn by its software renderer: the window's icon and title on the left, 46-pixel minimize, maximize and close buttons that light up under the pointer (close in red), and the title dimmed while the window is in the background. Floating windows have ThornyUI's 10-pixel corners, halfway between round and a squircle, which clip the client's content too, a solid `#333333` hairline outline and a soft drop shadow that follows the corners. Snapped windows keep the outline with square corners; maximized and fullscreen windows have neither. GTK/libadwaita client decorations keep their own resize regions and hover cursors, including input margins outside visible geometry.
- A window that its client makes a dialog of another (`xdg_toplevel.set_parent` or `WM_TRANSIENT_FOR`) always stacks above it and gives it the focus when it closes. The two minimize and come back together; a dialog minimized on its own returns when its parent is next activated, because applications ignore a window, even its close button, while its dialog is open.
- Dragging a maximized title bar restores the window under the pointer after 8 logical pixels of travel. Clicks or shorter movements keep its placement.
- Tiled (snapped) windows resize at the edges they share with other tiles, by dragging within 5 px of the edge on either side or with `Super` + right button anywhere in the window. Every tile along the edge resizes with it and stays tiled. Each workspace on each output has one vertical and one horizontal edge, which start in the middle, stop at the windows' minimum sizes, and return to the middle when a window is tiled onto a workspace without tiles.
- Dragging a tiled window by its title bar, or with `Super` + left button, and releasing it over another tile swaps the two; over a free half or quarter it moves there, also on another output. Every such place pulls on the window while it is within 192 px of lining up with it (less for small tiles), strongly when close and not at all at that distance. Released within the pull, the window glides into that place, or back into its own. Released where nothing pulls on it, it floats under the pointer in its previous floating size. `Super+Down` and **Untile** in the window menu do the same in place.
- Dragging a window to an output edge or corner shows a frosted tiling indicator beneath the window (10 px rounded corners, 200 ms morph/retract, using `[layer_blur]` settings). Snapped windows report all four edges as tiled so CSD clients drop rounded corners.
- Interactive move/resize cancels on session pause, nested focus loss, or window unmap, releasing buttons, popups, and drag-and-drop transfers.
- An item being dragged stays on the cursor while you switch windows or workspaces, also with Alt+Tab or the overview, and when the window it came from is minimized. Letting go of it over Alt+Tab or the overview cancels the drag.

### Workspaces and the overview

Workspaces form a row that all outputs switch together. There is one at first, and no limit.

- `Super+Shift+Left` and `Super+Shift+Right` go to the neighbouring workspace. Past either end they create one, unless the workspace at that end is still empty.
- A workspace disappears when its last window closes. If it is the current one, its left neighbour takes its place after a quarter of a second, or the right one if there is none; an application that replaces its window within that time stays where it is. A new workspace stays empty for as long as you are on it.
- `Super+Shift+Tab` opens the overview. Every output shows its windows of the current workspace as cards, like the ones of [Alt+Tab](#alttab-switcher), and in front of them a strip along the bottom with all workspaces and a **+** button that creates one and switches to it. The cards and the strip are made of the blurred, grained material of Alt+Tab (with more than 56 cards in view only the strip blurs), and the desktop around them stays as it is. The selected card and the current workspace are outlined in `appearance.accent` of [`shell.toml`](shell-settings.md); a changed accent shows the next time the overview opens.

The cards form a circle on an endless canvas, with the window you used last in the middle and the others around it. The first nine or so are as large as all fit above the strip. More of them keep a legible size and reach out of view. A new window joins at the rim, and the outermost one takes the place of a window that closes, so the others stay where they are.

- **Pan** by dragging with the middle mouse button, two fingers on a touchpad or one on a touchscreen. The canvas stays under the fingers, glides on when you let go while moving, and stops when you touch it again. It can't be thrown so far that the cards get lost. The strip sinks out of the way as you drag, with its top edge left in view, and comes back once the canvas slows down.
- **Zoom** with the wheel, or by pinching on a touchpad or a touchscreen, around the pointer or the fingers. Zoomed out far enough, all cards come into view.
- **Click or tap** a card to switch to its window, or its close button to close it.

- **Drag** a card to move its window to another workspace: with the left mouse button or a pen right away, with a finger after resting on the card for 0.4 seconds, until it shrinks into your hand. A finger that moves before that pans, and a second or third one zooms or swipes as always. Drop the window on a workspace in the strip, or on **+** for a new one; dialogs come along. The strip stays up meanwhile and scrolls by itself while the window is near one of its ends. Dropped on another output's strip, the window moves to that output too. Anywhere else, or with `Escape`, it flies back to its place in the circle. A workspace whose last window is dragged to another one disappears like one whose last window closed. Dragged to **+** instead, it stays, empty, until you leave it.

Every overview starts with the canvas at its first place and size.

Clicking a workspace in the strip goes there. The overview stays open while you switch workspaces, create them or move windows; clicking the workspace you are on closes it. Cards and workspaces sink under a press as in Alt+Tab. With the pointer over it, the strip scrolls with the wheel, two fingers on a touchpad, or by dragging it between or beside the workspaces; on a touchscreen, a sideways drag anywhere on it scrolls a strip that is too long for the screen. Workspaces slide in from the bottom edge of the screen when they are created and back out when they disappear. The arrow keys and `Tab` move between cards, and the canvas follows to the selected one; `Enter` picks one, `Delete` closes it, the workspace shortcuts keep working, and `Escape` or a click beside the cards closes the overview.

Three fingers on a touchpad or a touchscreen work everywhere, also in the overview: sideways between workspaces, up to open the overview and down to close it. The desktop follows the fingers, so it stops, turns back and can be caught again as they do. Lifting them lets it go to where it was heading: a quick flick is enough, and a slow swipe has to pass the middle. On a touchscreen the desktop stays right under the fingers, and an application that already got their touches has them cancelled.

Dragging a workspace along the strip moves it to another place in the row. The others make room where it would go. Dragging **+** pulls a new workspace out of the button, which stays where it is; drop it between two others, or at an end, to create it there and switch to it. Dropped outside the strip or on the button, or with `Escape`, what you carry flies back. As with a click on **+**, there is no room for a new workspace beside one that is still empty. In a strip that is too long for a touchscreen, pull the workspace up first, as a sideways drag scrolls.

### Closing a laptop's lid

Closing the lid turns the built-in screen off (any `eDP`, `LVDS` or `DSI` output) and moves its windows to the other outputs. Opening it brings the screen back with its settings. This doesn't change the configuration: display settings still list the screen as enabled while the lid is closed. An unconfirmed display trial reverts, as when a monitor is unplugged.

logind reports the lid, and libinput does too. Whether the laptop also goes to sleep is up to logind, which by default suspends it unless another monitor is connected; see `HandleLidSwitch` in `logind.conf(5)`.

### Window animations

Default transitions use `cubic-bezier(0.143, 0.737, 0.397, 1)` on a monotonic clock:

- Minimize: 167 ms toward the window's taskbar button.
- Restore from minimized: 250 ms from the taskbar button.
- Maximize / restore from maximized: 300 ms / 250 ms, requesting the final client size immediately and cropping or edge-extending native-size content while the client redraws.
- Open / close: 167 ms scale-up from 90% (83 ms fade-in) / 120 ms shrink to 90% with fade-out.
- Snapping and fullscreen: 200 ms.

Interrupted transitions continue from their current visual state, and hit testing follows animated geometry. See [window-animations.md](../design/window-animations.md) for reference measurements and [configuration.md](configuration.md) for animation preferences.

### Cursors, touchpads, and pointer lock

- **Cursor themes.** Resolved from `XCURSOR_THEME` and `XCURSOR_SIZE`, then GTK 4 / GTK 3 preferences, then `default` at size 24. The shell, launched apps, and Xwayland inherit these defaults. X11 apps get the size multiplied by the largest output scale through `Xcursor.size` and XSETTINGS. `XCURSOR_SIZE` would override that, so launched apps don't receive it while Xwayland runs; a Wayland app that loads its own cursor theme then uses its own default size, usually 24. Named cursors support `cursor-shape-v1`, hotspots, and animation.
- **Touchpads (DRM).** Tap-to-click (1/2/3 fingers for left/right/middle) and two-finger natural scrolling enable automatically, including on hotplug.
- **Screen corners.** Where one screen continues into another, the last 30 logical pixels of the shared edge next to the corners of the screen the mouse is on stop it, as an edge without a neighbour does. A button in a corner is easy to hit that way. The rest of the edge lets the mouse through. This also holds while dragging a window, but not for tablets, touch or nested sessions.
- **Pointer constraints.** Games can lock or confine the pointer via `pointer-constraints-unstable-v1` and read accelerated/unaccelerated deltas via `zwp_relative_pointer_manager_v1`. Xwayland translates both for X11 games.
- **Surface limits.** Clients are capped at 1,024 surfaces each, 8,192 total, and 64 subsurface ancestors.

### Responsiveness and open-file warnings

- Floaters probes Wayland shell clients and EWMH-ping-capable X11 windows. If a probe goes unanswered for 5 seconds, focusing that app opens a recovery prompt with **Wait** (dismisses for 15 seconds; `Enter`/`Escape` also choose Wait) and **Force quit** (disconnects the client). A pong dismisses the prompt immediately.
- At startup, Floaters raises its soft `RLIMIT_NOFILE` to the hard limit and restores the original limit for child processes. If open file descriptors come within 32 of the limit, a warning prompt appears once until usage drops below 90% and climbs back.

### Logging out

`Ctrl+Alt+Delete` or `Ctrl+Alt+Escape` asks whether to log out. **Log out** (`Enter`) asks every window to close, and the **Logging out** screen covers all outputs and lists the apps that are still open, with those that stopped answering marked. The session ends by itself once the last window has closed.

- **Cancel** (`Escape`) gives the desktop back with the apps that are still open. An app that asks whether to save shows its question there; answer it and log out again.
- **Exit anyway** kills the apps that are still open and exits at once, without waiting for them or for uwsm. Unsaved work is lost, so `Enter` doesn't choose it, and it ignores clicks for the first half second.

Clients without windows, such as background services, aren't listed or waited for. Pressing the shortcut five times within 2 seconds, `floatersctl exit` and `SIGTERM` skip the screen.

### Screenshots

`Super+Shift+S` freezes and dims all outputs. Drag a rectangle to capture a region, click without dragging to capture the whole output under the pointer, or press `Escape` / another mouse button to cancel. Captures exclude the cursor, save as a timestamped PNG in `~/Pictures/Screenshots`, and copy `image/png` to both Wayland and X11 clipboards. Open popups (including Start and Alt+Tab) remain visible in the capture.

### Keyboard layouts

Layouts load from `XKB_DEFAULT_*`, then `/etc/vconsole.conf`, then `/etc/X11/xorg.conf.d/00-keyboard.conf`, and can be overridden live in `[keyboard]` in `config.toml`. `Super+Space` and `Super+Shift+Space` cycle layouts in most-recently-used order, showing a centered popup while `Super` is held when `--shell` is active. With a single layout, `Super+Space` passes through to the focused app.

`Caps Lock` turns on and off the moment the key is pressed. When a press turns it off, apps see the key released immediately, even while it is still held. The Caps, Num and Scroll Lock LEDs of all connected keyboards follow the compositor's state.

## Companion shell (`floaters-shell`)

Pass `--shell` to start `floaters-shell` alongside the compositor. Without `--shell`, Floaters starts `floaters-shell --switcher-only` so `Alt+Tab` still renders themed chrome without mapping a taskbar or reserving screen space. You can also launch or restart the shell manually against a running compositor:

```sh
WAYLAND_DISPLAY=wayland-floaters ./target/release/floaters-shell
```

### Taskbar and window actions

The 44 px taskbar sits at the bottom of each output (or 32 px when **Compact taskbar** is enabled from the taskbar's right-click menu). It contains Start and Search on the left, centered application buttons (grouped by desktop entry), the notification area, the status area, clock, and a Show desktop strip on the right. Overflowed buttons collapse behind an overflow menu.

| Input on an app button | Result |
| --- | --- |
| Click (no windows) | Launch application |
| Click (one window) | Activate/restore, or minimize if already focused |
| Click (multiple windows) | Open live-preview window picker |
| Hover (350 ms) | Open preview panel |
| Hold any mouse button | Close the preview or tooltip and open neither until the button is released |
| Middle-click | Launch a new instance if the desktop entry allows it |
| Right-click / `Shift+F10` | Open context menu |
| Drag pinned button (8+ px) | Reorder pins |
| Hold a dragged item over it (one window) | Bring up the window after 500 ms, to drop the item there |
| Hold a dragged item over it (multiple windows) | Open the window picker after 350 ms; holding the item over a card for 500 ms brings up that window |

Right-clicking a server title bar (or an app requesting `xdg_toplevel.show_window_menu`) opens a window menu at the pointer, including an **Always on top** toggle and, for a tiled window, **Untile**. `Super+T` focuses the taskbar for keyboard navigation; `Super+1`..`Super+9` activate the corresponding taskbar button.

### Status area

Between the notification area and the clock, the status area shows two controls, each as far as there is something to show:

- **Sound.** The microphone and the volume. Clicking opens the sound panel.
- **System.** The hotspot, Bluetooth, the network and the battery. It has nothing to open.

Each lights up by itself under the pointer, and hovering describes what is in it ("Microphone muted · Volume 40%" or "Wi-Fi connected · Charging, 85%"). Right-clicking either opens the taskbar menu. Together they take at most a third of the taskbar and hide on narrower ones.

Digits differ in width, so the clock only gets wider or narrower once its text has changed by more than 8 px, about a digit. The battery's percentage has room for its number of digits. When an icon comes or goes, here or among the tray icons, its neighbours glide aside or close the gap over 250 ms while it fades in or out. With reduced motion they change at once.

The indicators in detail:

- **Volume and microphone.** The speaker has four icons: muted or 0%, 1-35%, 36-75% and above 75%. The microphone has two: recording, and muted or at 0%. Both follow the default devices of the PulseAudio or PipeWire server through `libpulse`, which reports changes made by any program. A device that doesn't exist is left out; without a server both are, and the shell connects again every 2 seconds.
- **Battery.** A white battery filled to its charge and the percentage, from UPower's display device on the system D-Bus (`PropertiesChanged` signals, no polling). While it charges, the battery carries a bolt. Otherwise it carries a plus in the power saver profile and two chevrons in the performance profile, from power-profiles-daemon or TuneD's `tuned-ppd` (`org.freedesktop.UPower.PowerProfiles`); the tooltip names the profile in either case, also while charging. It is left out when there is no battery, as on a desktop, or no UPower.
- **Volume slider.** Whenever something adjusts the default output, whether a key or another program, a slider slides up from the volume icon, as window previews do. It leaves 1.5 seconds after the last change and stays while the pointer is over it. Keys show it on the output with the pointer, scrolling on the output it happens on, other changes on the focused window's output. Switching to another output device doesn't show it, nor do changes in that device's first second, when the server restores its volume.
- **Scrolling.** Scrolling over the speaker or the microphone turns that device up or down by 2% per wheel notch, up to 100%. Touchpads take a step every 15 pixels, and moving the fingers up turns the volume up even though they scroll naturally elsewhere. Turning the output up unmutes it; the microphone stays muted. Either way the device's slider slides up from its icon, or glides over from the other device's as window previews do between applications. Scrolling past 0% or 100% pushes the slider's handle a little out of the track. It comes straight back, or stays out while the scrolling goes on. Programs that adjust the microphone, as calls do, don't bring up its slider.
- **Sound panel.** A slider for the output and one for the microphone, each with its icon as a button that mutes or unmutes it and an arrow to the applications on it. The part of the track above the level is thinner than the fill. The handle between the fill and the rest of the track can be grabbed anywhere, also a little beside it, without changing the level, and it gets taller and slimmer while held; pressing elsewhere brings it there. Presses count a little above and below the track too, for fingers. A small grey mark on the track shows the level from before the panel opened, or on the volume slider the one before the change that brought it up; the handle hides it while it is there. A muted device's slider is grey. The arrow keys, Page Up, Page Down, Home and End move the focused slider, and one pressed at the end it leads to pushes the handle out of the track, where it stays while the key is held. Dragging the output's slider unmutes it; the microphone stays muted until its button is pressed. `Escape`, a click elsewhere or another click on the sound icons closes the panel. `Super+T` reaches them from the keyboard.
- **Applications.** The arrow beside a device's slider turns the panel's page to the applications playing on the default output or recording from the default microphone, and the arrow beside the title or `Escape` turns it back. The arrow is dimmed while there are none. Each application has a slider that goes up to 160%, where the server amplifies it, and its icon mutes or unmutes it; a crossed out speaker in the icon's bottom right corner shows that it is muted. The icon is the one that the application's window sends through `xdg_toplevel_icon_v1`, also when it changes, and otherwise comes from its desktop entry or the sound server. Hovering it names the application. One with several streams, such as a browser playing in two tabs, has one slider, which shows the loudest and sets them all. Turning up a muted application that plays unmutes it; one that records stays muted. More than six applications scroll. Those on other devices than the default ones, and streams whose volume the server can't change, are left out.

### Volume, media and brightness keys

The volume keys (XKB keycodes 123 and 122), which headphone buttons and wheels send too, turn the default output up and down in steps of 2%, up to 100%, and repeat while held. Turning up also unmutes. At 0% or 100% they push the slider's handle out of the track, where it stays while the key is held. The mute and microphone mute keys toggle the default output and microphone, and bring up the device's slider.

The other keys of the function row need no shell:

- **Play/pause, pause, stop, next and previous** control a media player over MPRIS on the session bus: one that is playing, else a paused one, else any. Among equals it is the one a key went to last. Browsers and most players support this.
- **Screen brightness** changes the built-in screen's backlight in steps of 5%, down to 1%. External monitors are left alone.
- **Keyboard backlight** goes up and down in tenths of its range, or one level at a time on a keyboard with fewer. The toggle key turns it off, and back on at the level it had.

logind sets both kinds of brightness, so no extra permissions are needed. The brightness keys repeat while held.

All of these keys work with any modifier held, over fullscreen windows and Alt+Tab, but not over the lock screen or a secure prompt. The compositor only takes the volume and mute keys while a taskbar is on screen; otherwise applications get them.

### Network, hotspot and Bluetooth

These indicators follow NetworkManager and BlueZ through signals on the system D-Bus. Without NetworkManager the network, Wi-Fi and hotspot icons are left out, and without BlueZ or an adapter the Bluetooth icon is.

| Icon | Meaning |
| --- | --- |
| Crossed out globe | No network connection at all, in place of the next two |
| Two arrows with dots | Wired network, while connected |
| Wi-Fi waves | Wi-Fi with one to three bars for a signal of up to 33%, up to 66% and above; missing bars are faint. Shown while connected |
| Rings around a dot | Hotspot, while it starts or runs, with or without internet access |
| Rings with an exclamation mark | The hotspot failed or its radio is blocked. Shows until the hotspot runs again, or for a minute once the device is ready again. Turning the hotspot off or connecting to another network is no failure |
| Bluetooth | Struck through when off, plain when on, with two dots when any device is connected |

On the connection in use, an exclamation mark stands for no internet access and a question mark for a network that wants a login on its own page first. The dots blink, half a second on and half a second off, while the connection is being made or checked, and while a hotspot starts.

With both connected, the one that isn't in use is greyed out. The connection in use is the one with the default route; a VPN counts as the network below it. What is neither wired nor Wi-Fi, such as mobile broadband, uses the wired icon.

**Internet access.** The shell checks a new connection at once and then every 30 seconds. It pings a server picked at random, and another one each second until one answers, and gives up after 5 seconds. The servers, interval and timeout are in [`shell.toml`](shell-settings.md). When the first ping goes unanswered, it also asks the servers for a web page over plain HTTP. They don't serve one, so a page or a redirect elsewhere comes from the network's login page. NetworkManager's own connectivity check counts for login pages as well if it is turned on. Pinging needs `net.ipv4.ping_group_range` to include the user, as it does by default with systemd; without it, connections count as online unless NetworkManager says otherwise.

### System tray

The shell serves `org.kde.StatusNotifierWatcher` on the session D-Bus (or registers as a host with an existing watcher) for `StatusNotifierItem` icons (Steam, Discord, network/Bluetooth applets). Icons live in a drawer above a chevron next to the clock, and can be pinned onto the taskbar via their right-click menu or by dragging between the drawer and taskbar. Order and pins persist in `shell.toml`.

### Start menu

Click **Start** or tap `Super` to open Start. Over a fullscreen window, the taskbar shows for as long as Start, or a menu or preview opened from the taskbar, is open on that output. Typing anywhere searches installed desktop entries by name and keyword (`Enter` launches, `Escape` clears the query then closes). On wide outputs, the left column lists apps alphabetically and the right column shows named groups of resizable tiles; narrow outputs switch to Apps and Pinned tabs. Desktop entries launch via `gio launch`.

### Alt+Tab switcher

`Alt+Tab` and `Alt+Shift+Tab` open a centered live-preview grid on the output under the pointer, covering all windows on the current workspace (including minimized windows and other outputs). Per-window icons resolve from `xdg_toplevel_icon_v1`, desktop entries, and icon themes.

Keys move the selection, which a 2 px accent outline marks. Releasing `Alt` switches to the selected window, and `Enter` does so as soon as it goes down; `Escape` cancels.

The mouse, stylus and fingers only highlight the card under them, without moving the selection. A card switches when a primary click, stylus tap or touch tap ends on it. It shrinks slightly while held down, and sliding off it before letting go switches nothing.

Selection and input handling stay inside the compositor so switching never waits on the shell. The shell paints the rounded acrylic panel, titles, icons, and close buttons on hidden pre-warmed `floaters-switcher` layer surfaces. It also animates a pressed card and tells the compositor the size each buffer draws it at, so the live preview shrinks on the same frame; if the shell exits or stalls for 150 ms, the compositor falls back to live previews with a plain tint on the selected card.

### Styling, blur, and accessibility

The shell renders with `thornyui` over `wgpu` (Vulkan first, OpenGL ES and CPU fallbacks). Taskbar, Start, and pickers use acrylic fills with grain over compositor `[layer_blur]`; menus and tooltips use near-solid fills with soft shadows. `shell.toml` controls transparency, high contrast, reduced motion, text scaling (100% to 200%), accent color, clock, wallpaper, and language (English, Czech, German, French, Arabic, and Hebrew, with RTL mirroring for Arabic and Hebrew). See [shell-settings.md](shell-settings.md).

The shell exports roles, names, selection, and actions over AT-SPI via AccessKit.

## Session lock

Four things lock the session: `Super+L`, `loginctl lock-session`, the system going to sleep, and any client that takes the lock through `ext-session-lock-v1`. For the first three Floaters starts the lock screen named by `lock.command` (see [configuration](configuration.md#session-lock)), which is hyprlock by default.

Suspend and hibernation wait until the lock screen has locked and no output shows the desktop any more, whatever started them. logind limits that wait to `InhibitDelayMaxSec` (5 seconds by default, see `logind.conf(5)`). If the lock screen doesn't start in time, the system sleeps with the session locked and the lock screen starts after it wakes up.

Only two things unlock it:

- The lock screen that holds the lock sends `unlock_and_destroy`, after the compositor told it that the session is locked.
- logind sends `Unlock` for this session, which `loginctl unlock-session ID` and `loginctl unlock-sessions` ask for. Floaters ignores the signal from any other sender.

While locked, every output shows its lock surface over an opaque background. Windows, layers, notifications and secure prompts are not drawn and get no input. The compositor keeps two kinds of shortcut for itself, switching the virtual terminal and the keyboard layout. `Ctrl+Alt+Delete` doesn't exit, and IPC refuses `exit`, window actions and workspace changes; it still answers snapshots and takes configuration changes.

Screen captures and casts keep running with a black picture and without the pointer position. They show real frames again after the unlock. That includes the captures of the lock screen Floaters starts, because the session is locked before it runs: a hyprlock background with `path = screenshot` is black, and fades start from black. A hyprlock started by anything else, such as an idle daemon, captures the desktop before it locks.

### When the lock screen fails

A lock screen that crashes, exits, breaks the protocol or never starts leaves the session locked. Floaters starts `lock.command` again at most every 2 seconds, and replaces a process that hasn't taken the lock after 10 seconds. Only the process it started itself can take over, so another application can't grab the lock and release it. After 3 seconds without a lock screen, the outputs show a card with the command that unlocks.

If no lock screen can run, log in on another virtual terminal or over SSH and run `loginctl unlock-session ID`. Without that access the only way on is to end the session, which loses unsaved work.

### What the lock doesn't cover

- `Ctrl+Alt+F1`..`F12` still switch terminals. A terminal where you are already logged in is open to anyone at the keyboard.
- Processes of your own user can run `loginctl unlock-session` or kill the compositor. Killing it ends the session and closes its windows.
- When you start `floaters` from a login shell, start it with `exec floaters`. Otherwise that shell is waiting on the terminal if the compositor ends.
- Nothing locks on idle by itself.
- Nested sessions lock only their own window, and follow no logind signals.

## Secure prompts and portals (`floaters-warden`)

Floaters starts `floaters-warden` next to the shell and gives it a private Wayland socket exposing `floaters_prompt_manager_v1`. While a prompt is active, the compositor enters secure mode: every output displays a heavily blurred, darkened snapshot of the desktop, the compositor cursor, and the prompt card. Client output is hidden and all input goes to the prompt (only VT and keyboard layout switching remain active).

Supported prompt sources:

- **Polkit.** Registers as the session's polkit authentication agent via `/run/polkit/agent-helper.socket`.
- **Keyring.** Answers `oo7-daemon`'s `org.gnome.keyring.SystemPrompter` requests.
- **Askpass and pinentry.** Listens on `$XDG_RUNTIME_DIR/floaters/prompter.sock` for `floaters-askpass` (use with `SSH_ASKPASS`) and `pinentry-floaters` (use as `pinentry-program` in `gpg-agent.conf`).
- **Portals.** Implements `org.freedesktop.impl.portal.Access` and `org.freedesktop.impl.portal.ScreenCast` on `org.freedesktop.impl.portal.desktop.floaters`.

In nested sessions, the warden registers only the portal and askpass sources so it does not conflict with the host desktop's polkit or keyring agent.

### Installing portal files

To route `xdg-desktop-portal` requests to Floaters:

```sh
sudo ./packaging/portal/install.sh
```

This installs `packaging/portal/floaters.portal` and `packaging/portal/floaters-portals.conf` under `/usr/share/xdg-desktop-portal/` (honoring `PREFIX` and `DESTDIR`) and restarts `xdg-desktop-portal.service`. Remove them with `sudo ./scripts/uninstall-portal.sh`.

ScreenCast opens its monitor/window picker as an ordinary window that draws its own popup-card decorations and stays on top of other windows, on the normal desktop (without entering secure mode) and streams to PipeWire via `ext-image-copy-capture-v1`, `ext-image-capture-source-v1`, `ext-foreign-toplevel-list-v1`, `wl_output` v4, and DMA-BUF or SHM buffers.

### Screen capture protocols

Clients capture displays, windows and the cursor through `ext-image-copy-capture-v1`. Displays are also available through `zwlr_screencopy_manager_v1` version 3, for clients that know only that one. Both accept SHM and DMA-BUF buffers and show the same picture in secure mode and while the session is locked.

## Display settings (`floaters-display-settings`)

`floaters-display-settings` is a standalone window for arranging monitors and changing resolution, refresh rate, scale, orientation, overscan, VRR, and ICC color profiles. Staged changes apply together on **Apply** or **OK** via `config.apply` over the private IPC socket. Risky changes trigger the compositor's 15-second confirmation card (see [configuration.md](configuration.md#outputs)). The scale slider stops only at scales that divide the staged mode into whole logical pixels, so a value such as 130 % can't be picked; changing the resolution or overscan moves the scale to the nearest one that still fits. A small grey mark on the scale, overscan and refresh rate sliders shows the value in use until the staged one is applied.

## X11 applications

When `Xwayland` is on `PATH`, Floaters starts a private rootless X server by default and logs `Xwayland ready display=:N`. Apps launched from the shell inherit this `DISPLAY`; external terminals need it set explicitly.

- **Acceleration.** DMA-BUF v4 feedback advertises the Vulkan GPU and formats so Xwayland uses accelerated Glamor and direct-rendering GLX. X11 buffers follow the same sync, Vulkan import, and native scanout paths as Wayland buffers.
- **Desktop integration.** Supports focus, taskbar titles/classes, caption controls, interactive move/resize, size limits, maximize, fullscreen, minimize, workspaces, close, and override-redirect menus.
- **Coordinates.** X11 coordinates start at the top-left corner of the rectangle around all outputs, since X11 has no pointer positions left of or above its root window. The primary output is the RandR primary and may sit away from (0, 0).
- **Work areas.** Publishes per-output work areas in `_GTK_WORKAREAS_D0` and the primary work area in `_NET_WORKAREA`, nudging RandR on work-area changes so clients such as Steam re-read them.
- **Clipboard.** Bidirectional clipboard transfer between X11 and Wayland works. Primary-selection bridging and cross-protocol drag-and-drop are not yet implemented.
- **Isolation.** If Xwayland exits unexpectedly, its windows are cleaned up while Wayland clients continue running. Restoring X11 support requires restarting Floaters.

## Private IPC (`floatersctl`)

Floaters creates an owner-only Unix socket beside its Wayland socket (`$XDG_RUNTIME_DIR/<WAYLAND_DISPLAY>.floaters-ipc`). Clients, including the shell, connect to `FLOATERS_SOCKET` instead when it is set. Version 1 handles desktop queries and window actions; version 2 handles live configuration (see [configuration.md](configuration.md#command-line-client)).

```sh
./target/release/floatersctl --socket "$XDG_RUNTIME_DIR/wayland-floaters.floaters-ipc" snapshot
./target/release/floatersctl --socket "$XDG_RUNTIME_DIR/wayland-floaters.floaters-ipc" maximize 1
```

Window IDs are opaque and session-scoped. Connections have bounded buffers and a 2-second timeout.
