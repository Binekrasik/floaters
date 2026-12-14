# Dual 1080p 165 Hz latency and stutter baseline

Captured on 2026-12-07 on branch `t3/compositor-latency-baseline` (base commit `6b9fdc9`) to measure dual-display 165 Hz cadence and latency before and after adaptive composition and late latching.

## Test hardware and environment

- **CPU:** AMD Ryzen 7 5800XT (8C/16T, up to 4.97 GHz)
- **GPU:** AMD Radeon RX 5500 XT (RADV NAVI14, Mesa 26.2.8, Vulkan 1.4.354)
- **Scheduling:** Event-loop CPU `nice = -10` (`RLIMIT_NICE = 38`); GPU priority fell back to `normal` (`ERROR_NOT_PERMITTED_KHR`, no `CAP_SYS_NICE`)
- **Simulated outputs:** Two 1920x1080@165 Hz headless outputs (`Headless-1` at `(0, 0)`, phase 0 us; `Headless-2` at `(1920, 0)`, phase 3030 us)
- **Build:** `cargo build --release --locked --workspace --bins --examples` (validation off for timed runs; separate 45-sample validation run passed with zero errors)

## Methodology

`scripts/baseline-165hz.py` launches `floaters --backend headless` on `/dev/dri/renderD128` using native Vulkan composition, 165 Hz scheduling, `OutputDamageTracker`, and `wp_presentation` feedback. Both outputs stay continuously active (330 full-HD frames/s total when keeping pace):

- **`Headless-1`:** Animated 1920x1080 Vulkan client (`latency-stress --mode light` in baseline/recovery; `--mode stress` during load).
- **`Headless-2`:** Animated 1920x1080 Vulkan viewport (`--mode light`) with `latency-probe` (320x240 SHM color-flip client) on top.

Simulated motion enters via an event-driven `--input-socket` on calloop. Each probe verifies the rendered GPU output color inline via a 4-byte `vkCmdCopyImageToBuffer` inside the composition command buffer. Each phase (`baseline`, `load`, `recovery`) runs 200 randomized-dwell probes (`seed=1`, mean dwell 20 ms) followed by a 5-second 1000 Hz pointer sweep across both outputs.

During `load`, `latency-stress --mode stress` drives simultaneous GPU and CPU contention:

- **Graphics queue:** 8 passes x 16 instances of a 2,048-triangle 3D mesh (262,144 triangles/submit) at 1920x1080 with depth, 5-octave 3D FBM + 3-light GGX PBR shading, plus live DMA-BUF presentation.
- **Compute queue:** 6 passes of 4,096 workgroups doing 12-tap strided gathers over a 32 MiB storage buffer.
- **CPU:** 16 threads at `nice 0` running 4x4 matrix math and 256 MiB total random L3/DRAM read-modify-write traffic.

### Reproduction

```sh
cargo build --release --locked --workspace --bins --examples
python3 -I scripts/baseline-165hz.py --composition adaptive --samples 200 --sweep-seconds 5.0 --warmup 2.5 --seed 1 --artifacts .notes/baseline-165hz/optimized-adaptive
```

### Measurement limits

- Vblank timing and mouse injection are software-simulated (`CLOCK_MONOTONIC`), excluding USB polling, DRM atomic commit overhead, hardware cursor planes, direct scanout, and panel response.
- Normal GPU priority was active because the test binary lacked `CAP_SYS_NICE`.

## Initial baseline (before adaptive composition)

All runs achieved 200/200 pixel-verified responses per phase (1,200/1,200 total) and zero Vulkan errors.

### End-to-end input-to-rendered-image latency (`Headless-2`, ms)

| Pipeline & phase | Input to client (med / p99 / worst) | Commit to GPU ready (med / p99 / worst) | GPU ready to present (med) | End-to-end (med / p95 / p99 / worst) |
| --- | ---: | ---: | ---: | ---: |
| **Compute (old default) / baseline** | 0.04 / 0.34 / 0.37 | 3.67 / 6.69 / 7.02 | 5.06 | 8.95 / 11.84 / 12.04 / 12.15 |
| **Compute (old default) / load** | 0.27 / 2.48 / 2.81 | 292.81 / 678.66 / 731.92 | 2.90 | **296.14 / 589.26 / 681.81 / 735.41** |
| **Compute (old default) / recovery** | 0.06 / 3.10 / 3.33 | 4.22 / 10.01 / 11.81 | 5.04 | 9.18 / 12.14 / 15.59 / 18.78 |
| **Graphics / baseline** | 0.05 / 0.24 / 0.30 | 3.35 / 6.44 / 6.68 | 5.45 | 8.84 / 11.76 / 12.09 / 12.16 |
| **Graphics / load** | 0.36 / 2.96 / 11.15 | 10.39 / 19.30 / 20.18 | 3.69 | **14.50 / 20.18 / 25.28 / 26.27** |
| **Graphics / recovery** | 0.05 / 0.24 / 0.30 | 3.32 / 6.31 / 6.56 | 5.53 | 9.06 / 11.86 / 12.10 / 12.17 |

### Cadence and stutter (target: 165.0 Hz, 6.06 ms interval)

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

## After adaptive composition and late latching

Captured on 2026-12-07 on the same machine, workload, and seed after adding adaptive composition, per-output submission slots, late latching, a rectangle-only `compose.comp` variant, shadow suspension under load, and `VK_EXT_memory_priority`.

### End-to-end latency (ms, med / p95 / p99 / worst)

| Pipeline | Baseline phase | Load phase | Recovery phase |
| --- | ---: | ---: | ---: |
| **Adaptive (default)** | **5.38 / 8.08 / 8.29 / 8.34** | **14.46 / 22.50 / 26.94 / 30.22** | **5.64 / 8.16 / 8.34 / 8.43** |
| Compute only | 5.89 / 8.63 / 8.86 / 9.12 | 206.90 / 326.80 / 360.52 / 369.29 | 5.92 / 8.56 / 8.67 / 8.77 |
| Graphics only | 5.29 / 8.04 / 8.27 / 8.34 | 15.26 / 22.24 / 24.15 / 30.02 | 6.62 / 12.90 / 17.33 / 19.70 |
| Earlier default (compute) | 8.95 / 11.84 / 12.04 / 12.15 | 296.14 / 589.26 / 681.81 / 735.41 | 9.18 / 12.14 / 15.59 / 18.78 |

### Cadence under load (`Headless-1` / `Headless-2`)

| Pipeline | Effective Hz (probes) | Effective Hz (sweep) | Stutters >1.5x (probes) | Fence ready med (ms) |
| --- | ---: | ---: | ---: | ---: |
| **Adaptive (default)** | **132.0 / 148.0** | **139.4 / 144.2** | 231 / 125 | 7.18 / 7.22 |
| Compute only | 13.2 / 13.2 | 12.2 / 12.0 | 593 / 591 | 145.8 / 147.8 |
| Graphics only | 129.9 / 146.1 | 141.8 / 147.0 | 247 / 141 | 7.51 / 7.48 |
| Earlier default (compute) | 7.3 / 7.3 | 15.4 / 15.4 | 439 / 439 | 122.4 / 123.0 |

### Key findings

- Late latching lowered unloaded end-to-end latency from 8.8..9.0 ms median to 5.3..5.9 ms (worst case from 12.2 ms to 8.3..9.1 ms) with zero missed refreshes.
- Under combined load, adaptive composition tracks the graphics lane instead of collapsing like compute-only composition (0.14..0.15 ms GPU time on graphics vs 0.40..0.41 ms on `compose.comp`).
- Two submissions per output per queue raised loaded cadence from 127..130 Hz to 130..148 Hz.

### Remaining bottlenecks

1. **Normal-priority graphics-queue wait.** Without `CAP_SYS_NICE`, graphics composition executes in 0.1 ms but waits 7.2..7.8 ms behind app submits, exceeding the 6.06 ms refresh.
2. **Load-onset lane switch.** A single probe taken while load ramps up can trigger one 250 ms hop to compute; requiring two consecutive probes below threshold would avoid it at +100 ms reaction time.
3. **CPU contention tail.** Under 16 busy threads, p99 CPU render time reaches 2.0..2.9 ms; real-time event-loop scheduling (`RLIMIT_RTPRIO` / RealtimeKit) is still unexplored.
4. **Native DRM verification.** Hardware cursor planes, direct scanout, and Navi 14 overlay planes require a native DRM benchmark run.
