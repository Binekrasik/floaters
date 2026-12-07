# Dual 1080p 165 Hz compositor latency and stutter baseline

Captured on 2026-12-07 on branch `t3/compositor-latency-baseline` (base commit `6b9fdc9`) as a reference before further compositor latency and pacing optimizations.

## Test hardware and environment

- **CPU**: AMD Ryzen 7 5800XT (8 cores / 16 threads, boost up to 4.97 GHz)
- **GPU**: AMD Radeon RX 5500 XT (RADV NAVI14, Mesa 26.2.8, Vulkan 1.4.354)
- **Compositor scheduling**: event-loop CPU `nice=-10` (active via `RLIMIT_NICE=38`); GPU priority fell back to `normal` (`ERROR_NOT_PERMITTED_KHR`, no `CAP_SYS_NICE`)
- **Simulated displays**: two 1920x1080 outputs at 165 Hz (`Headless-1` at `(0, 0)`, phase `0 us`; `Headless-2` at `(1920, 0)`, phase `3030 us`, staggered by half a refresh interval)
- **Build**: `cargo build --release --locked --workspace --bins --examples` (Khronos validation off for timed runs; separate 45-sample validation run passed with zero validation errors or panics)

## Methodology

`scripts/baseline-165hz.py` launches `floaters --backend headless` directly on `/dev/dri/renderD128` using Floaters' native Vulkan composition pipelines (`--composition compute` and `--composition graphics`), native 165 Hz `Schedule`, 2-slot shared Vulkan submission budget, `OutputDamageTracker`, and `wp_presentation` feedback.

Both simulated 1920x1080 outputs stay continuously active across every phase so the compositor renders 330 full-HD frames per second when keeping pace:

- **`Headless-1` (`0,0 1920x1080@165Hz`)**: an animated 1920x1080 Vulkan client (`latency-stress --mode light` in baseline and recovery; `--mode stress` in load).
- **`Headless-2` (`1920,0 1920x1080@165Hz`)**: an animated 1920x1080 Vulkan viewport (`--mode light`) with `latency-probe` (320x240 SHM color-flip client) raised on top.

Simulated mouse motion enters Floaters through an event-driven private Unix socket (`--input-socket`) registered directly on `calloop`, avoiding the 4 ms polling timer on the general IPC path. Every probe sample verifies that the actual GPU-rendered 1920x1080 output buffer changed to the probe's expected color via a 4-byte inline `vkCmdCopyImageToBuffer` inside the composition command buffer, read after the submission fence signals without an extra submit or CPU stall.

Each run covers three phases (`baseline`, `load`, `recovery`), each with 200 randomized-dwell mouse probes (`seed=1`, mean dwell 20 ms) followed by a 5-second 1000 Hz continuous pointer sweep (5,000 motion events) across both outputs.

During `load`, `latency-stress --mode stress` drives all-rounded game/3D contention simultaneously on the same GPU and CPU:

- **3D Vulkan rasterization (graphics queue, family 0)**: 8 passes x 16 instances of a 2,048-triangle 3D mesh (262,144 triangles per submission) into a 1920x1080 color + `D32_SFLOAT` depth target with a 5-octave 3D FBM + 3-light GGX PBR alpha-blended fragment shader, plus live Wayland DMA-BUF window presentation.
- **Async compute (compute-only queue, family 1)**: 6 sequential passes of 4,096 workgroups (262,144 invocations per pass) performing 12-tap strided neighbor gathers and vector math over a 32 MiB device-local storage buffer (exceeding L2 cache).
- **Multi-threaded CPU load (16 threads, nice 0)**: 4x4 matrix/physics math, 16 MiB per-thread (256 MiB total) pseudo-random L3/DRAM read-modify-write traffic, and periodic mutex/yield scheduler churn.

### Reproduction commands

```sh
cargo build --release --locked --workspace --bins --examples
python3 -I scripts/baseline-165hz.py --composition compute --samples 200 --sweep-seconds 5.0 --warmup 2.5 --seed 1 --artifacts .notes/baseline-165hz/baseline-compute
python3 -I scripts/baseline-165hz.py --composition graphics --samples 200 --sweep-seconds 5.0 --warmup 2.5 --seed 1 --artifacts .notes/baseline-165hz/baseline-graphics
```

### Measurement limits

- Vblank timing and mouse injection are simulated in software (`CLOCK_MONOTONIC`). Results exclude physical mouse polling/USB delay, DRM kernel atomic commit overhead, hardware cursor planes, direct scanout, and panel scanout/pixel response.
- Normal GPU priority was active because the test binary had no `CAP_SYS_NICE`. High GPU priority may alter queue preemption under load and should be measured separately on a native or capability-enabled run.

## Baseline results

Both runs achieved 200/200 pixel-verified responses in every phase (1,200/1,200 total), zero Vulkan errors, and continuous forward progress on all load queues:

- `baseline-compute` load deltas: 22,393 raster submits, 5,510 compute submits, 532 window frames, 1,309,730 CPU ops; median host CPU 100.0%, GPU 99%.
- `baseline-graphics` load deltas: 3,354 raster submits, 4,166 compute submits, 1,566 window frames, 222,565 CPU ops; median host CPU 100.0%, GPU 97%.

### End-to-end input-to-rendered-image latency (`Headless-2` probe, ms)

| Pipeline & phase | Input to client (med / p99 / worst) | Commit to GPU ready (med / p99 / worst) | GPU ready to present (med) | End-to-end (med / p95 / p99 / worst) |
| --- | ---: | ---: | ---: | ---: |
| **Compute (default) / baseline** | 0.04 / 0.34 / 0.37 | 3.67 / 6.69 / 7.02 | 5.06 | 8.95 / 11.84 / 12.04 / 12.15 |
| **Compute (default) / load** | 0.27 / 2.48 / 2.81 | 292.81 / 678.66 / 731.92 | 2.90 | **296.14 / 589.26 / 681.81 / 735.41** |
| **Compute (default) / recovery** | 0.06 / 3.10 / 3.33 | 4.22 / 10.01 / 11.81 | 5.04 | 9.18 / 12.14 / 15.59 / 18.78 |
| **Graphics / baseline** | 0.05 / 0.24 / 0.30 | 3.35 / 6.44 / 6.68 | 5.45 | 8.84 / 11.76 / 12.09 / 12.16 |
| **Graphics / load** | 0.36 / 2.96 / 11.15 | 10.39 / 19.30 / 20.18 | 3.69 | **14.50 / 20.18 / 25.28 / 26.27** |
| **Graphics / recovery** | 0.05 / 0.24 / 0.30 | 3.32 / 6.31 / 6.56 | 5.53 | 9.06 / 11.86 / 12.10 / 12.17 |

### Dual-screen 165 Hz cadence and stutter (target: 165.0 Hz, 6.06 ms interval)

| Pipeline, window & output | Effective Hz | Missed % | Frame dt med / p95 / p99 / worst (ms) | Stutters >1.5x / >2.5x / >5x | Max drop streak | CPU render med / p99 (ms) | GPU exec med / p95 / worst (ms) | Fence ready med / p95 / worst (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Compute / baseline / H1** | 164.9 | 0.0% | 6.06 / 6.06 / 6.06 / 6.06 | 0 / 0 / 0 | 0 | 0.26 / 0.41 | 0.41 / 0.42 / 0.42 | 0.76 / 0.88 / 1.06 |
| **Compute / baseline / H2** | 165.1 | 0.0% | 6.06 / 6.06 / 6.06 / 6.06 | 0 / 0 / 0 | 0 | 0.31 / 0.55 | 0.42 / 0.46 / 0.46 | 0.81 / 0.97 / 1.19 |
| **Compute / load / H1** | **7.3** | 100.0% | 121.21 / 315.15 / 363.64 / 436.36 | 439 / 399 / 323 | 71 | 1.05 / 3.75 | 59.77 / 163.65 / 226.31 | 122.36 / 317.50 / 435.18 |
| **Compute / load / H2** | **7.3** | 100.0% | 121.21 / 315.15 / 363.64 / 418.18 | 439 / 387 / 324 | 68 | 1.41 / 4.06 | 70.00 / 161.06 / 234.31 | 123.00 / 317.30 / 418.48 |
| **Compute / load sweep / H1** | **15.4** | 100.0% | 30.30 / 278.79 / 296.97 / 296.97 | 71 / 56 / 32 | 48 | 0.99 / 3.72 | 10.53 / 147.06 / 174.95 | 29.67 / 279.06 / 295.49 |
| **Compute / load sweep / H2** | **15.4** | 100.0% | 30.30 / 254.54 / 321.21 / 321.21 | 69 / 65 / 36 | 52 | 1.03 / 3.75 | 17.50 / 141.81 / 174.78 | 31.33 / 258.81 / 321.97 |
| **Graphics / baseline / H1** | 164.9 | 0.0% | 6.06 / 6.06 / 6.06 / 6.06 | 0 / 0 / 0 | 0 | 0.15 / 0.25 | 0.14 / 0.15 / 0.15 | 0.42 / 0.46 / 3.46 |
| **Graphics / baseline / H2** | 165.1 | 0.0% | 6.06 / 6.06 / 6.06 / 6.06 | 0 / 0 / 0 | 0 | 0.20 / 0.45 | 0.15 / 0.19 / 0.20 | 0.47 / 0.62 / 3.79 |
| **Graphics / load / H1** | **127.0** | 98.5% | 6.06 / 12.12 / 12.12 / 18.18 | 275 / 4 / 0 | 2 | 0.31 / 1.77 | 0.10 / 0.11 / 0.13 | 7.47 / 10.64 / 14.87 |
| **Graphics / load / H2** | **130.2** | 98.5% | 6.06 / 12.12 / 12.12 / 18.18 | 250 / 6 / 0 | 2 | 0.40 / 3.12 | 0.11 / 0.14 / 0.16 | 7.43 / 10.75 / 16.33 |
| **Graphics / load sweep / H1** | **127.8** | 100.0% | 6.06 / 12.12 / 12.12 / 18.18 | 184 / 1 / 0 | 2 | 0.29 / 1.87 | 0.10 / 0.11 / 0.13 | 7.69 / 10.30 / 13.99 |
| **Graphics / load sweep / H2** | **128.6** | 99.7% | 6.06 / 12.12 / 12.12 / 12.12 | 180 / 0 / 0 | 1 | 0.34 / 2.61 | 0.11 / 0.12 / 0.16 | 7.76 / 10.43 / 12.40 |

During the 1000 Hz continuous pointer sweeps:

- Unloaded cursor interval is locked at **6.06 ms** median / p95 on both screens in both pipelines.
- Under load, `compute` cursor intervals degrade to **30.30 ms** median / **48.48 to 90.91 ms** p95 (worst **96.97 ms**; gaps >= 100 ms are excluded as pointer stops by `latency.rs`).
- Under load, `graphics` cursor intervals stay at **6.06 ms** median and **12.12 ms** p95 / worst.

## Ranked optimization targets exposed by this baseline

1. **Async compute composition collapse under concurrent compute load (`compute`: 7.3 Hz, 296 ms median / 735 ms worst).** When an application submits heavy async compute work to queue family 1 alongside rasterization, Floaters' `compose.comp` shares that normal-priority compute ring and CU/VRAM bandwidth. Its GPU timestamp duration jumps from 0.42 ms to 60 to 70 ms median (234 ms worst), and fence readiness hits 123 ms median / 435 ms worst. By contrast, `graphics` composition stays at 0.10 to 0.11 ms GPU execution under the exact same workload. Adaptive queue selection, elevated GPU priority (`CAP_SYS_NICE`), or lowering `compose.comp` bandwidth/wavefront footprint is the single largest lever.
2. **Graphics-ring queueing under saturation (`graphics`: 127 to 130 Hz, 14.5 ms median / 26.3 ms worst).** Even when GPU execution is only 0.11 ms, `ready_ms` averages 7.4 to 7.8 ms (p95 10.7 ms, worst 16.3 ms) waiting behind application draws in the normal-priority graphics ring. That exceeds the 6.06 ms refresh budget and forces continuous 12.12 ms double-frame stutters.
3. **Eager post-vblank rendering adds ~5.1 to 5.5 ms of unloaded input latency.** In unloaded baseline, both pipelines lock at 165.0 Hz, yet `end_to_end_ms` is 8.84 to 8.95 ms median (12.15 ms worst) because continuous client damage consumes the next refresh slot immediately after vblank (`gpu_ready_to_present_ms` is a constant 5.06 to 5.53 ms). Any mouse input arriving after that eager commit waits for the following refresh. Dynamic render pacing (late-latching when GPU completion is consistently fast) could cut unloaded input delay by up to ~4 ms without sacrificing contention headroom if it backs off on slow frames.
4. **CPU contention tail under 100% 16-thread saturation.** With `nice=-10` on the compositor thread, median CPU render time stays under 1.4 ms, but p99 CPU render time reaches 3.1 to 4.1 ms, vblank wakeup jitter hits 3.3 to 4.6 ms, and `input_to_client_ms` hits 2.8 to 11.2 ms worst. Reducing per-frame CPU allocation and tile-binning cost (notice `compute` CPU `render_ms` is 1.6x `graphics` even unloaded: 0.31 ms vs 0.20 ms) and evaluating realtime scheduling (`SCHED_FIFO` / `SCHED_RR`) for the compositor loop are clear targets.
5. **Unloaded `compose.comp` shader cost.** Unloaded GPU execution on RX 5500 XT is 0.41 to 0.42 ms for `compose.comp` vs 0.14 to 0.15 ms for `graphics` (nearly 3x slower on GPU, 16% vs 12% GPU busy for dual 1080p@165Hz).
