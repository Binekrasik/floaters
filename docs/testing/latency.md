# Synthetic latency testing

`tests/bench/latency.py` measures mouse motion from injection until either observed output pixels change (headless nested mode) or native `wp_presentation` hardware feedback arrives (native mode). Each run executes `baseline`, `load`, and `recovery` phases and records every attempt, including missing responses, discarded presentations, and invalid timestamps.

The probe client flips its whole window between two immutable SHM colors whenever the pointer crosses its midpoint. This measures input delivery, client response, compositor scheduling, and presentation; it does not measure a game's own frame time, continuous high-rate motion, or hardware cursor latency.

## Headless background mode (default)

```sh
cargo build --release --locked --workspace --bins
python3 -I tests/bench/latency.py --load graphics
python3 -I tests/bench/latency.py --load compute
python3 -I tests/bench/latency.py --load both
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
python3 -I tests/bench/latency.py --load both --layers 64 --size 4096 --samples 300

# Functional check with Vulkan validation layers (affects timings)
python3 -I tests/bench/latency.py --load compute --samples 12 --validation

# Custom Wayland application as the workload (no shell evaluation)
python3 -I tests/bench/latency.py --load-command 'my-app --arg'
```

## Vulkan workload modes

`target/release/latency-load [graphics|compute|both] [LAYERS] [SIZE]` renders a visible animated window plus bounded offscreen workloads (default: 32 overlapping translucent layers at 4096x4096, at most 2 submissions in flight per queue):

- `graphics`: Offscreen graphics pipeline load.
- `compute`: Offscreen compute composition shader on a compute-only queue (fails if unavailable rather than silently falling back).
- `both`: Independent graphics and compute loads contending concurrently.

The window paces the load, which stalls once another window covers it. `--no-window` as the last argument runs the offscreen workloads alone.

The runner verifies that all renderers use the same GPU and that load jobs keep making progress across the load phase; a stalled workload fails the run.

## Native presentation mode

Native mode connects to an already running, active Floaters DRM session:

```sh
python3 -I tests/bench/latency.py --mode native --socket wayland-floaters \
  --seat seat0 --load both
```

- Requires write access to `/dev/uinput`. A temporary virtual absolute mouse (`Floaters latency probe`) injects motion through the kernel and libinput, and is destroyed on exit.
- The probe pairs `wp_presentation` feedback to each exact response commit, requiring `CLOCK_MONOTONIC` plus both hardware-clock and hardware-completion flags.
- For a second active logind seat (`--seat seat1`), pass that session's `XDG_RUNTIME_DIR` and socket; the runner checks the virtual device's udev seat before sending any input.
- **Measurement limits.** Native mode measures software injection to hardware-reported presentation. It excludes physical mouse USB/polling delay and display scanout/pixel response.

## Fullscreen client on native DRM

`tests/bench/fullscreen_latency.py` measures the whole path from an injected mouse movement to the page flip that shows a fullscreen client's answer, once with direct scanout and once composited. Run it from a terminal inside an active, unlocked native Floaters session:

```sh
cargo build --release --locked --workspace --bins
python3 -I tests/bench/fullscreen_latency.py
```

It covers the first output with solid colors for about a minute at 60 Hz. Keep the mouse still meanwhile; `Alt+F4` closes the probe and ends the run.

- **Client.** `latency-fullscreen` shows XRGB8888 DMA-BUFs at the output's native mode, allocated from the compositor's scanout feedback and filled in advance, so client rendering adds nothing. Real games add their own frame time.
- **Paths.** `composited` runs the same client with a 16x16 shared-memory subsurface on top, which no KMS plane can show. The presentation feedback's zero-copy flag must match the path for every sample. Samples that took another path are rejected and fail the run.
- **Phases.** Both paths run idle, then under `latency-load --no-window` (`--load none|graphics|compute|both`).
- **Stages.** With `--frame-trace` on the compositor, each sample is joined to its traced frame by flip timestamp, which adds the stages between commit and flip and confirms that the *primary* plane showed the buffer. The trace is read from the user journal of the compositor's process, or from `--compositor-log FILE` when its stderr goes to a file. Without the trace the run still reports end-to-end times.
- **Requirements.** An unrotated first output, write access to `/dev/uinput`, and nothing drawn over the window (`--perf-overlay`, for example).
- **Measurement limits.** The run starts at the uinput write and ends at the flip's hardware timestamp. It excludes USB polling, panel scanout and pixel response. With variable refresh the flip isn't tied to a fixed interval, so don't compare such runs with fixed-refresh ones.

`metadata.json` records which compositor binary was measured, as it may not be the one in this checkout.

### On a simulated output

`--rehearse [WxH@HZ]` runs the same measurement on a private headless compositor, without touching the active session, a VT or KMS. The default is 1920x1080 at 165 Hz with variable refresh and a simulated primary plane. The shell, a second 72 Hz output and six idle windows run next to the client, because they add work to every frame of a real desktop.

```sh
cargo build --release --locked --workspace --bins
python3 -I tests/bench/fullscreen_latency.py --rehearse --path direct
```

- **What it covers.** Input dispatch, the client's answer and Floaters up to the point where it would call KMS. A simulated flip on a variable refresh output that is ready for one takes no time, so real hardware adds the atomic commit and the display on top.
- **Input to KMS.** The table lists this time separately. It leaves out the wait for the display, so it can be compared between native and simulated runs.
- **Comparing builds.** `--floaters PATH` measures another binary, such as a `dist` build; `floaters-shell` has to be next to it. Alternate between the builds over several runs: other programs on the machine move the medians by more than most changes do.
- **Options.** `--fixed-refresh` turns variable refresh off, and `--windows N` sets the number of idle windows. The shortest pause between movements (`--dwell`) is 6.5 ms here and 20 ms on native DRM.

[baseline-fullscreen.md](baseline-fullscreen.md) has the recorded results.

## Artifacts and accounting tests

Each run writes a fresh directory under `.notes/latency-runs/`, or `.notes/fullscreen-latency/` for the fullscreen benchmark (override with `--artifacts PATH`):

- `metadata.json`: Arguments, git revision, binary hashes, output geometry, phase bounds, load progress, and failures.
- `samples.jsonl`: Per-attempt injection bounds, response timestamps (`CLOCK_MONOTONIC`), endpoint evidence, and status.
- `summary.json`: Per-phase counts and nearest-rank percentiles (always inspect missing counts alongside percentiles).
- `gpu.jsonl`: Host-wide AMD sysfs GPU busy samples.
- `probe.log`, `observer.log`, `load.log`, `compositor.log`: Process diagnostics.

Any missing response, stalled load, Vulkan validation error, or panic exits nonzero. Verify the accounting logic itself with:

```sh
python3 -I tests/bench/test_latency.py
python3 -I tests/bench/test_fullscreen_latency.py
```
