# Live configuration specification

This document specifies the internal architecture, safety invariants, and crash contract for Floaters' live configuration system. For user-facing settings and IPC usage, see [configuration.md](../guide/configuration.md).

## Implemented subset

Implemented live settings:

- Decoration colors, animation parameters, layer blur, keyboard layouts/model/options, and stylus acceleration (all live).
- Output arrangement, primary output, enable/disable, mode, transform, overscan, VRR, and ICC gamma profiles (per backend capability; risky changes run a 15-second trial with a compositor-owned confirmation card).
- Bounded file watching, checksummed recovery records, IPC v2 inspection/mutations, subscriptions, leased previews, and the process supervisor.

Parser-validated but currently gated as `unsupported` for live mutations: pointer acceleration/speed, cursor theme/size, decoration dimensions, and custom keybindings. Capability metadata (`config.capabilities`, `config.outputs`) is authoritative.

## Design principles

- **Atomic generations.** Every accepted edit produces one complete, coherent `ActiveConfig` generation published between event-loop dispatch batches. Invalid input leaves the active generation unchanged.
- **No silent clamping.** Out-of-range values, unknown keys, or unsupported features reject the entire transaction with a stable error code, field path, and source span.
- **Local confirmation for risky changes.** Changes that can hide the desktop or break interaction require a temporary trial and local input after presentation evidence.
- **Hard safety limits.** Resource ceilings, supervisor timeouts, and recovery controls (`Ctrl+Alt+Shift+Backspace`, `Ctrl+Alt+Delete`, `Ctrl+Alt+Escape`, native VT switching) cannot be weakened by configuration.
- **Explicit limits of recovery.** The system handles bad configs and bounded resource exhaustion, not kernel or GPU-driver hangs. Restarting a compositor disconnects clients and is never presented as seamless rollback.

## Compiled bounds

| Resource or field | Bound |
| --- | --- |
| Config file / expanded document | 64 KiB / 256 KiB |
| TOML nesting / bindings / output rules | 16 / 256 / 32 |
| Pointer speed | Finite, `-1.0`..`1.0` |
| Cursor size / decoded assets | `16`..`96` logical px / 16 MiB per generation |
| Animation duration scale | Finite, `0.0`..`2.0` (effective cap 1 s; current default cap 600 ms) |
| Custom animation curve | Finite control points in `[0, 1]`, bounded evaluation iterations |
| Decoration border / title height / shadow radius | `0`..`16` / `16`..`64` / `0`..`64` logical px |
| Logical output coordinates | `-32768`..`32767` (checked edges) |
| Enabled outputs | `1`..`16` (on an active session with usable monitors) |
| Candidate renderer allocation | At most 256 MiB above active resources (rollback resources are never freed to make room) |

## Ownership and generations

The event-loop thread owns the coordinator and the published `ActiveConfig`. One storage worker handles file I/O and recovery records (5-second deadline), and one preparation worker handles parsing and asset decoding (2-second deadline). The event loop never blocks on file I/O, worker joins, or `vkDeviceWaitIdle`.

Five separate identities prevent stale updates and races:

- `session_id`: Generated at process startup.
- `generation`: Strictly increasing on every publication (including previews and rollbacks).
- `topology_epoch`: Incremented on output hotplug, seat activation changes, and capability changes.
- `source_revision`: Content digest of the exact file bytes (with a distinct missing-file state).
- `transaction_id` / caller `request_id`: Used for status queries and bounded deduplication (256 records across 32 expiring client epochs).

Hotplug, seat pause, or a new stable source revision invalidates non-terminal work. A timed-out storage worker is never replaced in a loop; storage admission freezes (`storage_unavailable`) until the blocked call returns and reconciles, while input, rendering, and in-memory recovery keep running.

## Viewport and interaction safety

- Every output's logical rectangle is its single source of truth for rendering, input conversion, cursor bounds, shell placement, and `xdg-output` publication.
- Enabled outputs must not overlap and must form a connected graph sharing at least 64 logical pixels of edge so the pointer can reach every display.
- Layout changes cancel active grabs, release pointer constraints, clamp the pointer to the nearest surviving output, refit maximized/snapped/fullscreen windows, and repair floating windows so at least a 64x16 px draggable region stays reachable.
- The recovery/confirmation card renders at each output's scale above fullscreen and shell layers. The compositor draws it itself with `thornyui` on the CPU, so it needs no client, and it uses the acrylic and accent of the shell's taskbar. Confirmation requires fresh local input after the card has actually presented on every enabled output.

## Transaction state machine

States: `received`, `preparing`, `ready`, `applying`, `trial`, `persisting`, and terminal `committed`, `rejected`, `reverted`, `superseded`, or `recovery_required`. Only one transaction may apply, trial, or persist at a time.

1. **Prepare.** Snapshot base identities, validate against current capabilities/topology, and build a reversible backend plan without touching live state.
2. **Classify.** Colors, animations, layer blur, keyboard, and stylus are ordinary. Output enablement, modes, transforms, overscan, VRR, color profiles, bindings, and pointer/cursor changes are risky. Any risky field makes the whole transaction risky.
3. **Reserve.** Recheck identities and write a `pending` recovery marker before any risky activation. If writing the marker fails, abort before touching hardware.
4. **Apply.** Ordinary policy changes publish at the next dispatch boundary. Device changes enter `applying` with a 500 ms budget (on DRM, `TEST_ONLY` atomic commits validate every changed output first; modesets run with the next frame). Failure triggers rollback.
5. **Trial.** Risky changes run a 15-second trial once the confirmation card presents on all enabled outputs (requiring first presentation within 2 seconds and ongoing progress while the countdown ticks). Timeout, cancel, owner disconnect, hotplug, seat pause, or render failure reverts to the saved baseline in a fresh generation.
6. **Persist.** IPC saves write to disk only after activation and confirmation. Runtime success and durable success are reported separately.

Rollback revalidates the saved baseline against the current topology. If a monitor disappeared or the baseline cannot present, Floaters builds safe defaults on surviving outputs. If no output is connected, the compositor stays alive suspended until one returns.

## Crash and persistence contract

Recovery records live under `$XDG_STATE_HOME/floaters/<source-path-digest>/` with a checksum and a previous-valid backup. Every replacement uses temp file, `fsync`, rename, and directory `fsync`.

For an IPC save, the write sequence is:

1. Write `pending` record (for risky/preview transactions) before activation.
2. After confirmation, write `confirmed_save_intent` containing old and target file digests plus the confirmed document.
3. Atomically replace `config.toml` (mode 0600, `fsync`, revision check, rename, directory `fsync`).
4. Replace the recovery record with `accepted` and the new durable baseline.

| Last durable write before crash | Startup behavior |
| --- | --- |
| No pending record | Validate accepted source; trial a changed risky source |
| `pending` (unconfirmed) | Restore durable baseline; quarantine pending digest |
| `confirmed_save_intent`, config has base digest | Keep old durable baseline; report interrupted save |
| `confirmed_save_intent`, config has target digest | Validate recorded candidate; complete `accepted` record |
| `confirmed_save_intent`, config has neither digest | Use durable baseline; report conflict and validate external file as new candidate |
| Config renamed, directory sync uncertain | Inspect actual bytes and apply the digest rules above |
| `accepted` synchronized | Validate against current topology; fall back to safe defaults if unusable |
| Session-only finish (`save = false`) | Always start from durable baseline, never the session-only candidate |

Rollback never overwrites a newer external file edit. Corrupt primary records fall back to their backup, then safe defaults.

## IPC protocol summary

Version 2 extends the private Unix socket (owner-only, peer-credential checked) without breaking version-1 desktop commands:

| Request | Purpose |
| --- | --- |
| `config.get` | Effective and stored documents, origins, locks, identities, trial, diagnostics, durability |
| `config.capabilities` | Schema bounds and live/restart/unsupported gates |
| `config.outputs` | Connected outputs, identities, modes, current settings, and per-setting support |
| `config.validate` | Side-effect-free validation of a patch or full document |
| `config.apply` | Direct mutation with expected identities, request ID, and `save` flag |
| `config.acquire_preview` / `renew_preview` | Acquire or renew a 5-second preview lease bound to a subscription |
| `config.preview` | Replace the stream's preview candidate relative to the lease's fixed baseline (max 60/s) |
| `config.finish_preview` | Freeze `expected_sequence`, confirm if risky, and optionally save |
| `config.cancel` | Cancel an owned preview or trial and roll back |
| `config.status` | Query terminal or in-flight outcome by request ID |
| `config.subscribe` | Persistent stream of ordered state, diagnostic, and trial events |
| `config.reset` | Reset to safe defaults with optional save |

Closing a one-shot receipt connection does not cancel admitted work. Closing the owning subscription cancels its unconfirmed preview or trial, while an already-confirmed save finishes persisting.

## Supervisor

A small supervisor process starts before GPU initialization and tracks monotonic event-loop and presentation progress counters over a private channel:

- **2 seconds** without event-loop progress (or missing required trial presentation): reverts an active trial or preview. Confirmed settings stay.
- **5 seconds** without event-loop progress: terminates the compositor process.

Both timers count only time the supervisor itself was running. When more than a second passes between two of its checks, it was stopped, most likely together with the compositor: systemd freezes the whole session before suspend, and the monotonic clock keeps running for a while around that. The count then starts over, since the compositor may not have run since it was resumed.

The supervisor never issues concurrent DRM operations and never enters a restart loop.
