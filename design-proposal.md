# Floaters design proposal

Floaters is a native Linux Wayland compositor with Windows 10 22H2 as its visual and behavioral reference. It separates window policy, input and protocol handling, rendering, and the companion desktop shell. The design aims to avoid compositor-added input delay and measure latency on the reference machine from the first native prototype.

This proposal defines the intended desktop scope. [README.md](README.md) records implemented behavior and remaining work.

Literal zero latency is impossible. Input dispatch must not wait for animation, background work, or a repaint. Device polling, display refresh, client rendering, and drivers still affect the time before a change appears on screen.

## Scope

The compositor covers floating windows, stacking and focus, minimize, maximize, restore, fullscreen, interactive move and resize, edge and corner snapping, Snap Assist, restoring maximized windows by dragging, and keyboard snapping. It also covers Alt-Tab, virtual desktops, Task View, show desktop, Aero Shake, multiple monitors, mixed refresh rates, scaling, and output hotplug.

Server-side decorations provide Windows-style title bars, borders, caption buttons, shadows, and transitions when clients negotiate them. Applications that draw their own chrome retain control of it. A full Explorer replacement, Windows application compatibility, and exact restyling of application-drawn title bars are separate projects.

## Workspace and ownership

| Crate | Responsibility |
| --- | --- |
| `floaters-core` | Window state, focus, stacking, snapping, workspaces, geometry, and action rules. It has no Smithay, graphics, filesystem, or socket dependencies. |
| `floaters-render` | Animation evaluation, shadow parameters, render deadlines, and bounded frame admission. Scene elements and decorations live in the compositor. |
| `floaters-vulkan` | Vulkan device and resource ownership, Smithay renderer integration, buffer import and upload, rendering, and GPU synchronization. |
| `floaters-compositor` | Executable, event loop, Wayland protocols, input routing, outputs, native backend, and frame scheduling. It connects policy to rendering. |
| `floaters-ipc` | A small versioned command and event contract for the shell and tools, with bounded messages and no exposed compositor internals. |
| `floaters-shell` | Wallpaper, taskbar, and application launcher in a separate process. |

Backend, input, protocol, output, scheduling, configuration, and diagnostics remain separate modules inside the compositor. Add crates when a real dependency boundary warrants one.

Core accepts typed events and returns state changes and commands. For example, maximize produces a target placement and configure request; the compositor handles Wayland serials and client acknowledgements. Generational window IDs reject stale references. Explicit state types represent placement, visibility, and interactive operations. Requested geometry, client-committed geometry, and animated presentation geometry remain separate so slow clients and interrupted transitions do not corrupt window state.

## Execution and input

One calloop thread owns mutable compositor state, input routing, protocol dispatch, and presentation scheduling. Input travels from the device through kernel and libinput to seat and focus routing, then to the client with a prompt socket flush. Window actions and cursor updates occur as needed. No frame timer sits in the client input path.

Keyboard, button, scroll, and relative-motion ordering must be preserved. Motion has no added smoothing or artificial delay, and submission uses the newest available cursor position. Pointer acceleration is configurable, including a flat profile. Work per event-loop turn is bounded so client traffic cannot monopolize input. File reads, image decoding, font discovery, and process launching stay out of latency-sensitive callbacks. Background work uses bounded queues with explicit cancellation and shutdown ownership.

Begin without a separate input thread. If measurements show graphics-driver calls block input dispatch, isolate rendering behind a bounded handoff while retaining clear protocol and input ownership.

## Graphics and presentation

Smithay handles Wayland, input, sessions, and DRM composition. Vulkan through Rust's `ash` bindings is the primary graphics API. Smithay 0.7.0 provides Vulkan initialization helpers rather than a complete Vulkan compositor renderer, so `floaters-vulkan` implements the required Smithay renderer interfaces. Pin Smithay and the Rust toolchain during implementation.

Native presentation uses DRM/KMS and GBM with libseat and libinput. Vulkan renders into scanout-compatible buffers presented through DRM/KMS. A nested development backend uses a Wayland Vulkan WSI swapchain; it does not establish native latency acceptance results. Eligible fullscreen clients and hardware cursors may use display planes without Vulkan composition. Plane support depends on the hardware and driver.

The Vulkan crate owns the device, queues, command pools, GPU memory, images, and synchronization resources. It imports compatible client DMA-BUFs without pixel copies, uploads shared-memory buffers using reusable staging allocations, and exposes safe operations to the rendering crate. DMA-BUF import requires querying compatible formats, modifiers, and usage capabilities across Vulkan, GBM, clients, and KMS.

Start with one graphics queue and a small bounded set of reusable frame resources. Avoid `vkDeviceWaitIdle` and `vkQueueWaitIdle` in ordinary rendering. Recycle resources only after GPU completion and retain scanout buffers until display release. Integrate client acquire synchronization and KMS completion fences explicitly. Compile shaders ahead of time, create normal pipelines before interactive use, and batch compatible draws without changing stacking or transparency. Damage tracking and cached shadows limit work. Presentation queue depth is bounded independently of the number of allocated buffers.

Each output has an independent scheduler. It tracks presentation timestamps and observed render duration, estimates the next deadline, and starts composition late enough to include recent input and client buffers while retaining a measured safety margin. At most one presentation submission per output is outstanding, without a FIFO of stale frames. After completion, the scheduler reevaluates current state. Input dispatch continues while waiting for the render deadline, and frame callbacks arrive early enough for clients to produce their next frame. A slow output must not force other outputs to its refresh rate. Static outputs sleep without recurring animation timers.

Hardware cursors use cursor-only updates where supported. Cursor and desktop updates share the output render deadline because both occupy a flip slot. Regression tests require desktop progress during high polling rate cursor motion. Gate VRR on capabilities. Tearing may be an explicit fullscreen option where supported, not a desktop default.

## Synchronization and client responsiveness

Integrate acquire-fence readiness into the event loop and keep unsignalled commits pending. A slow client must not stall input or unrelated windows. Buffer release respects both rendering and scanout completion. Smithay explicit synchronization requires capability detection and transaction blockers for acquire points; do not synchronously wait on fences on the compositor thread.

Interactive resize follows configure and acknowledgement semantics, retains valid committed content while waiting, and bounds outstanding bookkeeping. Popup grabs, pointer constraints, activation requests, and focus changes need explicit rules and tests.

## Effects and interaction

Cache shadow masks or nine-slice textures by scale and appearance rather than blurring an entire window every frame. Cache decorations and glyphs. Evaluate animations using monotonic time and intended presentation time, applying transforms and opacity to existing content where possible. Transitions can be interrupted or reversed from the displayed state and stop scheduling frames when complete. They never delay focus, input delivery, or window actions.

Dragging follows the pointer directly without easing. Clicking a window during a transition interrupts or resolves it immediately, and hit testing matches visible geometry. Damage includes old and new bounds, including shadows. Fullscreen direct-scanout candidates avoid unnecessary overlays and effects.

Backdrop blur is optional and deferred until basic effects meet their budget. Under sustained rendering pressure, reduce optional effect quality before accepting persistent extra frame latency. An effects-off mode provides user choice and a measurement baseline.

## Protocols, configuration, and extension

The compositor supports xdg-shell, shared-memory and DMA-BUF buffers, seats, outputs, decorations, frame callbacks, native presentation feedback, clipboard, client-initiated drag-and-drop previews, named cursor shapes, relative pointer events, pointer constraints, surface viewports, activation, layer shell and X11 applications through Xwayland. The [planned protocol extensions](README.md#remaining-scope) cover fractional scaling, logical output information, text input, clipboard control, window icons and tags, content hints and color management.

The [configuration implementation specification](docs/configuration.md) defines typed live reload, atomic publication, settings-app previews and recovery from unsafe changes. Themes contain colors, dimensions, and animation parameters rather than executable scripts. The initial design has no runtime plugin ABI. Crate boundaries provide extension points without plugin lifetime and compatibility costs.

## Companion shell

The shell is a separate Rust process with Vulkan rendering and a Windows 10-style taskbar. Its first scope includes:

- Solid-color or static-image wallpaper per monitor, with fit and fill controls.
- A bottom taskbar with Start, pinned applications, running application groups, active-window indicators, clock, and show desktop.
- Launching pinned applications, activating or minimizing a single window, and choosing among an application's multiple windows.
- Window context actions for activate, minimize, maximize or restore, close, and pin or unpin where applicable.
- A compact launcher that searches installed applications by name, displays pinned applications, and supports mouse and keyboard selection.
- A taskbar per output, configurable to show local or all windows, with scaling and hotplug support.
- File-based preferences for theme colors, taskbar size, grouping, wallpaper, and pinned applications.

The shell owns taskbar layout, button interactions, application discovery and launching, and wallpaper content. The compositor owns focus, stacking, window placement and actions, keyboard shortcuts, client input, output presentation, Alt-Tab, Task View, live previews, and window animations. The shell can request a picker or preview at a location, while the compositor renders previews without copying window pixels over IPC. For minimize animations, the shell supplies the taskbar button rectangle; the compositor chooses a fallback if the button or output disappears.

Use standard Wayland protocols where suitable and a small private connection for window actions and desktop state that standard protocols do not cover. Messages carry IDs, metadata, and geometry. Queues are bounded, a slow shell can resynchronize from a fresh snapshot, and the compositor never waits synchronously for a shell response. Shell restart reconstructs state from the compositor; shell failure leaves application windows, shortcuts, and window management functional.

The shell uses no browser engine. It redraws when content changes, caches icons and text, stops animation timers when idle, and discovers applications at startup and on relevant filesystem changes rather than on every keystroke.

Defer system tray and device controls, notifications and Action Center, the full Start menu and tiles, file and content indexing, desktop icons, file management, and graphical settings. These can extend the shell or run as separate clients.

## Verification and milestones

The reference machine has a Ryzen 7 5800XT, AMD Navi 14 GPU, DeathAdder V3 mouse, IQUNIX MG65 keyboard, and two connected displays advertising 1080p modes. Native maximum-refresh mode selection has passed manual testing on this machine. Mouse polling and physical input-to-photon latency have not been measured. Native tests require host device access; the sandbox does not expose `/dev/dri`.

First prove Vulkan buffer import, composition, synchronization, native presentation, cursor movement, and resource cleanup using both an accelerated Wayland client and a shared-memory client. Establish a baseline before Windows styling. Then add window behavior, protocol compatibility, decorations and effects, followed by shell integration and hardening. The shell is a separate milestone from the compositor foundation.

Measure event timestamp to compositor dispatch and socket flush, instrumented client receipt to commit, render submission and presentation timestamps, cursor-only and composited updates, CPU and GPU time, memory, allocations, and idle wakeups. External input-to-photon measurement is needed for physical visible latency. Report p95, p99, and worst observed samples, not averages alone. Exercise idle desktop, dragging, resizing, typing, animation, fullscreen rendering, mixed refresh, and CPU/GPU load.

A provisional target is sub-millisecond p99 compositor input dispatch under ordinary desktop load. This is a target to validate, not a measured result or an input-to-photon guarantee. Correctness tests cover window-state transitions, interrupted animations, configure sequences, stale IDs, hotplug, stalled clients, and malformed configuration and IPC. Native runs exercise VT switching and suspend/resume. Software timestamps are not physical input-to-photon measurements.

Review interfaces, synchronization, input ordering, presentation scheduling, Vulkan resource lifetimes, external-memory ownership, and Smithay integration throughout implementation. Use Vulkan validation during development and run formatting, Clippy, tests, documentation checks, and applicable unsafe and FFI checks.
