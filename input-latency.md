# Input and cursor latency

Floaters separates input dispatch, desktop composition, and KMS presentation so high-rate pointer motion and background GPU work interfere with each other as little as possible. Physical input-to-photon latency has not yet been measured with an external sensor; see [docs/latency-testing.md](docs/latency-testing.md) and [docs/baseline-165hz.md](docs/baseline-165hz.md) for synthetic measurements.

## Event-loop and presentation pipeline

```mermaid
flowchart TD
    A[evdev and libinput] --> B[Bounded input batch]
    B --> C[Focus and window actions]
    C --> D[Client events and socket flush]
    C --> E[Cursor updates on intersecting outputs]
    E --> F[Keep latest position during pending flip]
    F --> L[Available KMS flip slot]
    L --> G[Idle output: submit cursor immediately]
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

- **Libinput batches.** Ready input is sampled before client work and again before each output scene, capped at 256 events per batch while preserving motion, button, scroll, and key order. Client sockets flush at the end of each batch.
- **Wayland client dispatch.** The vendored `wayland-backend` adds `dispatch_all_clients_bounded`: at most 256 requests or 1 ms per turn, rotating clients after 64 requests and retaining buffered clients for the next turn.
- **Relative pointer and constraints.** `zwp_relative_pointer_manager_v1` forwards accelerated and unaccelerated deltas with microsecond timestamps during input dispatch without waiting for a frame. `zwp_pointer_constraints_v1` supports lock and confinement (and translates through Xwayland).
- **Nonblocking commits.** Client acquire fences and implicit DMA-BUF readiness wait on calloop event sources; a slow client keeps its previous committed buffer visible without stalling input or other windows.

### Presentation scheduling and late latching

- **One flip per CRTC.** Each native output owns at most one prepared desktop and one outstanding KMS flip. Two submission slots per output per queue prevent one stalled monitor from starving another.
- **Late latching.** On continuously active outputs, a desktop frame starts shortly before the next refresh rather than right after the previous flip. The lead is the slowest of the last 16 frame costs (CPU render plus GPU completion) times 1.25 plus 1.5 ms, growing after missed refreshes.
- **Overlapping preparation.** Three consecutive render waits longer than half a refresh interval allow one overlapping preparation while a flip is pending; fast completions restore shallow admission.
- **Fenced KMS commits.** A prepared desktop enters KMS as soon as its GPU fence signals. If the driver supports `IN_FENCE_FD` and the fence is still unsignaled 1.5 ms before the target refresh (or a quarter interval above 166 Hz), Floaters submits with the fence so the kernel flips on the first refresh after GPU completion. While 3 consecutive frames take longer than a refresh interval, desktops wait in userspace so a pending flip does not block cursor-only commits.
- **Pacing and tearing.** Supports `fifo-v1`, `commit-timing-v1`, and `wp_tearing_control_v1` (async page flips when the client requests tearing and the driver accepts `DRM_MODE_PAGE_FLIP_ASYNC`, falling back to vsync otherwise). Idle outputs have no recurring repaint timer.

## Hardware cursor fast path

Named cursor themes decode at startup into persistent ARGB memory images with cached Vulkan textures.

- `DrmCompositor::queue_cursor_position` (in the local Smithay patch) moves an already-assigned hardware cursor plane, or swaps in a cached cursor buffer when the shape changes and fits the plane, using a nonblocking atomic commit without rebuilding the desktop scene.
- Cursor-only commits stay available while a desktop frame waits on its GPU fence in userspace.
- On idle outputs, cursor motion submits immediately. For 2 refresh intervals after a desktop presentation, cursor-only commits wait until 2.75 ms before the next refresh (capped at half an interval) so client damage can claim the flip slot first.
- A rejected cursor-plane commit disables hardware cursor assignment on that output and falls back to Vulkan composition in the same turn.

## Adaptive Vulkan composition and priority

Native and headless outputs open both a compute-only queue and a graphics queue:

- **Adaptive lane selection (default).** Every 100 ms while frames are drawn, the inactive queue runs a 4096-invocation probe dispatch to estimate frame time on that lane. The estimate is compared with the mean GPU completion time of the frames since the previous probe; both are measured on the GPU clock. A probe favors the other queue when its estimate is under half the active one and at least 1 ms lower. Floaters switches lanes once recent probes clear that bar by 10 ms in total, which takes two probes (about 200 ms) when the active queue is starved and longer when less is at stake. Each switch doubles the total the next one needs, up to 640 ms, and the increase halves every 30 s, so a load under which neither queue is clearly better does not make composition alternate. Switches are logged as `adaptive composition switched lanes`. Pass `--composition compute` or `--composition graphics` to pin a lane.
- **Tiled compute shader.** `compose.comp` bins clears and quads into 16x16 pixel tiles, starting each tile from its last opaque overwrite and reading the destination only under translucent sources.
- **Memory and queue priority.** Compositor images request high memory priority via `VK_EXT_memory_priority`. Both native and nested backends request system-wide `HIGH` GPU priority via `VK_KHR_global_priority` / `VK_EXT_global_priority` (requiring `CAP_SYS_NICE` on RADV; see [README.md](README.md#on-a-local-virtual-terminal)).
- **CPU priority.** After starting workers and the shell, the compositor event-loop thread requests `nice -10` (apps keep normal priority).
- **Direct scanout.** Eligible fullscreen client buffers scan out directly on the primary plane without composition. Per-surface DMA-BUF v4 feedback advertises scanout-preferred formats and modifiers.

## Diagnostics and trace flags

| Flag | Output |
| --- | --- |
| `--latency-trace` | Logs median, p95, p99, and worst timings from a 256-sample rolling window every 5 seconds of activity, plus cursor-path and missed-refresh counters |
| `--frame-trace` | Logs one line per completed native or headless flip (`kind`, `render_us`, `ready_us`, `commit_us`, `flip_us`, `target_us`, `gpu_us`, `missed`, `fenced`, `overlap`, `scanout`) |
| `--perf-overlay` | Draws a 216x112 FPS, 100-frame bar graph, compositor cost, active queue, and GPU-busy overlay in the primary output's top-left corner (DRM and headless) |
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
cargo build --release --locked --workspace --bins --examples
./target/release/floaters --backend drm --max-refresh-rate --latency-trace --frame-trace \
  --pointer-accel flat --pointer-speed 0
```

Separate idle desktop, window dragging, CPU load, GPU load, and mixed-refresh runs. See [docs/testing.md](docs/testing.md) for unit and GPU regression tests covering scheduling, occlusion, and Vulkan composition.
