# Input and cursor latency

Floaters separates input dispatch, desktop composition, and KMS presentation so high-rate pointer motion and background GPU work interfere with each other as little as possible. Physical input-to-photon latency has not yet been measured with an external sensor; see [latency.md](../testing/latency.md) and [baseline-165hz.md](../testing/baseline-165hz.md) for synthetic measurements.

## Event-loop and presentation pipeline

```mermaid
flowchart TD
    A[evdev and libinput] --> B[Bounded input batch]
    B --> C[Focus and window actions]
    C --> D[Client events and socket flush]
    C --> E[Cursor updates on intersecting outputs]
    E --> F[Keep latest position until the commit point]
    F --> L[Commit point 1.5 ms before the refresh]
    L --> G[No finished desktop frame]
    G --> H[Cursor-only atomic commit]
    C --> I[Desktop damage, image change, or fallback]
    I --> J[Scene build and Vulkan composition]
    K[Client damage] --> I
    H --> M[KMS completion]
    J --> N[Async GPU fence readiness]
    N --> L
    L --> M
```

### Bounded input and client dispatch

- **Libinput batches.** Ready input is sampled when the event loop wakes, after client requests, before each output scene, before each KMS commit and before captures, capped at 256 events per batch while preserving motion, button, scroll, and key order. The sockets of the clients that got the events flush at the end of each batch, before the pointer image is updated or anything is drawn. A window drag is sampled once per frame instead, as no client waits for it.
- **One hit test per event.** A motion looks up what is under the pointer once and uses that for the client, the constraint, the pointer image and caption hover. A locked pointer needs no lookup until something is redrawn or an overlay, focus or window operation changes. A click only sends a motion first when its window moved under the resting pointer.
- **Wayland client dispatch.** The vendored `wayland-backend` adds `dispatch_all_clients_bounded`: at most 256 requests or 0.3 ms per turn, rotating clients after 64 requests and retaining buffered clients for the next turn.
- **Relative pointer and constraints.** `zwp_relative_pointer_manager_v1` forwards accelerated and unaccelerated deltas with microsecond timestamps during input dispatch without waiting for a frame. `zwp_pointer_constraints_v1` supports lock and confinement (and translates through Xwayland).
- **Nonblocking commits.** Client acquire fences and implicit DMA-BUF fences wait on calloop event sources; a slow client keeps its previous committed buffer visible without stalling input or other windows. When the commit arrives, one poll of the DMA-BUF tells whether the client's rendering is already done. If not, its implicit fences are exported as a sync file at that moment. Waiting on the DMA-BUF itself would also wait for the compositor's own overlapping frames, as amdgpu records each submission as a writer of every shared buffer the process has mapped. While a flip is pending and the GPU keeps up, unsignaled acquire points are only looked at again after the flip, which saves an event source per frame.

### Presentation scheduling and late latching

- **One flip per CRTC.** Each native output owns at most one prepared desktop and one outstanding KMS flip. Two submission slots per output per queue prevent one stalled monitor from starving another.
- **One commit point per refresh.** Every commit that shows the hardware cursor goes to KMS 1.5 ms before the next refresh (1.25 ms in real time on displays at 100 Hz and above, and at most a quarter interval above 166 Hz), whether it carries a desktop frame or only the cursor. The pointer position is sampled at that moment, so each refresh shows a position of the same age and the motion stays even. A finished frame waits for that point, since going earlier would not show it sooner. Scheduled commits that miss their refresh—including cursor commits whose motion arrived before the commit point and woke late—move the point earlier (up to 1 ms per miss and half an interval in all), and it eases back after 60 flips on time. Non-fenced commits sent past the commit point because damage or cursor motion arrived late don't move the commit point; if one misses, later damage or cursor motion arriving closer to a refresh waits for the next refresh's latch or commit point instead of locking out fresher updates for a whole refresh. The event loop also serves due commits between outputs and before it reads client requests.
- **Staged deadline wakeups.** On an idle desktop, sleeping straight to a commit or latch deadline for more than a millisecond lets the CPU package enter deep sleep states (C3/PC6), whose exit latency can delay the wakeup by 0.7–1.7 ms and push commits past the display deadline. When a deadline is more than 2.5 ms away, the event loop sleeps until 2.5 ms before it and then steps in at most 0.2 ms increments so the final wakeup lands within ~0.1 ms of the deadline without spinning. Outputs with no pending deadline sleep indefinitely with no extra wakeups.
- **Windows first, then the cursor.** When a desktop frame isn't finished at the commit point, it goes to KMS with its render fence (`IN_FENCE_FD`), and the kernel flips on the first refresh after the GPU is done. That keeps a client that renders at the refresh rate on every refresh, and costs the cursor a refresh when the frame is late. The cursor goes alone, and the frame stays in userspace, in two cases where waiting gains the windows nothing: the GPU isn't behind and even the fastest of the last 16 frames would miss this refresh, or 3 consecutive frames took longer than two refreshes. In the second case a frame goes as soon as it is finished.
- **Overlapping frames.** Frames overlap once 3 of the last 16 render waits are longer than half a refresh interval and the slowest recent frame cost leaves less than the latch margin of a refresh. The next desktop frame then starts while the flip of the one before it is still pending, late-latched for the refresh after that pending flip rather than starting two full refreshes ahead. Frames that fit between two refreshes never overlap, however busy the GPU is. Each overlapping frame has up to two intervals when needed. If the slowest recent frame needs more than one interval, the commit point moves earlier by the difference, so the next frame can start in time. The cursor position on screen is older by the same amount, but evenly so.
- **Late latching.** On continuously active outputs, a desktop frame starts shortly before the next refresh rather than right after the previous flip. The lead is the slowest of the last 16 frame costs (CPU render, GPU completion and KMS commit) plus a quarter on top (capped at 1 ms) and the commit lead or latch margin, growing (by at most 2 ms per miss) after frames that weren't finished in time. Once slow frames are past it shrinks by 1/64 of a refresh per frame, because a sudden change shows as a jump of a dragged window, and by 1/512 while frames overlap: the wait then follows the phase between a busy client's frames and the refresh, so the slowest ones return after a while. Entering direct scanout or switching composition lanes clears the previous path's GPU cost history and latch penalty so latching adapts immediately. GPU completion comes from timestamps on the GPU clock, so a frame that finished while the event loop slept isn't counted as slow.
- **Direct frames never overlap.** An early start only helps frames that take the GPU long, and scanning out a client buffer takes it no time. While an output shows a client buffer directly, a frame waits for the pending flip however late it is, and then shows the newest content.
- **No plane tests while a flip is pending.** Finding out whether planes can show an element takes a KMS test commit. It changes nothing on screen, but amdgpu first waits for the pending flips of every output when the test changes what a plane shows, which stops the event loop and input for up to a refresh. A frame that starts during a flip is composited instead, unless the planes keep what they show, and the test waits for a frame that starts while no flip is pending. After 250 ms of waiting, only the flip of the output itself counts. An output that already scans a buffer out makes its tests at once, because switching to composition would wait the same way. This is a flag of the local Smithay patch (`FrameFlags::POSTPONE_PLANE_TESTS`) and a policy in `scene/plane_tests.rs`.
- **Overlay planes only where they cost nothing.** The commit that puts a window on an overlay plane or takes it off again waits the same way as a test, however it was tested. Which windows qualify changes constantly while windows open, move or get covered. On a 165 Hz display beside a 72 Hz one, such commits held the event loop, and the cursor with it, for up to 13 ms, and with variable refresh the picture then stayed for 20.8 ms. Windows therefore only use overlay planes on an output that is the only lit one and has a fixed refresh. Everywhere else they are composited, which took that GPU about 0.3 ms more per frame. Fullscreen windows still scan out directly, and the cursor keeps its plane. Entering or leaving direct scanout beside another output can still wait once.
- **Waits for other outputs aren't a frame's cost.** When a KMS commit sleeps in the kernel for 1 ms or more, only its CPU time counts for the latch lead, and no output's lead grows from the refreshes missed meanwhile.
- **Variable refresh.** The display refreshes when a flip arrives, so commit points exist only up to the shortest refresh interval after the latest flip. Later commits go to KMS at once.
- **Pacing and tearing.** Supports `fifo-v1`, `commit-timing-v1`, and `wp_tearing_control_v1` (async page flips when the client requests tearing and the driver accepts `DRM_MODE_PAGE_FLIP_ASYNC`, falling back to vsync otherwise). Idle outputs have no recurring repaint timer.

## Hardware cursor fast path

Named cursor themes decode at startup into persistent ARGB memory images with cached Vulkan textures.

- `DrmCompositor::queue_cursor_position` (in the local Smithay patch) moves an already-assigned hardware cursor plane, or swaps in a cached cursor buffer when the shape changes and fits the plane, using a nonblocking atomic commit without rebuilding the desktop scene.
- Cursor-only commits stay available while a desktop frame waits on its GPU fence in userspace.
- An output that hasn't presented for a second has no known refresh phase, so its first cursor motion is submitted immediately.
- Rotated outputs use the cursor plane too: the cursor image is rotated as it is copied into the plane's buffer. Scaled outputs draw the cursor with the scene.
- The legacy cursor ioctl isn't used. On amdgpu it blocks while a pending flip includes the cursor plane, and with variable refresh it doesn't trigger a refresh.
- A rejected cursor-plane commit disables hardware cursor assignment on that output and falls back to Vulkan composition in the same turn.

## Adaptive Vulkan composition and priority

Native and headless outputs open both a compute-only queue and a graphics queue:

- **Adaptive lane selection (default).** Every 100 ms while frames are drawn, the inactive queue runs a probe dispatch with one invocation per pixel of a recent frame (at most about one 1080p frame) to estimate the frame time on that lane. The estimate is compared with the midpoint of the active lane's mean and peak GPU completion time since the previous probe; both are measured on the GPU clock. Graphics is preferred while it stays within half a refresh of the fastest output (capped at 4 ms). Past that, as next to a graphics-bound game that fills the graphics queue, a probe favors compute if its estimate is at least 1.25 times faster. On compute, a probe favors graphics when it is back within budget, or when it is 1.25 times faster and at least 1 ms lower. Floaters switches lanes once recent probes clear the bar by 10 ms in total, which takes two probes (about 200 ms) when the active queue is starved and longer when less is at stake. Each switch doubles the total the next one needs, up to 1.6 s, and the increase halves every 30 s, so a load under which neither queue is clearly better does not make composition alternate. Switches are logged as `adaptive composition switched lanes`. Pass `--composition compute` or `--composition graphics` to pin a lane.
- **Tiled compute shader.** `compose.comp` bins clears and quads into 16x16 pixel tiles, starting each tile from its last opaque overwrite and reading the destination only under translucent sources.
- **Memory and queue priority.** Compositor images request high memory priority via `VK_EXT_memory_priority`. Both native and nested backends request system-wide `HIGH` GPU priority via `VK_KHR_global_priority` / `VK_EXT_global_priority` (requiring `CAP_SYS_NICE` on RADV; see [README.md](../../README.md#on-a-local-virtual-terminal)).
- **CPU priority.** The compositor event-loop thread requests `nice -18`, or `-10` if that is refused, and a 0.1 ms time slice through `sched_setattr` (Linux 6.12 and later). The nice level counts only against threads of the same cgroup, while the short slice makes the kernel run the waking event loop ahead of busy applications in any cgroup. Threads and processes it starts keep the ordinary schedule. Xwayland's main thread gets a 0.15 ms slice, which needs no permission.
- **Real-time scheduling.** The schedule above still lets a busy CPU delay the event loop by up to a scheduler tick, about 1 ms. That is more than a commit has to spare 1.5 ms before the refresh, so a game that uses every CPU thread lost whole refreshes. The event loop therefore runs with `SCHED_RR` at priority 2, taken directly or through rtkit, and keeps the schedule above when both are refused. `--no-realtime` turns it off.
- **Real-time guard.** rtkit only serves processes with a limit on uninterrupted real-time CPU time, 0.2 s by default, and the kernel kills a process that exceeds it, which amdgpu [has done in modesets](https://gitlab.freedesktop.org/drm/amd/-/issues/2861). A signal handler can't prevent that, as no signal reaches a thread inside a long system call. A second thread at priority 3 therefore watches the event loop's CPU clock. When the loop computes for most of a quarter of the limit without sleeping in between, the guard returns it to ordinary scheduling, also in the middle of a system call, and back to real time after at least 10 s once it is calm again. The guard sleeps while the event loop does. Programs that Floaters starts afterwards inherit the limit, which only counts for their own real-time threads. Sleeping, however briefly, starts the kernel's count again. A loop that is busy with an 8000 Hz mouse but sleeps between its events therefore stays in real time.
- **Direct scanout.** Eligible fullscreen client buffers scan out directly on the primary plane without composition. Per-surface DMA-BUF v4 feedback advertises scanout-preferred formats and modifiers. Smithay considers only buffers marked with the render node its framebuffer exporter was given, so the native backend marks each client DMA-BUF it imports. Without a match every buffer is composited and logged as `not_attempted`.
- **Short path for fullscreen clients.** An opaque fullscreen window that covers its output hides everything behind it, so covered windows and layers add no scene elements and get no frame callbacks. Its frames don't redraw a neighbouring output, as a fullscreen window has no shadow there. The KMS commit goes out before frame callbacks and FIFO barriers are answered, and on an output that is already scanned out directly the hover lookup waits until after the commit too. Input events are flushed to clients right after dispatch, before any other work of the turn. [baseline-fullscreen.md](../testing/baseline-fullscreen.md#simulated-165-hz-output) has the resulting times.

## Diagnostics and trace flags

| Flag | Output |
| --- | --- |
| `--latency-trace` | Logs median, p95, p99 (of the latest 256 samples) and worst timings of the last 5 seconds of activity, plus cursor-path and missed-refresh counters |
| `--frame-trace` | Logs one line per completed native or headless flip (`kind`, `render_us`, `ready_us`, `commit_us`, `commit_cpu_us`, `flip_us`, `target_us`, `gpu_us`, `missed`, `fenced`, `overlap`, `scanout`, `overlays`, `cursor_x`, `cursor_y`). `ready_us` comes from the GPU clock. `commit_cpu_us` is how long the KMS call took; above 1000 the kernel made it wait |
| `--perf-overlay` | Draws a 216x112 FPS, 100-frame bar graph, compositor cost, active queue, and GPU-busy overlay in the primary output's top-left corner (DRM and headless) |
| `--no-realtime` | Keeps the event loop out of real-time scheduling (DRM and headless) |
| `--pointer-accel flat\|adaptive` | Overrides native libinput acceleration profile (including on hotplug) |
| `--pointer-speed -1..1` | Overrides native libinput pointer speed |

Direct scanout status transitions (`direct`, `occluded`, `no_client_buffer`, `format_unsupported`, `test_failed`, `not_attempted`, `no_candidate`) also log at `info` level without trace flags. For cursor-plane rejection traces:

```sh
RUST_LOG=info,smithay::backend::drm::compositor=trace \
  ./target/release/floaters --max-refresh-rate --latency-trace
```

These counters measure software scheduling and GPU timestamps, not physical input-to-photon latency.

## Comparison guidelines

Use a release build and match mouse DPI, acceleration profile, speed, output mode, and workload across desktops:

```sh
cargo build --release --locked --workspace --bins
./target/release/floaters --backend drm --max-refresh-rate --latency-trace --frame-trace \
  --pointer-accel flat --pointer-speed 0
```

Without a display, [cursor_cadence.py](../testing/README.md#latency-and-benchmark-scripts) compares how evenly builds show the cursor on a headless output with a simulated cursor plane, and [steady_frames.py](../testing/README.md#latency-and-benchmark-scripts) how evenly they show a game that draws faster than the display.

Separate idle desktop, window dragging, CPU load, GPU load, and mixed-refresh runs. See [testing](../testing/README.md) for unit and GPU regression tests covering scheduling, occlusion, and Vulkan composition.
