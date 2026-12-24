# Fullscreen input latency baseline on native DRM

Captured on 2026-12-24 with `tests/bench/fullscreen_latency.py`: the time from an injected mouse movement to the page flip that shows a fullscreen client's answer, with direct scanout and composited. [latency.md](latency.md#fullscreen-client-on-native-drm) describes the method.

## Test hardware and environment

- **Machine:** Lenovo Yoga 7 2-in-1 14AHP9, AMD Ryzen 7 8840HS
- **GPU:** AMD Radeon 780M (RADV PHOENIX, Mesa 26.3.2), Linux 7.3.9
- **Output:** built-in eDP panel, 1920x1200 at 60 Hz (16.67 ms), scale 1.2, fixed refresh
- **Compositor:** `floaters --backend drm --max-refresh-rate --shell --frame-trace`, `dist` profile, as the user's normal session. Based on `026cf63` plus the fix that lets client buffers reach display planes, without which nothing is scanned out directly.
- **Client:** `latency-fullscreen`, XRGB8888 DMA-BUFs at the native mode (modifier `0x0200000010401b04`)
- **Load:** `latency-load graphics 32 4096 --no-window`, which kept the GPU 97 to 99% busy

## Reproduction

```sh
cargo build --release --locked --workspace --bins
python3 -I tests/bench/fullscreen_latency.py
```

These are the defaults: 200 movements per phase, seed 1.

## Results

All 800 samples were answered on the expected path, with hardware timestamps, and matched to a traced compositor frame.

### End to end (ms)

| Path | GPU | Median | p95 | p99 | Worst | Worst after the first sample | Missed their target refresh |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Direct scanout** | idle | **9.85** | 17.25 | 17.85 | 37.17 | 17.9 | 10 / 200 |
| Composited | idle | 11.88 | 19.26 | 21.37 | 48.74 | 21.9 | 30 / 200 |
| **Direct scanout** | loaded | **9.27** | 17.13 | 18.11 | 48.62 | 18.6 | 9 / 200 |
| Composited | loaded | 16.54 | 27.42 | 40.40 | 70.58 | 40.8 | 75 / 200 |

### Median of each stage (ms)

| Stage | Direct, idle | Composited, idle | Direct, loaded | Composited, loaded |
| --- | ---: | ---: | ---: | ---: |
| Input to client | 0.37 | 0.37 | 0.19 | 0.36 |
| Client to commit | 0.00 | 0.00 | 0.00 | 0.00 |
| Commit to scene | 0.24 | 0.24 | 0.17 | 0.44 |
| Scene to rendered | 0.13 | 0.73 | 0.07 | 1.13 |
| Rendered to KMS | 0.04 | 0.06 | 0.04 | 0.14 |
| KMS to flip | 8.44 | 10.61 | 8.85 | 14.22 |

Composition took 0.77 ms of GPU time idle and 3.28 ms loaded (medians). Direct scanout uses none.

## Findings

- With direct scanout, Floaters and the client account for under 1 ms of the median. The rest is the wait for the next refresh, which averages half an interval (8.33 ms) for movements at random times.
- Composition adds 2.0 ms to the median on an idle GPU and 7.3 ms on a busy one, where its p99 also exceeds two refreshes.
- GPU load doesn't slow direct scanout down. The client's buffers are filled in advance, so a real game still waits for its own rendering.
- The first sample of every phase is the slowest, 27 to 54 ms above its phase's median. It follows the two-second warm-up, when the window doesn't change. In three phases the time passes between the KMS commit and the flip, and in the loaded composited phase before the compositor builds the scene. The cause is unknown; for the flips, a display leaving a power-saving state is one candidate.

## Limits

- Times start at the uinput write and end at the flip's hardware timestamp. USB polling, panel scanout and pixel response come on top.
- One run on one machine. The power profile wasn't recorded.
- Don't compare these with [baseline-165hz.md](baseline-165hz.md), which simulates two 165 Hz outputs and always composites.
