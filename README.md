# Floaters

Floaters is a Linux Wayland compositor written in Rust that prioritizes low input latency and reducing overall system overhead.

## Highlights

- **Backends.** Native DRM/KMS + GBM + Vulkan on a local VT, nested Wayland WSI inside another compositor, and headless Vulkan for testing.
- **Vulkan composition.** Adaptive compute and graphics composition, explicit synchronization (`linux-drm-syncobj-v1`), `fifo-v1`, `commit-timing-v1`, `wp_tearing_control_v1`, `wp_viewporter`, hardware cursor fast path, VRR, and per-output ICC gamma calibration.
- **Fractional scaling.** Per-output scales in 1/120 steps from 1 to 3 that divide the mode into whole logical pixels, `wp_fractional_scale_v1` with `wl_surface` output enter/leave and preferred buffer scale, so clients draw 1:1 at 1.25, 1.5 or 4/3. Xwayland works in physical pixels at the largest output scale with `Xft.dpi` to match, so X11 windows draw 1:1 too; X11 apps that ignore the DPI draw at 1x and look smaller but sharp.
- **Window management.** Floating windows, server and client decorations, edge/corner snapping with frosted tiling previews, tiles that resize together and swap by dragging, workspaces that come and go with their windows, three-finger swipes, a workspace overview to reorder them and drag windows between them, with all windows on a canvas to pan and zoom, Alt+Tab live-preview switcher, region screenshots, and unresponsive-client recovery prompts.
- **Companion shell (`floaters-shell`).** Taskbar with grouping and pins, Start menu with search and tile groups, system tray (`StatusNotifierItem`), network, hotspot, Bluetooth, volume, microphone and battery status, wallpaper, window hover previews, keyboard layout switcher, AT-SPI accessibility, and 6 bundled locales.
- **Security and portals (`floaters-warden`).** Isolated secure-mode dialogs for polkit, keyring, SSH (`floaters-askpass`), and GPG (`pinentry-floaters`), plus `xdg-desktop-portal` Access and PipeWire ScreenCast.
- **Session lock.** `ext-session-lock-v1` with any lock screen that speaks it, started by `Super+L`, `loginctl lock-session` or suspending. The session stays locked when the lock screen crashes, and [only two things unlock it](docs/guide/desktop.md#session-lock).
- **Display and live config.** Graphical display settings (`floaters-display-settings`), live-reloading `config.toml` with 15-second confirmation trials for risky display changes, and private JSON IPC (`floatersctl`).
- **X11 support.** Rootless Xwayland with Glamor/GLX acceleration, bidirectional clipboard, work-area publishing, and desktop controls.

## Build

Use the Rust toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml):

```sh
cargo build --release --locked --workspace --bins
cargo test --workspace --locked
```

For maximum optimization, `cargo build --profile dist --locked --workspace --bins` builds with fat LTO and `panic = "abort"`. Building the shell needs the `libpulse` development files (`pulseaudio-libs-devel` on Fedora, `libpulse-dev` on Debian). Optional runtime tools are `Xwayland` (X11 apps) and `gio` (desktop entry launching).

## Quick start

### Inside an existing Wayland desktop

```sh
./target/release/floaters --wayland --shell --socket wayland-floaters
```

Launch a client against it from another terminal:

```sh
WAYLAND_DISPLAY=wayland-floaters ./target/release/test-window
```

### On a local virtual terminal

Probe connectors and Vulkan capabilities first:

```sh
./target/release/floaters --check
```

Start the native session (or run under [uwsm](https://github.com/Vladimir-csp/uwsm) with `uwsm start -- floaters --backend drm --shell`):

```sh
./target/release/floaters --backend drm --shell --max-refresh-rate --socket wayland-floaters
```

On kmscon consoles, Floaters asks kmscon to release the display automatically; under tmux, launch through `kmscon-launch-gui floaters ...`.

To allow high global GPU queue priority on drivers that require `CAP_SYS_NICE`:

```sh
sudo setcap cap_sys_nice=ep ./target/release/floaters
```

To register Floaters with `xdg-desktop-portal` (Access and ScreenCast):

```sh
sudo ./packaging/portal/install.sh
```

## Key shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+Alt+Delete` / `Ctrl+Alt+Escape` | Ask to [log out](docs/guide/desktop.md#logging-out): `Enter` logs out, `Escape` cancels. Five presses within 2 seconds exit without asking |
| `Ctrl+Alt+F1`..`F12` | Switch virtual terminal (DRM backend) |
| `Ctrl+Alt+Shift+Backspace` | Revert display trial or reset to safe defaults |
| `Super` (tap) | Open or close Start (`--shell`) |
| `Alt+Tab` / `Alt+Shift+Tab` | Open window switcher |
| Volume up / down keys, headphone buttons or wheel | Change the output volume by 2% (`--shell`) |
| Mute / microphone mute keys | Mute or unmute the output or the microphone (`--shell`) |
| Play/pause, stop, next and previous keys | Control the media player that is playing |
| Brightness and keyboard backlight keys | Change the built-in screen's or the keyboard's light |
| Scroll on the taskbar's speaker or microphone icon | Change that device's volume by 2% (`--shell`) |
| `Super+Space` / `Super+Shift+Space` | Switch keyboard layout |
| `Super+Left` / `Right` / `Up` / `Down` | Snap, maximize, restore, or minimize |
| `Super+Shift+Left` / `Right`, or `Ctrl+Super+Left` / `Right` | Switch workspace, or create one past the last |
| `Super+Shift+Tab` | Open or close the [workspace overview](docs/guide/desktop.md#workspaces-and-the-overview) |
| Three fingers sideways / up / down on a touchpad or touchscreen | Move between workspaces / open the overview / close it |
| `Super+L` | Lock the session |
| `Super+D` | Show the desktop, or bring its windows back if none was opened or restored since |
| `Super+Shift+S` | Take a screenshot (clipboard and `~/Pictures/Screenshots`) |
| `Alt+F4` / `Alt+F11` | Close window / toggle fullscreen |
| `Super+Left/Right drag` | Move or resize window |

## Workspace

Programs live in `apps/`, the libraries they share in `crates/`, and developer tools in `tools/`. Smoke tests and benchmarks are in `tests/`, and desktop integration files in `packaging/`.

| Directory | Package | Purpose |
| --- | --- | --- |
| `apps/compositor` | `floaters-compositor` | `floaters` binary: event loop, backends, Wayland protocols, input, scheduling, config |
| `apps/shell` | `floaters-shell` | `floaters-shell` binary: taskbar, Start, tray, wallpaper, pickers, switcher chrome |
| `apps/warden` | `floaters-warden` | `floaters-warden`, `floaters-askpass`, and `pinentry-floaters` binaries |
| `apps/display-settings` | `floaters-display` | `floaters-display-settings` graphical display arrangement and mode utility |
| `apps/ctl` | `floatersctl` | `floatersctl` command-line client |
| `crates/core` | `floaters-core` | Window state, focus, stacking, snapping, workspaces, geometry |
| `crates/vulkan` | `floaters-vulkan` | Vulkan renderer, adaptive compute/graphics composition, layer blur, buffer import |
| `crates/ipc` | `floaters-ipc` | Versioned JSON IPC protocol, its client, and output arrangement rules |
| `crates/protocols` | `floaters-protocols` | Private Wayland protocol bindings (shell surfaces, switcher, prompts) |
| `crates/desktop` | `floaters-desktop` | XDG directories, desktop entries, and application icons |
| `crates/ui` | `floaters-ui` | Key translation, CPU-drawn frames, the shell appearance settings other windows follow, and the acrylic, dialog card and card pushes that the shell, the warden and the compositor share |
| `tools/latency` | `floaters-latency` | Latency probe, capture and load generators |
| `tools/test-clients` | `floaters-test-clients` | Wayland clients the smoke tests run |

## Documentation

| Document | Topic |
| --- | --- |
| [Desktop, shell, and X11](docs/guide/desktop.md) | Window behavior, shell UI, warden prompts and portals, display settings, Xwayland, IPC |
| [Compositor configuration](docs/guide/configuration.md) | `config.toml` schema, outputs, layer blur, keyboard, stylus, `floatersctl`, settings IPC |
| [Shell settings](docs/guide/shell-settings.md) | `shell.toml` options for taskbar, tray, Start tiles, appearance, clock, and wallpaper |
| [Input and cursor latency](docs/design/input-latency.md) | Scheduling, adaptive composition, hardware cursors, trace flags, diagnostics |
| [Testing and verification](docs/testing/README.md) | Unit tests, GPU pixel tests, and headless/Cage smoke test scripts |
| [Latency testing](docs/testing/latency.md) | Synthetic input-to-response pipeline and workload modes |
| [165 Hz latency baseline](docs/testing/baseline-165hz.md) | Dual 1080p 165 Hz headless benchmark results |
| [Window animations](docs/design/window-animations.md) | Animation curves, durations, and Windows 10 reference measurements |
| [Configuration specification](docs/design/live-configuration.md) | Internal live-configuration design, transaction state machine, and crash contract |
| [Design proposal](docs/design/architecture.md) | Overall architecture and scope |
| [Vendored patches](vendor/README.md) | Local patches to Smithay, `wayland-backend`, and Naga |

## Current gaps

- **Window management.** Snap Assist, moving windows between workspaces, Aero Shake, rounded shadow masks, and primary-selection / cross-protocol X11 drag-and-drop. With outputs at different scales, X11 windows on the lower-scale ones are downscaled, since X11 has a single scale.
- **Planned Wayland protocols.** `zwp_text_input_manager_v3`, `ext_data_control_manager_v1` / `zwlr_data_control_manager_v1`, `wp_color_manager_v1`, `xdg_toplevel_tag_manager_v1`, and `wp_content_type_manager_v1`. The experimental `xx_fractional_scale_v2` isn't offered: it moves every coordinate of a surface into its own scaled space (input regions, window geometry, configures, pointer events), which Smithay's surface handling doesn't support, and no toolkit implements it yet.
- **Hardware validation.** Physical input-to-photon measurements, multi-display hotplug and suspend/resume acceptance across more GPUs, and long-run Vulkan resource stress testing.
