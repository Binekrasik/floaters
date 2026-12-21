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

# Xwayland shutdown ownership regression tests
cargo test --locked -p floaters-compositor xwm_shutdown -- --ignored

# Standalone vendored Smithay cursor-copy test
rustc --edition 2021 --test vendor/smithay-0.7.0/src/backend/drm/compositor/cursor_copy.rs -o /tmp/floaters-cursor-copy-tests
/tmp/floaters-cursor-copy-tests
```

## Smoke test scripts

Smoke scripts run Floaters in an isolated headless session (either `--backend headless` directly on a Vulkan render node, or nested inside headless `cage` with `WLR_RENDERER=vulkan`). Every script starts a private D-Bus session bus via `dbus-broker-launch` so test shells, the warden, and activation environment updates never touch your live desktop session.

Build release binaries and examples first:

```sh
cargo build --release --locked --workspace --bins --examples
```

Most scripts accept `--release`, `--shell` (where applicable), and `--artifacts /tmp/<short-dir>` (keep artifact paths short because Unix socket paths have a 108-byte limit). Nested input injection uses `--test-input` and is disabled in normal runs.

| Script | What it verifies | Key dependencies |
| --- | --- | --- |
| `scripts/visual-smoke.py` | End-to-end window controls, snapping, fullscreen, workspaces, Alt+Tab, resize, shell launch/recovery, Vulkan validation | `cage`, `grim`, `zenity` |
| `scripts/alt-tab-smoke.py` | Switcher acrylic chrome, live blur reload, Wayland/X11/minimized previews, shell crash fallback, switcher-only mode | `cage`, `grim`, Xwayland, Pillow, GTK 3 |
| `scripts/layer-blur-smoke.py` | Live `[layer_blur]` reload, shell transparency, and tint math with Vulkan validation | `cage`, `grim`, Pillow |
| `scripts/configuration-smoke.py` | Live config IPC, slider previews, owner loss, rename-over edits, managed saves, `--supervisor` recovery | `cage`, `grim` |
| `scripts/output-config-smoke.py` | Headless multi-output `config.outputs`, layout validation, confirmation trials, rotation, overscan, VRR, ICC profiles, capture | Vulkan render node, Pillow |
| `scripts/output-scale-smoke.py` | Headless fractional scaling: refused fractional-pixel scales, scaled layout and capture size, `wp_fractional_scale_v1` / `wl_surface.enter` traffic, a client buffer drawn 1:1, an X11 client's outputs, DPI, 1:1 drawing and pointer input, and the shell on a scaled output; `--scale` picks the scale (default 1.5) | Vulkan render node, Xwayland, `xprop`, Pillow, GTK 3 |
| `scripts/battery-smoke.py` | Taskbar battery indicator at regular and compact heights against a fake UPower and power profile service on a private system bus: placement, charge and profile changes, removal | Vulkan render node, `dbus-broker-launch`, GI, Pillow |
| `scripts/sound-smoke.py` | Volume and microphone indicators, volume keys, volume slider, sound panel, server restart, against a private PipeWire with null devices | Vulkan render node, `dbus-broker-launch`, `pipewire`, `wireplumber`, `pipewire-pulse`, `pactl`, Pillow |
| `scripts/display-settings-smoke.py` | `floaters-display-settings` UI staging, layout drag, and apply flow | Vulkan render node, Pillow |
| `scripts/screenshot-smoke.py` | Region/output capture, PNG and clipboard equality, popup preservation, open-file limit warning | Pillow, `wl-clipboard` |
| `scripts/secure-prompt-smoke.py` | `floaters-warden` secure mode, input isolation, and test prompt flow | Vulkan render node, Pillow |
| `scripts/session-lock-smoke.py` | `Super+L`, logind lock and unlock on a fake logind, killed, missing, failing and refused lock screens, forged signals, output changes, and captures that go blank while locked; `--hyprlock` adds the real hyprlock, also with a screenshot of the desktop as its background | Vulkan render node, `dbus-broker-launch`, GTK 3, GI, Pillow |
| `scripts/wlr-screencopy-smoke.py` | `zwlr_screencopy_manager_v1` compared with `ext-image-copy-capture-v1`: whole outputs, regions, `copy_with_damage`, pacing, the cursor, rotated and scaled outputs | Vulkan render node, GTK 3, GI, Pillow |
| `scripts/screencast-smoke.py` | `ext-image-copy-capture-v1` and ScreenCast portal streaming | Vulkan render node, PipeWire |
| `scripts/tray-smoke.py` | `StatusNotifierItem` drawer, pinning, unpinning, drag-to-pin, check-row menus, and icons surviving another item's updates | `dbus-broker-launch`, `cage`, `grim`, Pillow, GI |
| `scripts/keyboard-layout-smoke.py` | `Super+Space` cycling, layout popup pixels, cancellation, and live `[keyboard]` reload | `cage`, `grim`, Pillow, GTK 3 |
| `scripts/accessibility-smoke.py` | AT-SPI tree inspection and shell actions on a private accessibility bus | `dbus-broker-launch`, `libatspi`, GI |
| `scripts/shell-locale-smoke.py` | Arabic RTL shell layout at 200% text scaling | `cage`, `grim`, Pillow |
| `scripts/session-name-smoke.py` | Shell session naming (pass the `floaters-shell` test binary path) | `cargo test -p floaters-shell --no-run` |
| `scripts/cursor-smoke.py` | GTK drag-preview placement, drop transfer, and disconnect cleanup | `cage`, `grim`, Pillow, GTK 3 |
| `scripts/cursor-defaults-smoke.py` | Cursor theme inheritance, XSETTINGS/Xresources, and custom cursors in GTK 3/4, SDL2, and Xlib; X11 cursor size on an output at 1.2 | `cage`, `grim`, Xwayland, GTK 3/4, SDL2, `xrdb`, `gsettings` |
| `scripts/touch-stylus-smoke.py` | Touch and stylus input, title-bar drags, and stylus acceleration | Vulkan render node |
| `scripts/xwayland-smoke.py` | X11 launch, keyboard, menus, bidirectional clipboard, work areas, GLX acceleration, Xwayland crash cleanup | `cage`, `grim`, Xwayland, `glxinfo`, `glxgears`, `gio`, `xprop`, Pillow, GTK 3 |
| `scripts/window-drag-smoke.py` | Wayland/X11 title-bar drags, tiling zones, retraction, offscreen drags, and hover suppression | `cage`, `grim`, Xwayland, Pillow, GTK 3 |
| `scripts/tiling-smoke.py` | Tiled windows: shared-edge and `Super+right-drag` resizing, drag resistance, swapping, untiling | Xwayland, Pillow, GTK 3 |
| `scripts/window-resize-smoke.py` | All 8 resize cursors/directions on SSD, GTK 3/4, and libadwaita CSD, `Super+right-drag`, size limits | `cage`, `grim`, Xwayland, `xprop`, Pillow, GTK 3/4, libadwaita |
| `scripts/pointer-lock-smoke.py` | Wayland and X11 SDL2 pointer lock and unaccelerated relative motion | `cage`, Xwayland, SDL2 |
| `scripts/chromium-decoration-smoke.py` | Wayland session inheritance and CSD maximize/restore in Chromium | `cage`, `grim`, `chromium-browser`, `gio`, `gsettings` |
| `scripts/chromium-tab-smoke.py` | `xdg_toplevel_drag_v1` tab detach, reinsert, and merge (`--browser` defaults to Helium) | `cage`, `grim`, Chromium/Helium |
| `scripts/calculator-resize-smoke.py` | Floating window size adoption across GNOME Calculator mode switches | `cage`, `grim`, `gnome-calculator`, GTK 3 |
| `scripts/prism-startup-smoke.py` | SSD geometry alignment and wizard interaction in Prism Launcher | `cage`, `grim`, Prism Launcher |
| `scripts/electron-drag-smoke.py` | Electron CSS drag/no-drag title bars and resizing (`--electron /path/to/electron`) | `cage`, `grim`, Electron, Xwayland |

## Native DRM smoke test

Run from an active local virtual terminal (takes control of the monitor):

```sh
python3 scripts/native-shell-smoke.py --release --max-refresh-rate
```

Checks taskbar mapping on every output, reserved work areas, a Vulkan client, clean shutdown, and console display/keyboard restoration.

## Latency and benchmark scripts

- `python3 -I scripts/test_latency_pipeline.py` and `python3 -I scripts/test_baseline_165hz.py`: Unit tests for latency accounting and benchmark parsing.
- `scripts/latency-test.py`: Synthetic input-to-response latency pipeline (see [latency-testing.md](latency-testing.md)).
- `scripts/baseline-165hz.py`: Dual 1080p 165 Hz headless cadence and latency benchmark (see [baseline-165hz.md](baseline-165hz.md)).
