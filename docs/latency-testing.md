# Synthetic input-to-response latency

`scripts/latency-test.py` measures a mouse movement from its injection to the probe
client's changed output pixels or native presentation feedback. It runs baseline,
GPU-load and recovery phases, with raw records for every attempted movement and
median, p95, p99 and worst latency for successful responses. Missing responses,
discarded presentations and invalid timestamps remain in the sample counts.

The probe switches between two immutable SHM buffers when the pointer crosses its
midpoint. It hides the cursor and changes the whole client area to a distinct color.
This measures client input delivery, the client's response, compositor scheduling and
the selected presentation endpoint. It does not measure a game's own response time,
continuous high-rate mouse motion, or hardware cursor latency.

## Build and run in the background

```sh
cargo build --release --locked --workspace --bins --examples
python3 -I scripts/latency-test.py --load graphics
python3 -I scripts/latency-test.py --load compute
python3 -I scripts/latency-test.py --load both
```

The default mode creates a private runtime directory, a headless Cage output and
Floaters' own Wayland seat. It does not switch virtual terminals, create a logind seat,
reassign devices, or inject events into GNOME. GNOME can remain focused. Both the load
application and the probe run inside Floaters. Cage and the clients share access to the
GPU render node with GNOME, so background GNOME activity can affect the results.
Cage must support its headless backend and Vulkan renderer.

Synthetic motion enters Floaters through its existing nested `--test-input` IPC path.
The start timestamp is immediately before sending the request on an established socket.
A persistent screencopy client observes one pixel of the probe at Cage's output.
The runner arms it before injection with the expected response color. It captures until
that color appears, then waits without requesting more frames during dwell and warmup.
`--capture continuous` keeps capturing between trials for observer-overhead comparisons.
Arming a burst can change the parent's repaint phase and increase observed latency.
Keep the capture mode fixed when comparing compositor changes; fewer captures do not
by themselves establish lower latency or steadier compositor frame pacing. The
endpoint timestamp is CLOCK_MONOTONIC immediately after that pixel is read. Matching
requires a new client response after injection, the expected color and an observation
after the corresponding commit request. An IPC reply or a Wayland frame callback is
never counted as visible completion.

The reported headless end-to-end time is an upper bound to software-observed output
change. It includes nested Floaters presentation, Cage rendering, capture/readback and
observer scheduling. Screencopy adds GPU work and requests parent repaints during each observation burst. Headless Cage has no physical display. This mode exercises the graphics/WSI
backend, not Floaters' native compute composition, hardware cursor planes or KMS policy.
Its results must not be presented as native input-to-photon measurements.

Useful options:

```sh
# Stronger load and more observations per phase.
python3 -I scripts/latency-test.py --load both --layers 64 --size 4096 --samples 300

# Functional verification with validation enabled; its overhead affects the result.
python3 -I scripts/latency-test.py --load compute --samples 12 --validation

# Run a different demanding Wayland application as the workload.
python3 -I scripts/latency-test.py --load-command 'my-application --my-argument'
```

External commands use ordinary argument splitting, with no shell evaluation. The
command must stay running. Applications that pause when unfocused or fully occluded
need suitable settings. The runner raises the probe after starting the load; other
applications must leave its sampling point visible. The built-in workload continues
submitting offscreen work while unfocused.

## Vulkan workload modes

`target/release/examples/latency-load [graphics|compute|both] [LAYERS] [SIZE]` runs a
visible animated Vulkan client and one or two bounded offscreen workloads. The default
load is 32 overlapping translucent layers in a 4096 by 4096 image. Every workload has
its own renderer with at most two outstanding submissions. `both` submits independent
work to graphics and compute queues, allowing them to contend concurrently.

Graphics mode uses the renderer's graphics pipeline. Compute mode uses its compute
composition shader on a compute-only queue. Unsupported compute selection fails the
run instead of silently reporting graphics fallback as compute load. The visible window
uses a small graphics/WSI renderer in every mode, including compute mode. Load and window
renderers must report the same GPU name. Queue selection and cumulative completed jobs
are logged; the runner checks progress across the load phase. Available AMD sysfs GPU
busy counters are sampled, but saturation is not assumed from a selected layer count.

## Native presentation and separate seats

Native mode connects to an already running, active Floaters DRM session:

```sh
python3 -I scripts/latency-test.py --mode native --socket wayland-floaters \
  --seat seat0 --load both
```

The user must have write access to `/dev/uinput`. A private absolute mouse sends input
through the kernel and libinput. Its start timestamp precedes the event write. The
runner destroys the virtual device on exit. Floaters currently maps absolute motion
to its first output, so the probe must remain there. Avoid moving another pointer on
the measured seat during the run.

The probe requests `wp_presentation` feedback on the response commit and pairs feedback
to that exact response. Before creating the mouse, the runner verifies the advertised
seat name and an initial hardware presentation. The presentation clock must be CLOCK_MONOTONIC, and successful
samples require both hardware-clock and hardware-completion flags. The endpoint uses
the presentation timestamp, not the later time the client receives feedback. Discarded
or missing feedback is counted explicitly. The test does not enable native IPC input
injection or change the compositor's production scheduling.

The measured native seat must stay active. A missing native response stops further
injection. Headless mode is the default for testing beside the active GNOME desktop.

A second native logind seat can remain active while GNOME is focused on another seat,
provided it has a separately assigned DRM device and usable display. A render node can
be shared, but it does not grant concurrent KMS ownership of a card GNOME already owns.
The runner neither provisions seats nor takes a DRM device from GNOME. An isolated
headless Wayland seat is the available background option when only one GNOME-owned
card is present.

For an existing second native seat, pass its name with `--seat seat1` and use that
session's `XDG_RUNTIME_DIR` and Floaters socket. The virtual device must have an existing
udev assignment to that seat. The device name is `Floaters latency probe`. The runner
checks the device's udev seat before sending any motion and fails on a mismatch, so
default seat0 input is not sent during a seat1 test. This repository does not install
system udev rules or alter seat assignments.

Native presentation feedback measures software injection to hardware-reported
presentation. It excludes a physical mouse's polling and transport and the panel's
scanout position, processing and pixel response. Physical input-to-photon latency
requires an external camera or sensor.

## Artifacts and verification

Runs create unique durable directories under `.notes/latency-runs/`. `--artifacts PATH`
selects a new directory. Existing directories are rejected. Runtime sockets use a short
temporary path and are removed after the runner stops its owned process groups.
Native mode leaves the existing compositor running.

- `metadata.json` records arguments, revision, dirty state, binary hashes, output geometry, phase
  timestamps, endpoint type, validation setting, load progress and run failures.
- `samples.jsonl` contains each measured attempt, injection bounds, response timestamps,
  endpoint evidence and status. Priming is recorded separately in metadata.
  `commit_requested_ns` precedes queuing the response's Wayland requests; it is not a GPU
  submission time. All `_ns` fields use the host's CLOCK_MONOTONIC.
- `summary.json` contains per-phase counts and latency distributions. Percentiles use
  the nearest rank. They describe successful responses; always inspect missing counts.
  Headless summaries also report observation intervals within capture bursts, excluding
  idle gaps between bursts. These expose capture cadence and observer stalls without
  subtracting them from the measured latency. They are not compositor frame intervals.
  A 60 Hz output has a 16.667 ms refresh interval; injection-to-visible latency through
  two compositors can span several refreshes. An unchanged desktop need not repaint.
- `gpu.jsonl` contains host-wide GPU busy observations with device paths and phase names.
- `probe.log`, `observer.log`, `load.log` and `compositor.log` retain the protocol-client
  events, queue selections, workload progress and available compositor diagnostics.

One response is outstanding at a time. Randomized dwell between trials reduces fixed
phase alignment with refresh. The seed and dwell configuration are recorded. On-demand capture stops further injection after a missing response. A run
with any missing response, validation error or panic exits nonzero. A stalled load
fails the run; fast probe responses alone do not establish workload health.

```sh
python3 -I scripts/test_latency_pipeline.py
```

These accounting tests cover stale events, exact feedback pairing, delayed feedback
delivery, missing hardware flags, invalid clock ordering and omitted-response counts.
Real headless runs validate input delivery through to changed output pixels. Native
uinput and presentation feedback need acceptance on an available native seat.
