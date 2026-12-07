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

## Results after adaptive composition and late latching

Captured on 2026-12-07 on the same machine, workload and seed after the changes the baseline motivated: adaptive composition (the default; see the README), per-output submission slots, the latch lead in `Schedule`, a rectangle-only `compose.comp` variant, shadow suspension under slow composition, and `VK_EXT_memory_priority`. Every run again achieved 200/200 pixel-verified responses per phase with no Vulkan validation errors or panics. Raw artifacts are in `.notes/baseline-165hz/optimized-{adaptive,compute,graphics}/`.

```sh
python3 -I scripts/baseline-165hz.py --composition adaptive --samples 200 --sweep-seconds 5.0 --warmup 2.5 --seed 1 --artifacts .notes/baseline-165hz/optimized-adaptive
```

### End-to-end input-to-rendered-image latency (ms, med / p95 / p99 / worst)

| Pipeline | Baseline phase | Load phase | Recovery phase |
| --- | ---: | ---: | ---: |
| **Adaptive (default)** | **5.38 / 8.08 / 8.29 / 8.34** | **14.46 / 22.50 / 26.94 / 30.22** | **5.64 / 8.16 / 8.34 / 8.43** |
| Compute only | 5.89 / 8.63 / 8.86 / 9.12 | 206.90 / 326.80 / 360.52 / 369.29 | 5.92 / 8.56 / 8.67 / 8.77 |
| Graphics only | 5.29 / 8.04 / 8.27 / 8.34 | 15.26 / 22.24 / 24.15 / 30.02 | 6.62 / 12.90 / 17.33 / 19.70 |
| Earlier default (compute) | 8.95 / 11.84 / 12.04 / 12.15 | 296.14 / 589.26 / 681.81 / 735.41 | 9.18 / 12.14 / 15.59 / 18.78 |

### Cadence under load (Headless-1 / Headless-2)

| Pipeline | Effective Hz, probes | Effective Hz, sweep | Stutters >1.5x, probes | Fence ready med (ms) |
| --- | ---: | ---: | ---: | ---: |
| **Adaptive (default)** | **132.0 / 148.0** | **139.4 / 144.2** | 231 / 125 | 7.18 / 7.22 |
| Compute only | 13.2 / 13.2 | 12.2 / 12.0 | 593 / 591 | 145.8 / 147.8 |
| Graphics only | 129.9 / 146.1 | 141.8 / 147.0 | 247 / 141 | 7.51 / 7.48 |
| Earlier default (compute) | 7.3 / 7.3 | 15.4 / 15.4 | 439 / 439 | 122.4 / 123.0 |

Unloaded, both outputs keep 165 Hz with no missed refresh in every pipeline. The adaptive renderer stays on the graphics lane, which costs 0.14 to 0.15 ms of GPU time per frame against 0.40 to 0.41 ms for `compose.comp`.

### Observations

- The latch lead cut unloaded end-to-end latency from 8.8 to 9.0 ms median to 5.3 to 5.9 ms, and the worst case from 12.2 ms to 8.3 to 9.1 ms, without missed refreshes.
- Under the combined load, adaptive composition matches graphics composition instead of collapsing like compute composition. The run logged two lane switches when the load started: a compute probe taken while the load ramped up predicted 5.4 ms against 9.9 ms on graphics, so frames went to the compute lane for 250 ms before returning.
- A graphics-only variant of the load (`--compute-groups 64 --compute-passes 1`) also starves compute composition (18.4 ms fence ready, 30.4 ms median end to end) while graphics composition waits 7.3 ms, so the adaptive renderer correctly stays on graphics there too. Compute composition wins only when the graphics queue is busy with work that leaves compute units idle; `.notes/probes/qprobe` measured 0.05 ms compute against 4.78 ms graphics for such a load on 2026-11-05.
- Two submissions per output per queue raised loaded cadence from 127 to 130 Hz to 130 to 148 Hz on the graphics path.

## Remaining targets

1. **Graphics-queue wait under saturation.** Graphics composition executes in 0.1 ms but waits 7.2 to 7.8 ms behind application submissions on the normal-priority graphics queue, which exceeds the 6.06 ms refresh and leaves 96 to 99% of loaded frames a refresh late. Without elevated GPU priority no queue avoids both this wait and compute-unit starvation on this GPU.
2. **Adaptive switching at load onset.** A probe taken while a load ramps up can predict the wrong lane for one 250 ms hold. Requiring two consecutive probe estimates below the threshold would avoid it, at the cost of reacting 100 ms later.
3. **CPU contention tail.** With 16 busy threads, p99 CPU render time stays at 2.0 to 2.9 ms and input-to-client p99 at about 3 ms. Real-time scheduling of the event loop, through RealtimeKit or `RLIMIT_RTPRIO`, is still unexplored.
4. **Hardware cursor, direct scanout and overlay planes.** The headless harness models none of them. Holding fenced commits while frames take longer than a refresh keeps cursor-only commits available, but that, scanout eligibility under these workloads and Navi 14 overlay planes need a native DRM run.

