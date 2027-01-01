# Testing and verification

## Workspace tests and checks

Use workspace-wide commands consistently so Cargo reuses unified dependency features. Development and test profiles disable incremental compilation and keep line-table debug info for workspace crates only.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
```

### Ignored GPU and Xwayland tests

These tests require a host Vulkan render node or the `Xwayland` executable, without taking control of the active seat:

```sh
# Offscreen Vulkan pixel, composition, blur, and scanout modifier tests
cargo test -p floaters-vulkan --locked -- --ignored --test-threads=1

# Client buffers become KMS framebuffers, which direct scanout depends on
cargo test --locked -p floaters-compositor imported_client_buffers -- --ignored

# Xwayland shutdown ownership regression tests
cargo test --locked -p floaters-compositor xwm_shutdown -- --ignored

# Standalone vendored Smithay cursor-copy test
rustc --edition 2021 --test vendor/smithay-0.7.0/src/backend/drm/compositor/cursor_copy.rs -o /tmp/floaters-cursor-copy-tests
/tmp/floaters-cursor-copy-tests
```

## Smoke test scripts

Smoke scripts run Floaters in an isolated headless session (either `--backend headless` directly on a Vulkan render node, or nested inside headless `cage` with `WLR_RENDERER=vulkan`). Every script starts a private D-Bus session bus via `dbus-broker-launch` so test shells, the warden, and activation environment updates never touch your live desktop session. The system bus address points nowhere unless a script starts one of its own, so the machine's network, Bluetooth and battery don't change the taskbar.

Build the release binaries first:

```sh
cargo build --release --locked --workspace --bins
```

Run a script with `python3 -I tests/smoke/<group>/<name>.py`. Every script accepts `--release` and `--artifacts /tmp/<short-dir>` (keep artifact paths short because Unix socket paths have a 108-byte limit); without `--release` they use `target/debug`. `--help` lists a script's own options. Nested input injection uses `--test-input` and is disabled in normal runs.

### Shared harness

Scripts share the `tests/smoke/harness` package, and add `tests/smoke` to the import path themselves because `python3 -I` leaves it off.

| Module | What it holds |
| --- | --- |
| `harness.arguments` | The common options, required tools and binaries, the artifact directory |
| `harness.nested` | `Session`: Floaters inside headless Cage, captured with `grim` |
| `harness.headless` | `Compositor`: Floaters on its headless backend with simulated outputs. `Settings` and `rule` change those outputs |
| `harness.ipc` | Requests and configuration subscriptions over the private IPC socket |
| `harness.bus` | A private D-Bus session bus |
| `harness.battery` | A fake UPower and power profile service |
| `harness.sound` | A private PipeWire with one null output and microphone, and applications that play or record |
| `harness.logind` | A fake logind on a bus of its own, with a session to lock and a lid |
| `harness.logs` | The check for Vulkan validation errors and panics, and Xwayland's display |
| `harness.keys`, `harness.shell`, `harness.pixels`, `harness.process` | Input codes, taskbar geometry, capture comparison, stopping process groups |

A new script needs a parser from `arguments.parser`, one of the two session classes in a `try`/`finally` that closes it, and `logs.check` at the end.

| Script | What it verifies | Key dependencies |
| --- | --- | --- |
| `tests/smoke/windows/visual.py` | End-to-end window controls, snapping, fullscreen, workspaces, Alt+Tab, resize, shell launch/recovery, Vulkan validation | `cage`, `grim`, `zenity` |
| `tests/smoke/windows/workspaces.py` | Workspace shortcuts, creation and removal; three-finger swipes on a touchpad and a touchscreen, measured in captures while held, turned back, let go and caught; the overview's cards, strip and add button, its layers and accent, staying open through switches; carrying workspaces to another place and new ones out of the add button, which must not move; `--scale` scales the first output | Vulkan render node, Pillow, GTK 3 |
| `tests/smoke/windows/overview_canvas.py` | The overview's canvas: the circle of cards; dragging it with the middle button, a touchpad and a finger, held still, let go and thrown; the strip sinking and coming back; its limits; zooming with the wheel and pinches, with the cards as sharp on the way as at rest; three-finger swipes from a held canvas; carrying windows by button and by a finger that rested first, to workspaces, a new one, the other output and back, beside all other gestures; clicks and taps on moved and zoomed cards | Vulkan render node, Pillow, GTK 3 |
| `tests/smoke/windows/many_windows.py` | 1000 windows at once, in shared memory and in GPU buffers: opening, Alt+Tab from the first page to the last, panning and zooming the overview, and all closing together, while the compositor keeps answering its IPC; prints how long each step takes (`--windows N`, `--shell`) | GPU render node with GBM |
| `tests/smoke/shell/alt_tab.py` | Switcher acrylic chrome, live blur reload, Wayland/X11/minimized previews, shell crash fallback, switcher-only mode | `cage`, `grim`, Xwayland, Pillow, GTK 3 |
| `tests/smoke/shell/layer_blur.py` | Live `[layer_blur]` reload, shell transparency, and tint math with Vulkan validation | `cage`, `grim`, Pillow |
| `tests/smoke/outputs/configuration.py` | Live config IPC, slider previews, owner loss, rename-over edits, managed saves, `--supervisor` recovery | `cage`, `grim` |
| `tests/smoke/outputs/output_config.py` | Headless multi-output `config.outputs`, layout validation, confirmation trials, rotation, overscan, VRR, ICC profiles, capture | Vulkan render node, Pillow |
| `tests/smoke/outputs/lid.py` | A simulated laptop's screen following its lid: docked, alone, closed before startup, with settings saved or a trial running meanwhile, and forged signals | Vulkan render node, `dbus-broker-launch`, GI |
| `tests/smoke/outputs/output_scale.py` | Headless fractional scaling: refused fractional-pixel scales, scaled layout and capture size, `wp_fractional_scale_v1` / `wl_surface.enter` traffic, a client buffer drawn 1:1, an X11 client's outputs, DPI, 1:1 drawing and pointer input, and the shell on a scaled output; `--scale` picks the scale (default 1.5) | Vulkan render node, Xwayland, `xprop`, Pillow, GTK 3 |
| `tests/smoke/shell/battery.py` | Taskbar battery indicator at regular and compact heights against a fake UPower and power profile service on a private system bus: placement, charge and profile changes, removal | Vulkan render node, `dbus-broker-launch`, GI, Pillow |
| `tests/smoke/shell/network.py` | Taskbar network, Wi-Fi, hotspot and Bluetooth indicators in every state, how their dots blink, login pages, the servers, interval and timeout of the internet check, and the separate controls for sound and for the rest, against a fake NetworkManager, BlueZ and UPower on a private system bus and a private PipeWire; runs in a network namespace that owns the servers' addresses | Vulkan render node, `unshare` with user namespaces, `ip`, PipeWire, WirePlumber, `pactl`, `dbus-broker-launch`, GI, Pillow |
| `tests/smoke/shell/sound.py` | Volume and microphone indicators, volume and mute keys, volume slider, sound panel, the lists of applications with their volume and the icons of their windows, server restart, against a private PipeWire with null devices | Vulkan render node, `dbus-broker-launch`, `pipewire`, `wireplumber`, `pipewire-pulse`, `pactl`, `pacat`, Pillow, GTK 4 |
| `tests/smoke/outputs/display_settings.py` | `floaters-display-settings` UI staging, layout drag, and apply flow | Vulkan render node, Pillow |
| `tests/smoke/capture/screenshot.py` | Region/output capture, PNG and clipboard equality, popup preservation, open-file limit warning | Pillow, `wl-clipboard` |
| `tests/smoke/session/secure_prompt.py` | `floaters-warden` secure mode, input isolation, and test prompt flow | Vulkan render node, Pillow |
| `tests/smoke/session/logout.py` | Logging out with apps open: the prompt, the "Logging out" screen, cancelling, "Exit anyway" killing an app that refuses to close, and the session ending with its last app | Vulkan render node, GTK 3, GI, Pillow |
| `tests/smoke/session/session_lock.py` | `Super+L`, logind lock and unlock on a fake logind, a sleep that waits for the lock screen, killed, missing, failing and refused lock screens, forged signals, output changes, and captures that go blank while locked; `--hyprlock` adds the real hyprlock, also with a screenshot of the desktop as its background | Vulkan render node, `dbus-broker-launch`, GTK 3, GI, Pillow |
| `tests/smoke/capture/wlr_screencopy.py` | `zwlr_screencopy_manager_v1` compared with `ext-image-copy-capture-v1`: whole outputs, regions, `copy_with_damage`, pacing, the cursor, rotated and scaled outputs | Vulkan render node, GTK 3, GI, Pillow |
| `tests/smoke/capture/screencast.py` | `ext-image-copy-capture-v1` and ScreenCast portal streaming | Vulkan render node, PipeWire |
| `tests/smoke/shell/tray.py` | `StatusNotifierItem` drawer, pinning, unpinning, drag-to-pin, check-row menus, and icons surviving another item's updates | `dbus-broker-launch`, `cage`, `grim`, Pillow, GI |
| `tests/smoke/shell/item_drag.py` | An item dragged from one window to another that is covered: held over a taskbar button and over a card of the window picker, carried through Alt+Tab, let go of over its panel, and moved across the taskbar without stopping | Vulkan render node, GTK 3, Pillow |
| `tests/smoke/shell/keyboard_layout.py` | `Super+Space` cycling, layout popup pixels, cancellation, and live `[keyboard]` reload | `cage`, `grim`, Pillow, GTK 3 |
| `tests/smoke/shell/accessibility.py` | AT-SPI tree inspection and shell actions on a private accessibility bus | `dbus-broker-launch`, `libatspi`, GI |
| `tests/smoke/shell/shell_locale.py` | Arabic RTL shell layout at 200% text scaling | `cage`, `grim`, Pillow |
| `tests/smoke/shell/session_name.py` | Shell session naming (pass the `floaters-shell` test binary path; the compositor is always the release build unless `--compositor` names one) | `cargo test -p floaters-shell --no-run` |
| `tests/smoke/input/cursor.py` | GTK drag-preview placement, drop transfer, a drag that outlasts its minimized window, and disconnect cleanup | `cage`, `grim`, Pillow, GTK 3 |
| `tests/smoke/input/cursor_defaults.py` | Cursor theme inheritance, XSETTINGS/Xresources, and custom cursors in GTK 3/4, SDL2, and Xlib; X11 cursor size on an output at 1.2 | `cage`, `grim`, Xwayland, GTK 3/4, SDL2, `xrdb`, `gsettings` |
| `tests/smoke/input/touch_stylus.py` | Touch and stylus input, title-bar drags, and stylus acceleration | Vulkan render node |
| `tests/smoke/windows/xwayland.py` | X11 launch, keyboard, menus, bidirectional clipboard, work areas, GLX acceleration, Xwayland crash cleanup | `cage`, `grim`, Xwayland, `glxinfo`, `glxgears`, `gio`, `xprop`, Pillow, GTK 3 |
| `tests/smoke/windows/window_drag.py` | Wayland/X11 title-bar drags, tiling zones, retraction, offscreen drags, and hover suppression | `cage`, `grim`, Xwayland, Pillow, GTK 3 |
| `tests/smoke/windows/tiling.py` | Tiled windows: shared-edge and `Super+right-drag` resizing, drag resistance, swapping, untiling | Xwayland, Pillow, GTK 3 |
| `tests/smoke/windows/covered_window.py` | A window behind a directly scanned out fullscreen client pauses and resumes once uncovered | GTK 3 |
| `tests/smoke/windows/window_resize.py` | All 8 resize cursors/directions on SSD, GTK 3/4, and libadwaita CSD, `Super+right-drag`, size limits | `cage`, `grim`, Xwayland, `xprop`, Pillow, GTK 3/4, libadwaita |
| `tests/smoke/input/corners.py` | Screen corners stopping a mouse between two outputs, and the rest of the edge letting it through | Vulkan render node, Pillow |
| `tests/smoke/input/media_keys.py` | Media keys reaching the right one of several fake MPRIS players, one of which never answers | Vulkan render node, `dbus-broker-launch`, GI |
| `tests/smoke/input/pointer_lock.py` | Wayland and X11 SDL2 pointer lock and unaccelerated relative motion | `cage`, Xwayland, SDL2 |
| `tests/smoke/apps/chromium_decoration.py` | Wayland session inheritance and CSD maximize/restore in Chromium | `cage`, `grim`, `chromium-browser`, `gio`, `gsettings` |
| `tests/smoke/apps/chromium_tab.py` | `xdg_toplevel_drag_v1` tab detach, reinsert, and merge (`--browser` defaults to Helium) | `cage`, `grim`, Chromium/Helium |
| `tests/smoke/apps/electron_drag.py` | Electron CSS drag/no-drag title bars and resizing (`--electron /path/to/electron`) | `cage`, `grim`, Electron, Xwayland |

## Latency and benchmark scripts

- `python3 -I tests/bench/test_latency.py`, `python3 -I tests/bench/test_fullscreen_latency.py` and `python3 -I tests/bench/test_baseline_165hz.py`: Unit tests for latency accounting and benchmark parsing.
- `tests/bench/latency.py`: Synthetic input-to-response latency pipeline (see [latency.md](latency.md)).
- `tests/bench/fullscreen_latency.py`: Input to page flip of a fullscreen client, scanned out directly and composited, on native DRM or with `--rehearse` on a simulated output (see [latency.md](latency.md#fullscreen-client-on-native-drm) and [baseline-fullscreen.md](baseline-fullscreen.md)).
- `tests/bench/baseline_165hz.py`: Dual 1080p 165 Hz headless cadence and latency benchmark (see [baseline-165hz.md](baseline-165hz.md)).
- `tests/bench/cursor_cadence.py`: How evenly a headless output shows a steadily moving pointer while idle, dragging, and under GPU or CPU load, with fixed and variable refresh. `--rate` sets the mouse's polling rate (1000 Hz by default), `--hz` the display's refresh rate (165 Hz) and `--commit-deadline` how many microseconds before a refresh the simulated hardware stops taking commits; 850 is close to a real laptop panel. `held%` counts refreshes that kept an old cursor position, and `age_spread` is how much the age of the shown positions varies; about 0.9 ms is the floor with a 1000 Hz pointer. Under the `heavy` GPU load the cursor gives up some refreshes to late windows by design. Repeat `--floaters PATH` to compare builds. Start it in the session slice, as a real compositor runs there, or the CPU scenarios measure something else:

  ```sh
  systemd-run --user --scope --quiet --collect --slice=session.slice python3 -I tests/bench/cursor_cadence.py
  ```
- `tests/bench/steady_frames.py`: How evenly a game that draws faster than the display is shown, and how evenly it gets its input, next to GPU and CPU load. `latency-game` covers a simulated output with an unlocked frame rate while a 1000 Hz mouse moves. `late` counts refreshes that showed an older frame although a newer one had been finished in time, `age` is how old the shown content is, and `input` how long each motion took to arrive, all in milliseconds. The output refuses commits less than 0.85 ms before a refresh, as a laptop panel on amdgpu did. Repeat `--floaters PATH` to compare builds, and start it in the session slice too:

  ```sh
  systemd-run --user --scope --quiet --collect --slice=session.slice python3 tests/bench/steady_frames.py --hz 60
  ```
