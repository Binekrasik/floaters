# Synthetic latency testing

`scripts/latency-test.py` measures mouse motion from injection until either observed output pixels change (headless nested mode) or native `wp_presentation` hardware feedback arrives (native mode). Each run executes `baseline`, `load`, and `recovery` phases and records every attempt, including missing responses, discarded presentations, and invalid timestamps.

The probe client flips its whole window between two immutable SHM colors whenever the pointer crosses its midpoint. This measures input delivery, client response, compositor scheduling, and presentation; it does not measure a game's own frame time, continuous high-rate motion, or hardware cursor latency.

## Headless background mode (default)

```sh
cargo build --release --locked --workspace --bins --examples
python3 -I scripts/latency-test.py --load graphics
python3 -I scripts/latency-test.py --load compute
python3 -I scripts/latency-test.py --load both
```

Headless mode runs Floaters inside an isolated headless `cage` session (Vulkan renderer) with a private runtime directory and private D-Bus bus. It does not switch VTs or inject events into your active desktop, though sharing the host GPU render node means background desktop activity can affect timings.

### How it measures

- Motion enters Floaters through the nested `--test-input` IPC socket. Start time is recorded immediately before sending.
- A persistent screencopy client watches one pixel of the probe on Cage's output. It captures on demand until the expected color appears (`--capture continuous` keeps capturing between trials for observer-overhead comparisons).
- End time is `CLOCK_MONOTONIC` immediately after reading the matching pixel. IPC replies and Wayland frame callbacks are never counted as completion.
- **Measurement limits.** Headless end-to-end times are an upper bound covering nested Floaters WSI presentation, Cage rendering, and screencopy readback. They do not exercise native compute composition, hardware cursor planes, or KMS, and must not be cited as native input-to-photon latency.

### Useful options

```sh
# Heavier workload and more samples per phase
python3 -I scripts/latency-test.py --load both --layers 64 --size 4096 --samples 300

# Functional check with Vulkan validation layers (affects timings)
python3 -I scripts/latency-test.py --load compute --samples 12 --validation

# Custom Wayland application as the workload (no shell evaluation)
python3 -I scripts/latency-test.py --load-command 'my-app --arg'
```

## Vulkan workload modes

`target/release/examples/latency-load [graphics|compute|both] [LAYERS] [SIZE]` renders a visible animated window plus bounded offscreen workloads (default: 32 overlapping translucent layers at 4096x4096, at most 2 submissions in flight per queue):

- `graphics`: Offscreen graphics pipeline load.
- `compute`: Offscreen compute composition shader on a compute-only queue (fails if unavailable rather than silently falling back).
- `both`: Independent graphics and compute loads contending concurrently.

The runner verifies that all renderers use the same GPU and that load jobs keep making progress across the load phase; a stalled workload fails the run.

## Native presentation mode

Native mode connects to an already running, active Floaters DRM session:

```sh
python3 -I scripts/latency-test.py --mode native --socket wayland-floaters \
  --seat seat0 --load both
```

- Requires write access to `/dev/uinput`. A temporary virtual absolute mouse (`Floaters latency probe`) injects motion through the kernel and libinput, and is destroyed on exit.
- The probe pairs `wp_presentation` feedback to each exact response commit, requiring `CLOCK_MONOTONIC` plus both hardware-clock and hardware-completion flags.
- For a second active logind seat (`--seat seat1`), pass that session's `XDG_RUNTIME_DIR` and socket; the runner checks the virtual device's udev seat before sending any input.
- **Measurement limits.** Native mode measures software injection to hardware-reported presentation. It excludes physical mouse USB/polling delay and display scanout/pixel response.

## Artifacts and accounting tests

Each run writes a fresh directory under `.notes/latency-runs/` (override with `--artifacts PATH`):

- `metadata.json`: Arguments, git revision, binary hashes, output geometry, phase bounds, load progress, and failures.
- `samples.jsonl`: Per-attempt injection bounds, response timestamps (`CLOCK_MONOTONIC`), endpoint evidence, and status.
- `summary.json`: Per-phase counts and nearest-rank percentiles (always inspect missing counts alongside percentiles).
- `gpu.jsonl`: Host-wide AMD sysfs GPU busy samples.
- `probe.log`, `observer.log`, `load.log`, `compositor.log`: Process diagnostics.

Any missing response, stalled load, Vulkan validation error, or panic exits nonzero. Verify the accounting logic itself with:

```sh
python3 -I scripts/test_latency_pipeline.py
```
