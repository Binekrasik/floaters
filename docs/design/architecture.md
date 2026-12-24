# Floaters architecture and design

Floaters is a Linux Wayland compositor written in Rust with Windows 10 22H2 as its visual and behavioral reference. It separates window policy, protocol/input handling, Vulkan rendering, the companion desktop shell, and secure prompts into distinct crates and processes.

For current status and usage, see [README.md](../../README.md) and [desktop.md](../guide/desktop.md).

## Goals and boundaries

- **Low input delay.** Input dispatch must never wait on animations, disk I/O, or a pending repaint. Physical device polling, display refresh, client rendering, and GPU drivers still bound end-to-end latency.
- **Windows-style floating desktop.** Floating windows, stacking and focus, minimize/maximize/restore, fullscreen, edge and corner snapping, drag-to-restore, Alt+Tab live previews, virtual desktops, show desktop, multi-monitor mixed refresh rates, and hotplug. Planned additions include Snap Assist, Task View, Aero Shake, and fractional scaling.
- **Explicit decoration boundaries.** Server-side decorations provide title bars, borders, caption buttons, and shadows when negotiated; client-decorated apps keep control of their own chrome.

## Workspace layout

| Crate | Responsibility |
| --- | --- |
| `floaters-core` | Pure window policy: focus, stacking, snapping, workspaces, geometry, and action rules (no graphics, Smithay, filesystem, or socket dependencies). |
| `floaters-vulkan` | Vulkan device and resource ownership (`ash`), Smithay renderer integration, adaptive compute/graphics composition, layer blur, DMA-BUF import, and SHM upload. |
| `floaters-compositor` | `floaters` binary: calloop event loop, DRM/Wayland/headless backends, Wayland protocols, Xwayland, input routing, scheduling, live config, and diagnostics. |
| `floaters-ipc` | Versioned JSON IPC protocol (v1 desktop commands, v2 live configuration), its client, and the rules output arrangements follow. |
| `floaters-protocols` | Private Wayland protocols for shell surface shapes, switcher layouts, and isolated secure prompts. |
| `floaters-shell` | Separate-process desktop shell (taskbar, Start menu, system tray, wallpaper, pickers, Alt+Tab chrome, layout switcher) rendered via `thornyui`. |
| `floaters-warden` | Separate-process secure prompt daemon (`floaters-warden`, `floaters-askpass`, `pinentry-floaters`) handling polkit, keyring, askpass/pinentry, and `xdg-desktop-portal` Access/ScreenCast. |
| `floaters-display` | Standalone `floaters-display-settings` graphical monitor arrangement and mode utility. |
| `floaters-desktop` | XDG directories, desktop entries, and application icon lookup and decoding. |
| `floaters-ui` | What the shell, warden, and display settings share between `thornyui` and Wayland: key translation, CPU-drawn frames, and the shell's appearance settings. The compositor takes the look of its dialogs and overview from it: the accent, the acrylic, the dialog card and the card pushes. |
| `floatersctl` | Command-line IPC client. |
| `floaters-latency` | Latency probe, capture and load generators. |
| `floaters-test-clients` | Wayland clients the smoke tests run. |

Core accepts typed events and returns state changes and commands; the compositor handles Wayland serials and client acknowledgements. Requested geometry, committed client geometry, and animated presentation geometry stay separate so slow clients or interrupted transitions never corrupt window state.

## Execution and input model

- One calloop event-loop thread owns mutable compositor state, input routing, protocol dispatch, and presentation scheduling.
- Input flows from kernel/libinput in bounded batches straight to seat/focus routing and client sockets with prompt flushing. No frame timer sits in the client input path.
- Client Wayland dispatch is bounded per turn so noisy clients cannot starve input. File I/O, config parsing, desktop-entry discovery, and process spawning run off the event loop with bounded queues.

## Graphics and presentation

- **Native backend.** Uses Smithay for Wayland, libseat, libinput, and DRM/KMS/GBM, paired with `floaters-vulkan` for GPU composition. Eligible fullscreen clients scan out directly on the primary plane; hardware cursors use a separate atomic fast path.
- **Nested and headless backends.** Nested mode presents via a Wayland Vulkan WSI swapchain for development; headless mode renders on a DRM render node without KMS for automated testing and benchmarks.
- **Per-output scheduling.** Each output tracks its own refresh phase and render cost, late-latching frames before vblank with at most one outstanding KMS flip per CRTC and bounded per-output Vulkan submission slots. A slow output never forces another output to its refresh rate, and idle outputs run no repaint timers.
- **Nonblocking synchronization.** Explicit sync (`linux-drm-syncobj-v1`) and implicit DMA-BUF readiness wait on calloop event sources. `vkDeviceWaitIdle` and `vkQueueWaitIdle` are avoided during normal rendering, and resources retire only after GPU and display completion.
- **Adaptive effects.** Under sustained GPU pressure, live backdrop blur and drop shadows suspend automatically to preserve frame pacing.

## Companion processes

- **`floaters-shell`** communicates via standard Wayland layer-shell, private Wayland protocols, and the private JSON IPC socket. The compositor never blocks on the shell; if the shell crashes or restarts, windows, shortcuts, and Alt+Tab remain functional.
- **`floaters-warden`** connects over a dedicated `WAYLAND_SOCKET` so only it can bind `floaters_prompt_manager_v1` and trigger secure mode.
- **Configuration** uses typed, live-reloaded TOML rather than a runtime plugin ABI (see [live-configuration.md](live-configuration.md)).
