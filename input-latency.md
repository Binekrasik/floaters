# Input and cursor latency

The [synthetic latency pipeline](docs/latency-testing.md) measures injected mouse motion
through a responding client to observed output pixels in an isolated background session,
or to hardware presentation feedback on an available native seat. Its Vulkan application
supports graphics, compute and combined load. The endpoints and their measurement limits
are recorded with each run.

Native cursor movement has its own scheduling request and atomic position path. It keeps only the latest pointer position and updates an existing hardware cursor without constructing a desktop scene. Desktop damage renders promptly. Position-only hardware cursor commits also submit promptly on idle outputs and leave time for client damage on recently active outputs. Smithay owns all plane claims, buffers, commits and flip completions.

A CRTC admits one outstanding flip, including cursor-only commits. Movement during a pending flip survives its completion. Desktop rendering and KMS presentation have separate ownership. One prepared desktop retains its feedback and buffers until it enters KMS. A prepared desktop enters KMS as soon as the event loop observes its completion fence through calloop. When the driver accepts `IN_FENCE_FD` and the fence is still unsignaled 1.5 milliseconds before the frame's target refresh (a quarter of the refresh interval above 166 Hz), the desktop enters KMS with its fence instead, and the kernel flips at the first refresh after the GPU finishes. A frame that finishes in that last window then no longer misses its refresh because of the userspace wakeup and commit. Frames without a target refresh and frames already past it commit with their fence at once. Without driver fence support, only ready compositor frames enter KMS. Hardware cursor position commits remain available while desktop rendering waits on the GPU in userspace, independently of Vulkan submission capacity. Ready desktops refresh matching cursor images from the latest coordinates immediately before submission. If the image or visibility changed, the ready desktop disables its cursor plane and requests a fresh scene, preserving desktop progress. For two refresh intervals after the last desktop presentation, a position-only hardware cursor commit leaves the slot available for client damage until 2.75 milliseconds before the next refresh, capped at half the refresh interval. After that activity window, cursor updates submit promptly. Cursor-only presentations do not extend desktop activity. An overdue cursor deadline stays due even when the event loop wakes after its target refresh. This keeps high polling rate motion from taking a flip slot ahead of an application frame. Driver presentation timing determines when a nonblocking atomic update becomes visible. Floaters has no physical input-to-photon measurement or measured comparison with GNOME or Windows.

```mermaid
flowchart TD
    A[Kernel evdev and libinput] --> B[Bounded input batch]
    B --> C[Pointer focus and window actions]
    C --> D[Ordered client events and batch flush]
    C --> E[Cursor requests on intersecting outputs]
    E --> F[Retain latest position during pending flip]
    F --> L[Available presentation slot]
    L --> G[Hardware cursor submits promptly when desktop is idle]
    G --> H[Cursor-only atomic position commit]
    C --> I[Desktop damage, image change, output crossing or software fallback]
    I --> J[Start scene and Vulkan composition promptly]
    K[Window and client damage] --> I
    H --> M[KMS presentation and completion]
    J --> N[Asynchronous GPU readiness]
    N --> L
    L --> M
```

## Cursor presentation

Named cursor frames use persistent ARGB memory images with cached Vulkan textures. Theme lookup and decoding run at startup. Each frame's identity and content commit remain stable across movement and unrelated redraws. Memory storage permits Smithay's GBM cursor upload without making Vulkan resources transferable between threads. Cursor-plane padding is transparent.

`queue_cursor_position` in the local Smithay patch accepts an unchanged element already assigned to a cursor plane. It checks the output scale, transform, image identity, content commit, size and visibility. It copies the owned plane state, changes only the cursor destination, and submits a nonblocking atomic flip with the normal completion event. The current desktop buffers remain retained through cursor-only completions. No legacy cursor ioctl changes Smithay's plane state.

A changed cursor, a hidden cursor, output entry or departure, multiple cursor elements, an active drag preview, or unavailable planes uses scene rendering. A rejected cursor position commit disables cursor-plane assignment for that output and uses Vulkan composition. Outputs without an assigned cursor plane treat movement as desktop damage, giving software cursor rendering the remaining refresh interval. The first rejected position-only update falls back to composition in the same turn. Due desktop damage takes precedence over another cursor-only update. Both cursor-only and desktop completions update the output's refresh phase, keeping subsequent submissions paced to the display.

Hardware assignment depends on size, format, scaling, transform and driver support. Nonblocking submission does not guarantee an immediate display update. The [kernel KMS documentation](https://docs.kernel.org/gpu/drm-kms.html#standard-plane-properties) describes atomic plane ownership and cursor ioctl restrictions.

## Output damage and input work

Ordinary motion requests updates only on outputs intersecting the old or new cursor bounds. Bounds include theme or client hotspots and surface-tree extents. Drag previews damage the outputs intersecting their old or new bounds. The last requested bounds also cover an image that shrinks or becomes hidden. Cross-output overlap requests both outputs.

Dragging configures the affected window and damages its old and new outputs. Mapped client commits, subsurfaces and popups request their owning output. Mapping, focus and desktop-wide actions retain their own redraw requests.

The Rust Wayland backend provides a bounded dispatcher. Floaters admits at most 256 requests or one millisecond per turn and rotates clients after 64 requests. It retains clients with unread buffered messages and continues without sleeping, even when the kernel socket is no longer readable. Request order within a client stays intact. A single request callback can exceed the time budget; callbacks are not preempted.

Ready input is sampled before client work and again before each output scene. Libinput batches contain at most 256 events and preserve motion, button, axis and keyboard ordering. Client sockets flush at the end of each batch. This bounds the number of input events per batch; it does not impose a wall-clock limit on every handler.

Clients bind `zwp_relative_pointer_manager_v1` for relative mouse input. Native events preserve libinput's accelerated delta, unaccelerated delta and microsecond timestamp. The compositor forwards these events during input dispatch, including while the pointer is locked or confined, without waiting for a rendered frame. Unaccelerated motion is available independently of the cursor's acceleration profile. It is not a measurement of input latency or a direct HID packet stream.

`zwp_pointer_constraints_v1` provides locking and confinement for the application with keyboard and pointer focus. A lock stops absolute motion and retains relative motion, buttons and scrolling. Confinement intersects the client's region with its surface bounds and input region; movement clips at boundaries, slides along edges and cannot cross holes. Constraints release on application focus loss, native seat suspension, parent focus loss, surface destruction or client disconnect. Persistent constraints can reactivate when focus and region requirements are satisfied. Committed cursor-position hints apply when a lock ends.

The nested backend requests a parent pointer lock while a child constraint is active. Winit supplies the parent's unaccelerated relative deltas without its accelerated values or original timestamps. Floaters uses those deltas for both relative-pointer delta fields and timestamps receipt with its monotonic clock. A parent without pointer-lock support cannot provide nested capture. Native input remains the reference for device timestamps and distinct accelerated and unaccelerated values.

SHM imports reuse one texture per surface and renderer when dimensions and format match. They copy the bounding rectangle of clipped buffer damage into retained CPU pixels and upload only that rectangle. New textures receive the full buffer. Texture and staging owners retain resources through GPU completion. GPU submission capacity stays at two; exhausted slots defer desktop work until completion readiness while preserving damage and cursor requests.

Each output retains at most one prepared desktop alongside its pending KMS frame. Three consecutive render waits of at least half its refresh interval permit preparation during the next presentation, so a single slow frame does not. A quick completion restores shallow admission. A flip outstanding for a full refresh also permits one preparation. Damage arriving during preparation stays dirty for the next admission rather than accumulating scene snapshots. The two shared Vulkan submission slots stay bounded. Oldest output admission wins available capacity, with deadlines breaking ties, so a continuously damaged output cannot repeatedly take capacity ahead of an older requester. Hardware cursor admission does not consume these slots.

Session suspension discards prepared desktops and their feedback while retaining GPU-read buffers through completion. Pending KMS flips retain completion ownership. Disconnected outputs transfer GPU-read buffer guards to backend retirement storage until their fences signal.

## X11 rendering

Xwayland receives DMA-BUF version 4 feedback containing the Vulkan render device and supported formats. This permits accelerated Glamor and direct-rendering GLX. Its buffers enter the same import, acquire-fence, presentation-feedback and native scanout paths as Wayland buffers. The compositor adds no X11-specific staging copy, recurring frame timer or presentation queue. Buffer compatibility and native plane assignment still determine whether KMS can scan a buffer directly. A surface whose primary output is native gets per-surface DMA-BUF feedback from that output. Once its buffer is shown on a plane, or was tried for one and rejected, the feedback adds a preferred scanout tranche with the formats and modifiers the output's primary and overlay planes accept and the renderer can also import. The primary plane may show a buffer whose format differs from the swapchain's, such as an opaque XRGB8888 fullscreen game, whenever the KMS test commit accepts it.

Smithay reads XWM events on an owned worker with a five-event channel. Calloop dispatches at most six queued XWM events per turn and wakes again for remaining work. Window management stays on the compositor thread. Clipboard offers flush their X11 requests immediately, without waiting for another XWM event. Xwayland starts before the event-loop thread raises its CPU priority.

The X11 smoke test verifies accelerated GLX rendering, keyboard delivery, menus and clipboard transfers on the reference GPU. These checks establish functionality and GPU acceleration; they do not measure X11 input-to-photon latency or a latency difference against native Wayland clients.

## Scheduling and diagnostics

The native and nested compositor renderers request global GPU priority `HIGH`, preferring `VK_KHR_global_priority` and accepting `VK_EXT_global_priority`. This is system-wide priority, separate from the queue's device-local floating-point priority. Ordinary application renderers use normal priority. A denied or unavailable priority request retries device creation once at normal priority; unrelated device errors propagate. Startup logs report the result. The [Vulkan global priority specification](https://docs.vulkan.org/refpages/latest/refpages/source/VK_KHR_global_priority.html) describes driver resource allocation and permission checks. On the reference RADV driver, high priority requires `CAP_SYS_NICE`; setup is in [README.md](README.md).

After workers and the shell start, the event-loop thread requests nice level -10, preserving any already higher priority. The other threads and shell-launched applications keep their existing priority. The thread restores its previous nice level when its loop exits. Raising CPU priority requires a sufficient `RLIMIT_NICE` or `CAP_SYS_NICE`; denial logs a warning. The compositor uses the ordinary CPU scheduling class.

Explicit acquire points and implicit DMA-BUF readiness defer client commits through event sources. A waiting commit retains the surface's current state and does not block input or other clients' commits. Vulkan submissions and presentation retirement poll completion without waiting on the event-loop thread. GPU priorities improve scheduling preference but cannot bound GPU preemption, memory eviction or driver delays.

Each output measures scene CPU time, submission CPU time, observed fence readiness and presentation separately. Native desktop rendering starts as soon as damage, presentation admission and GPU capacity permit. It does not delay work based on recent cheap GPU samples. This leaves more time for unpredictable application GPU contention, at the cost of sampling desktop state earlier in the refresh interval. Recently active outputs retain a separate CPU/KMS allowance for hardware cursor positions. Idle outputs avoid that deliberate wait. Sync-file readiness, DRM events and the nested presentation worker wake the event loop. Fence checks never block; their timing includes event-loop delay.

An unchanged frame paces further callback-only requests for one refresh interval. New window geometry, attached client buffers and cursor movement across pixel bounds cancel that cooldown. Cursor samples within unchanged bounds retain pacing, including software cursors. Pending flips and exhausted GPU submission slots still defer rendering. This avoids holding new visible work behind an earlier no-op frame.

Fully opaque window elements retain their opaque coverage during motion and scaling, allowing Smithay to omit covered client pixels and background clears. Fades and partially opaque elements keep conservative coverage. This reduces work during transitions; ordinary dragging already preserves coverage when the snapshot and displayed geometry match.

Native composition runs `compose.comp` on a compute-only queue when the device supports it (see [README.md](README.md)). The CPU encodes each frame's clears and quads, clipped to their scissors, into a host-visible storage buffer. Every 16x16 pixel tile gets the ordered list of commands that touch it, so GPU work scales with each tile's own commands rather than with the frame's command count. A tile's list starts at the last command that overwrites the whole tile without reading it: a clear, or an axis-aligned quad with full alpha whose texture has no alpha channel or whose client-declared opaque region covers the tile. Each workgroup composites one listed tile, applies its commands in order with premultiplied-alpha blending, reads the target only beneath a translucent source, and stores only the pixels a command touched. Commands sharing a texture share a sampler slot. A dispatch holds as many commands as fit 256 distinct textures, the length of its sampler array; later dispatches wait on a storage-image barrier, and a dispatch skips tiles that later commands overwrite. Axis-aligned rectangles with linear texture coordinates, the shape of every untransformed or 90-degree-rotated element, arrive with exact pixel bounds under the top-left rule, so the shader evaluates only their texture coordinates. Other quads use the graphics pipeline's two-triangle split. A sample on an edge shared by two triangles belongs to exactly one of them, so translucent quads never blend twice along their diagonal. Render targets use storage usage and `GENERAL` layout. Scanout modifiers are advertised only when they allow storage images. A GPU test renders a mixed scene through both pipelines and requires every channel to match within one step. Another composites into a GBM scanout buffer for every advertised modifier and samples it back.

Vulkan timestamp queries measure command-buffer execution where the composition queue supports timestamps. These intervals can include GPU synchronization stalls. Query pools belong to the two submission slots and are read only after the corresponding fence signals. Completed timing storage holds at most 64 submissions.

`--latency-trace` reports median, p95, p99 and worst values from a rolling window of at most 256 samples per metric every five seconds of event-loop activity. Native output reports also include cursor-path and missed-refresh counters. `cursor_interval` is the time between consecutive flips that moved the visible cursor on that output; a gap of 100 ms or more counts as the pointer having stopped and is not recorded.

`--frame-trace` logs one `frame` line per completed native flip, separately from the rolling reports. `kind` is `desktop` or `cursor`, and `sample_at_us` is the monotonic time the scene or cursor position was sampled. The other times are microsecond offsets from that sample: `render_us` is when the render call, which ends with the Vulkan submission, returned, `ready_us` is when the event loop observed the GPU fence, `commit_us` is the start of the KMS commit call, `flip_us` the completion timestamp and `target_us` the refresh the scheduler aimed for. `commit_cpu_us` is the duration of the KMS commit call. `gpu_us` is the GPU timestamp execution time. `missed` marks a desktop flip more than one millisecond after its target. `fenced` marks a commit that carried an unsignaled render fence, so its `ready_us` can follow `commit_us`. `overlap` marks a desktop rendered while the previous flip was pending. `scanout` classifies the desktop frame's direct scanout: `no_candidate` when no element other than the cursor covers the output, `direct` when a client buffer is on the primary plane, and otherwise the reason the covering element was composited: `occluded` by elements above it, `no_client_buffer` (shared memory, decorations, an animation or a blur sample area), `format_unsupported` by the planes, `test_failed` in the KMS test commit, or `not_attempted` for blended, transformed, cropped or scaled buffers. Changes in this classification are also logged at info level as `direct scanout status changed`, without either trace option. `cursor_moved` and `cursor_interval_us` describe visible cursor motion as above. At 165 Hz with two outputs, the trace adds a few hundred lines per second. Input dispatch and client dispatch use the event-loop report. Native logs include pointer timestamp age at submission. Nested reports include client dispatch, GPU execution and fence observation; parent presentation determines their timing.

For detailed cursor-plane rejection messages, enable Smithay tracing:

```sh
RUST_LOG=info,smithay::backend::drm::compositor=trace \
  ./target/release/floaters --max-refresh-rate --latency-trace
```

These logs are software timings, not physical latency. An idle event loop has no diagnostics-only wakeup. First presentation, unavailable timestamps and direct scanout can leave individual metrics absent.

## Comparison settings

Use an optimized build for latency comparisons:

```sh
cargo build --release --locked --workspace --bins --examples
./target/release/floaters --backend drm --max-refresh-rate --latency-trace --frame-trace \
  --pointer-accel flat --pointer-speed 0
```

`--pointer-accel flat|adaptive` and `--pointer-speed -1..1` apply to native pointer devices, including hotplug. Without them, libinput uses its device defaults. Startup logs report each device's actual profile and speed. Match mouse DPI, speed, profile, output mode and workload when comparing desktops. A flat acceleration profile changes movement mapping; it does not establish lower presentation latency. See the [libinput acceleration documentation](https://wayland.freedesktop.org/libinput/doc/latest/pointer-acceleration.html).

Add `--composition graphics` to compare against the graphics pipeline under the same workload.

Capture idle desktop, dragging, CPU load, GPU load and simultaneous mixed-refresh output runs separately. Physical comparisons need the same mouse and display settings and an external input-to-photon measurement.

## Verification

GPU-priority tests cover ordinary application queues, KHR and EXT extension selection, a single normal-priority retry after denial or exhaustion, and preserving unrelated device errors. A surface regression holds one client's commit behind an unsignaled blocker, checks that its current state remains available while another client's commit progresses, and applies the waiting state after release.

Regression tests cover immediate desktop admission, cursor submission on idle outputs, overdue cursor deadlines, hardware cursor deferral on active outputs, software cursor damage, pending movement, preserved desktop damage, cursor-only refresh pacing, idle transitions, submission capacity, reset, output intersections, bounded request draining, request order, zero dispatch budgets and fixed-size statistics. A deterministic scheduler test requires all 165 desktop refresh slots during one simulated second with 2,000 Hz and 8,000 Hz motion, including client damage arriving one millisecond after vblank. This tests admission without measuring native FPS or per-event input processing costs. GPU tests cover cursor identity/storage, solid and textured rendering, partial uploads preserving surrounding pixels, and completed timestamp queries. The isolated visual smoke test exercises real Vulkan and GTK SHM clients with Vulkan validation enabled.

A 2026-11-04 scheduler regression models three seconds at 60, 144 and 165 Hz, with client damage arriving one millisecond after each vblank. After one second of cheap frames, GPU completion alternates between one twelfth and three quarters of the refresh interval. Every frame fits within its refresh interval when started promptly. Runs cover both a stationary pointer and 8,000 Hz motion.

| Simulated refresh rate | Presentations before | Presentations after | Available refreshes |
| --- | ---: | ---: | ---: |
| 60 Hz | 156 | 180 | 180 |
| 144 Hz | 374 | 432 | 432 |
| 165 Hz | 428 | 495 | 495 |

The old scheduler delayed desktop rendering toward vblank based on recent readiness samples. Variable GPU delays exceeded that allowance and lost refreshes despite fitting in the available interval. GPU readiness also advanced hardware cursor deadlines, allowing cursor-only flips to take a slot before client damage. The regression reproduces scheduling losses without a graphics driver, so these counts are simulated presentations, not measured native FPS. [Niri's redraw loop](https://github.com/niri-wm/niri/blob/main/docs/wiki/Development%3A-Redraw-Loop.md) also starts queued redraws promptly after presentation admission. Physical GPU load and Blender acceptance remain necessary to establish the effect on the reported slowdown.

Native testing then exposed cursor lag on an empty desktop. The initial cursor-only policy deferred every output until 750 microseconds before the next refresh and recalculated a future target on each readiness check. A late wake could therefore postpone an already overdue cursor update by another refresh. Regression tests reproduce both the idle wait and the advancing overdue deadline. Cursor-only updates now submit promptly after desktop activity expires, and active-output deadlines stay anchored to the previous presentation with a larger CPU/KMS allowance. The GPU-contention regression continues to preserve every simulated desktop refresh. Physical cursor latency remains unmeasured.

The 2026-11-04 release visual smoke run uses an isolated headless Cage display on the Radeon 780M with a concurrent offscreen Vulkan job issuing 32 blended 4096 by 4096 draws per submission. GPU busy samples have median 91%, minimum 49% and maximum 98%. SHM and Vulkan client mapping, window controls, resize, shortcuts and shutdown pass with Vulkan validation enabled and no validation errors or panics. This is a functional contention check of the nested backend, whose scheduling is unchanged. It does not measure the native scheduling improvement. Artifacts and the temporary load driver are in `/tmp/floaters-stability/`.

Native cursor-plane commits, pending-flip movement on physical displays, mixed-refresh load, device acceleration behavior and suspend/resume require native hardware acceptance. The nested backend and offscreen tests cannot establish those results. Dependency patches and their upstream versions are described in [vendor/README.md](vendor/README.md).

Further 2026-11-04 regressions reproduce cursor and scene damage inheriting the cooldown from an unchanged frame. They also check that repeated requests within unchanged cursor bounds stay paced and that new damage preserves flip ownership and GPU capacity limits. An occlusion case reduces visible background pixels from 960,000 to 720,000 beneath a scaled opaque window. This is a count from the damage tracker, not measured GPU time or native FPS. An offscreen Vulkan check compares culled pixels against full composition at fractional positions, multiple output scales and partial opacity. The user's remaining native acceptance case is moving windows and the cursor while Minecraft 26.2 runs shaders in a loaded world.

Verification uses formatting, strict workspace Clippy, workspace tests including GPU tests with Vulkan validation enabled, strict rustdoc, an optimized build, the standalone cursor-copy test and release visual smoke. The local patches reproduce the vendored Rust sources exactly when applied to their registry versions.

The recorded 2026-10-30 release load run uses an isolated headless Cage display on the Radeon RX 5500 XT. Each phase lasts six seconds. The CPU phase uses two bounded workers, the protocol phase completes 87,296 `wl_display.sync` requests, and the Vulkan phase runs three 1280 by 720 cube clients. The compositor stays operational and exits cleanly, with no Vulkan validation errors in the captured logs. These are bounded load checks, not exhaustive resource-lifetime stress tests.

| Nested workload | Synthetic IPC median, ms | p95, ms | Worst, ms |
| --- | ---: | ---: | ---: |
| idle | 0.106 | 0.130 | 32.478 |
| dragging | 24.425 | 24.480 | 24.543 |
| cpu | 24.383 | 24.423 | 32.448 |
| protocol flood | 24.412 | 24.476 | 24.523 |
| vulkan clients | 24.431 | 24.497 | 32.484 |

These round trips include test IPC connection handling and rendering in the nested compositor. They are not native input-dispatch or input-to-photon measurements. Rolling GPU execution medians in the captured reports are 89 to 101 microseconds; observed fence-readiness medians during active rendering are about 15.7 to 16.0 milliseconds. The timing paths measure different stages and must not be substituted for one another. No before/after performance improvement is established by this run.

Screenshots and logs are in `/tmp/floaters-latency-release-visual`; load results and logs are in `/tmp/floaters-latency-release-soak` on the test machine. The load driver is `/tmp/floaters-latency-soak.py`.
