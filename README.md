# Floaters

Floaters is a Rust Wayland compositor under development. [design-proposal.md](design-proposal.md) describes its intended desktop scope.

The native backend connects libseat, libinput, DRM/KMS, GBM and Vulkan through calloop. The nested backend presents a Vulkan Wayland swapchain inside another compositor. Mutable desktop state and client input stay on the compositor's event-loop thread. Supported clients include native Wayland and X11 applications, using shared-memory or compatible DMA-BUF buffers. The native backend advertises explicit synchronization when DRM supports syncobj eventfds.

Window controls include click focus, title-bar dragging, server-border resizing, functional caption buttons, maximize/restore/minimize requests, fullscreen, edge/corner snapping, keyboard window cycling, workspaces and show desktop. Both client and server title bars restore maximized and snapped windows under the pointer when dragged. Negotiated server decorations have cached title text and caption glyphs. Client pointer coordinates account for content scaling and client-requested X11 window movement. Compositor-owned moves and resizes keep pointer focus off client surfaces. Client cursors use their hotspots.

Cursor themes use `XCURSOR_THEME` and `XCURSOR_SIZE` when set, then the user's GTK 4 or GTK 3 cursor preferences, then the `default` Xcursor theme at size 24. Theme lookup follows Xcursor search paths and inheritance. Named cursors support `cursor-shape-v1`, hotspots and animation. Theme images load at startup; Vulkan textures are cached as frames are used. Client-provided drag previews follow the pointer above windows and panels, with surface offsets, subsurfaces and frame callbacks. Previews clear when the drag ends or its surface is destroyed.

Each native output admits one outstanding presentation. Rendering uses presentation timestamps, observed frame readiness and a safety margin. Stable hardware cursors have a separate atomic position path and share the desktop render deadline so cursor flips preserve application refresh slots. Input events flush in bounded batches before composition. Idle outputs have no recurring repaint timer. These mechanisms do not constitute a measured latency result. [input-latency.md](input-latency.md) describes input delivery, cursor presentation, timing diagnostics and comparison settings.

## Build

Use the toolchain pinned in `rust-toolchain.toml`:

```sh
cargo build --release --locked --workspace --bins --examples
cargo build --workspace --all-targets --locked
cargo test --workspace --locked
```

## Scheduling under load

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

X11 windows support desktop focus, taskbar titles and application classes, caption controls, interactive move/resize, size limits, maximize, fullscreen, minimize, workspaces and close. Override-redirect menus retain X11 positioning and receive pointer input. Clipboard data transfers between X11 and Wayland applications in both directions. Primary-selection bridging and cross-protocol drag and drop are unfinished. An Xwayland failure removes its windows and leaves Wayland clients running; restoring X11 support requires restarting Floaters.

DMA-BUF version 4 feedback identifies the Vulkan GPU and supported formats, allowing Xwayland to initialize accelerated Glamor and direct-rendering GLX. X11 buffers use the same synchronization, Vulkan imports, native scanout eligibility and presentation scheduling as Wayland buffers. Floaters adds no X11-specific frame timer or buffer queue. [Xwayland's architecture](https://wayland.freedesktop.org/docs/book/Xwayland.html) describes its use of Glamor for acceleration. Physical X11 input-to-photon latency has not been measured.

## Run on a local virtual terminal

An active local seat and available DRM device are required:

```sh
./target/release/floaters --check
./target/release/floaters --socket wayland-floaters
```

`--check` queries DRM connectors and Vulkan capabilities without modesetting. `--device /dev/dri/cardN` selects a primary DRM device. Both backends require a valid `XDG_RUNTIME_DIR`.

Use `--max-refresh-rate` to select each monitor's highest advertised refresh rate at its preferred resolution and scan type:

```sh
./target/release/floaters --backend drm --max-refresh-rate --socket wayland-floaters
```

Each monitor selects its own rate and has an independent frame scheduler. The option also applies to newly connected monitors. Without it, Floaters selects each monitor's preferred mode. If no mode is marked preferred, the first advertised mode supplies the resolution and scan type. The native startup log reports the connector, selected resolution and refresh rate in millihertz. `--max-refresh-rate` requires the DRM backend.

Native pointer comparison settings are `--pointer-accel flat|adaptive` and `--pointer-speed -1..1`. Device logs report the actual libinput settings. `--latency-trace` reports bounded timing percentiles and presentation counters. See [input-latency.md](input-latency.md) for metric definitions and measurement limits.

## Taskbar and launcher

`--shell` starts the separate `floaters-shell` process with a Vulkan taskbar on each output and a searchable application launcher:

```sh
./target/release/floaters --shell --max-refresh-rate --socket wayland-floaters
```

For an isolated window inside your current Wayland desktop:

```sh
./target/release/floaters --wayland --shell --socket wayland-floaters
```

Click **Start**, type an application name or keyword, and press Enter or click a result to launch it. Arrow keys select results; Page Up, Page Down and scrolling move through the list. Escape, Start or a click outside dismisses the launcher. **Floaters demo** opens the Vulkan example when it is built with `--examples`.

Taskbar buttons show windows on the current workspace, ordered by their session IDs. Click to activate or restore a window; click its active button to minimize it. Right-click a button to request close. **Desktop** toggles show desktop. Maximized and snapped windows leave space for the 44-pixel taskbar; fullscreen windows cover it. Panels stay outside Alt-Tab and normal window actions.

Application discovery reads XDG desktop entries at shell startup, respects hidden entries and desktop visibility, and launches desktop files through `gio launch`. Install GIO and DejaVu Sans or Noto Sans for desktop application launching and shell text. New processes inherit the Floaters Wayland display. Applications with an existing instance on the session bus can reuse that instance; **Floaters demo** always opens a new test window.

The shell reads bounded IPC snapshots every 250 milliseconds and redraws when its content or pointer hover changes. It can restart independently; closing it releases panel reservations and leaves application windows functional. To start it manually against a running compositor:

```sh
WAYLAND_DISPLAY=wayland-floaters ./target/release/floaters-shell
```

## Controls

| Input | Action |
| --- | --- |
| Ctrl+Alt+Delete or Ctrl+Alt+Escape | Exit the compositor |
| Alt+F4 | Request close |
| Alt+Tab or Alt+Shift+Tab | Cycle windows |
| Alt+F11 | Toggle fullscreen |
| Super+Left or Super+Right | Snap to a half |
| Super+Up | Toggle maximize |
| Super+Down | Restore, or minimize a floating window |
| Ctrl+Super+Left or Ctrl+Super+Right | Switch workspace |
| Super+D | Toggle show desktop |
| Drag a title bar to an edge or corner | Snap or maximize |

## Private IPC

The compositor creates an owner-only Unix socket next to its Wayland socket, named `WAYLAND_SOCKET.floaters-ipc`. `floatersctl` supports snapshots, activation, window actions, workspace selection and exit:

```sh
./target/debug/floatersctl --socket "$XDG_RUNTIME_DIR/wayland-floaters.floaters-ipc" snapshot
./target/debug/floatersctl --socket "$XDG_RUNTIME_DIR/wayland-floaters.floaters-ipc" maximize 1
```

The versioned JSON contract lives in `floaters-ipc`. Window IDs are opaque and session-scoped. Snapshots include output work areas and visible layer metadata. Connections have bounded buffers and a two-second timeout. Shell event subscriptions and preview requests are unfinished.

## Visual verification

The smoke test creates an isolated headless Cage display, starts real Vulkan and GTK shared-memory clients, injects input through the compositor's shared seat handlers and saves screenshots. It checks caption controls, snapping, fullscreen, workspace switching, show desktop, Alt-Tab, resizing, application clicks, close and Ctrl+Alt+Delete shutdown.

It requires host GPU access, `cage`, `grim` and `zenity`:

```sh
python3 scripts/visual-smoke.py
```

`--release` selects the optimized compositor and example client. `--artifacts PATH` selects a fresh output directory. Synthetic input requires the explicit `--test-input` flag and is accepted only by the nested backend. The test enables Vulkan validation layers.

`--shell` also checks desktop-entry launching, taskbar activation/minimize/restore/close, launcher dismissal, show desktop, reserved work areas and shell restart:

```sh
python3 scripts/visual-smoke.py --release --shell
```

The cursor smoke test checks GTK drag-preview placement and movement, drop data transfer and client-disconnect cleanup with pixel assertions. It requires Python Pillow and GTK 3 PyGObject in addition to Cage and grim:

```sh
python3 scripts/cursor-smoke.py
```

The offscreen pixel test checks solid colors and texture sampling against the actual GPU:

```sh
cargo test -p floaters-vulkan --test pixels --locked -- --ignored
```

The Xwayland smoke test checks X11 desktop-entry launching, keyboard input, menu pixels and clicks, clipboard transfers in both directions, window controls, client fullscreen requests, unmap/remap, accelerated GLX and Xwayland failure cleanup. It requires Xwayland, `glxinfo`, `glxgears`, `gio`, Python Pillow and GTK 3 PyGObject, plus Cage and grim:

```sh
python3 scripts/xwayland-smoke.py --release
```

The window-drag smoke test checks Wayland and X11 custom title bars, X11 server title bars, dragging from maximized and snapped placement, client resize requests and pointer input after release. It queries X11 cursor positions during client-requested moves. It also checks that moving and resizing windows block hover on X11 and Wayland windows underneath, and that those windows receive input when exposed after release. The test requires Cage, Xwayland, Python Pillow and GTK 3 PyGObject:

```sh
python3 scripts/window-drag-smoke.py --release
```

The Electron drag test runs a blank local app with CSS drag and no-drag regions in fresh profiles. It checks X11 and Wayland title-bar movement, maximized and snapped restoration, border resizing, release and title-bar button input. It requires an Electron runtime plus the window-drag test dependencies:

```sh
python3 scripts/electron-drag-smoke.py --release --electron /path/to/electron
```

## Remaining scope

Remaining shell work includes wallpaper, pinned applications and application grouping, a clock, application-discovery refresh and file-based preferences. Other unfinished work includes Snap Assist, Task View, Aero Shake, complete Alt-Tab presentation, animated transitions, cached blurred shadows, configuration and reload, fractional output scaling, pointer constraints, complete layer-shell popup and focus handling, text input, shell events and previews.

Native VT switching, suspend/resume and output hotplug need hardware acceptance testing. Native and nested Vulkan resource ownership need further stress testing. Native input-dispatch and physical input-to-photon latency remain unmeasured. Nested software timing observations and verification limits are recorded in [input-latency.md](input-latency.md).
