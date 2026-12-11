# Live configuration implementation specification

This document is the implementation contract. [Configuration usage and protocol](configuration-usage.md) describes the supported settings and client workflow.

The implemented live subset includes decoration colors, animation enablement, duration scale and easing curves. It includes bounded file reloads, recovery records, version-2 inspection and mutation requests, subscriptions and leased previews. Output rules apply per output as each backend advertises through `config.outputs`; changes that can hide the desktop run as confirmed trials with a compositor-drawn card. Pointer and cursor changes, decoration dimensions and bindings are gated as `unsupported`. Their defaults and explicit launch overrides remain available. Capability metadata reports these gates.

## Intent and scope

Floaters accepts live file edits and settings-app transactions through the same validator and transaction coordinator. Each accepted transaction supplies a complete, coherent configuration generation. Invalid input leaves the active generation unchanged. Changes that can hide the desktop or break interaction require a temporary trial and local confirmation. Safety limits and recovery controls cannot be weakened through configuration.

The first release supports pointer preferences, cursor theme and size, keyboard layouts, model and options, decoration colors and dimensions, animation parameters, keyboard bindings, and native output layout and supported modes. Output scaling and transforms become configurable only after rendering, input mapping and protocol support pass the same acceptance tests. No arbitrary viewport/camera offset, custom modelines, shaders, scripts, plugin code, renderer queue depth, GPU priority, scheduling deadlines or fence timeouts are configuration fields. Backend, DRM device, socket names, Xwayland startup and shell startup remain explicit launch options.

This design protects against accidental configuration errors and bounded resource exhaustion. It cannot guarantee continued presentation during a kernel or GPU-driver hang. A separate supervisor can detect a stalled process and arrange safe startup, but restarting a compositor disconnects its clients. Do not advertise restart as seamless rollback.

## Repository integration

The relevant existing boundaries are:

| Source | Responsibility |
| --- | --- |
| `crates/floaters-compositor/src/cli.rs` | Launch options and bounded pointer settings |
| `crates/floaters-compositor/src/protocol.rs` | Event-loop-owned desktop state |
| `crates/floaters-compositor/src/runtime.rs` | Native event sources and output synchronization |
| `crates/floaters-compositor/src/backend.rs` | Native output creation and desktop rectangles |
| `crates/floaters-compositor/src/nested.rs` | Nested rendering and parent-controlled output |
| `crates/floaters-compositor/src/scheduling.rs` | Per-output damage, presentation capacity and deadlines |
| `crates/floaters-compositor/src/cursor/` | Cursor preferences, theme loading and assets |
| `crates/floaters-compositor/src/ipc.rs` | Nonblocking, bounded, one-request connections |
| `crates/floaters-ipc/src/lib.rs` | Versioned JSON contract |
| `crates/floaters-core/src/geometry.rs` | Checked logical rectangles |

Add `config/` modules within the compositor for schema, validation, files, transactions, recovery and backend plans. Keep protocol DTOs in `floaters-ipc`; share pure validated geometry through `floaters-core`. Do not add a crate until dependency direction requires one. The shell and settings app use IPC and never mutate compositor objects or own the reload machinery.

## Configuration document

Use UTF-8 TOML at `$XDG_CONFIG_HOME/floaters/config.toml`, falling back to `$HOME/.config/floaters/config.toml`. `--config PATH` selects another file; `--safe-mode` ignores its contents and launch-time preference overrides. An absent file at startup selects defaults. Runtime deletion preserves the active configuration and reports `source_missing`; resetting to defaults is an explicit transaction.

A document has `schema_version = 1`. Unknown keys, duplicate keys, unsupported schema versions, malformed values and unsupported active features reject the whole document. Defaults fill missing keys. There are no includes, environment expansion or executable values. Preserve comments and formatting through a TOML syntax-tree editor for settings-app saves. Future schema migration is explicit, backed up, and never silently rewrites a newer schema.

Example of a small valid document:

```toml
schema_version = 1

[pointer]
profile = "flat"
speed = -0.4

[cursor]
theme = "default"
size = 24

[animations]
enabled = true
duration_scale = 1.0

[outputs]
policy = "preferred"
```

The schema also defines `decorations`, `layer_blur`, `bindings`, and `outputs.rules`. Layer blur controls and namespace selection apply live; their bounds and rendering behavior are documented in [Configuration usage](configuration-usage.md). Output rules use a stable identity composed from connector identity and available EDID identifiers, with an explicit connector fallback for missing or duplicate serials. Never use session `OutputId` as persistent identity. Ambiguous matches reject activation; disconnected rules remain stored and receive an `inactive` diagnostic. Validate their types and bounds even when disconnected. Connecting a monitor resolves and validates its rule against the new topology before activation; a risky rule enters a new trial and cannot automatically displace the last usable output.

Output rules contain `enabled`, an advertised mode identifier including timings rather than rounded Hz alone, logical integer `position = [x, y]`, and optional `scale`, `transform`, `overscan`, `vrr`, `hdr` and `color_profile`. The compositor reports available identifiers through IPC. Unspecified connected outputs use deterministic preferred-mode placement adjoining the primary output. Primary selection is explicit or falls back to the first usable connector in a stable ordering.

Resolution order is compiled defaults, file preferences, then explicitly supplied launch preference overrides. Implicit CLI defaults do not override the file. A temporary IPC preview overlays this resolved result. IPC reports each field's source and whether a launch override locks it. A patch to a locked field rejects with `locked_by_launch_option`; editing it in the file records the stored preference and reports that it is inactive. Cursor environment and GTK discovery supply defaults when the file omits cursor preferences; explicit environment overrides are session locks. Existing applications may retain their own cursor preferences. Live updates change compositor cursors, Xwayland defaults and future launch environments, without claiming to rewrite every application's environment.

## Validation and budgets

Validation has three stages: parse into a bounded document, resolve and validate pure policy, then prepare against a topology/capability snapshot. Return errors with a stable code, field path, source span where available, and human-readable explanation. Reject the entire transaction on any failure. Never clamp an invalid user value silently.

Initial compiled ceilings are deliberately conservative. They are implementation constants, not preferences:

| Resource or field | Required bound |
| --- | --- |
| File / expanded document | 64 KiB / 256 KiB |
| TOML nesting / bindings / output rules | 16 / 256 / 32 |
| Pointer speed | Finite, -1 through 1 |
| Cursor size | Integer, 16 through 96 logical pixels |
| Cursor assets | At most 16 MiB decoded per generation; bounded file count and inheritance depth |
| Animation duration scale | Finite, 0 through 2; effective duration at most 1 second |
| Custom animation curves | Finite control points in [0, 1]; bounded-iteration evaluation |
| Decoration border / title height / shadow radius | 0–16 / 16–64 / 0–64 logical pixels |
| Logical output coordinates | -32,768 through 32,767; checked far edges and conversions |
| Output scale when supported | 1 through 3 in advertised supported steps |
| Connected enabled outputs | At most 16 |
| Candidate renderer allocation | Additional configuration-owned resources at most 256 MiB, subject to a lower backend capability limit |

Account for old and candidate resources together, physical pixel dimensions, stride alignment, scale, buffering and temporary preparation allocations. Cap candidate decoded assets before allocation. Large images and output pixel counts must also fit backend texture, scanout and memory limits. If a safe plan cannot fit the budget, reject it; do not release the rollback resources to make room. Client buffers have separate budgets and are not charged as configuration assets. No giant framebuffer spans empty space between monitors; allocate per-output targets.

Keybindings select a closed action enum and bounded arguments. Duplicate chords and conflicts with reserved recovery controls reject. Compile lookup tables and keymaps off the input path. Renderer policy stays internal; configuration can select only bounded effects whose worst-case resource costs are accounted for. Theme values cannot install shaders or alter synchronization.

## Viewport and interaction safety

An output's logical rectangle is its viewport. Rendering, input conversion, cursor bounds, shell placement and output protocol publication derive from that same immutable output mapping. There is no separately writable camera origin. Every backend plan includes the mapping and its inverse; reject non-finite, overflowing, degenerate or unsupported transforms.

For an active native session with connected usable monitors, require at least one enabled, successfully presenting output. Reject a layout that disables them all. Enabled rectangles must not overlap unless a separately implemented mirroring capability explicitly supports it. Require a connected graph of shared edges, with at least 64 logical pixels of common edge between adjoining rectangles, so ordinary pointer movement can reach every output. Negative coordinates are valid. A single output may use any bounded origin because its render and input mapping use that origin together.

Configuration layout changes cancel interactive grabs through the existing cancellation path, release pointer constraints, and move the pointer to the closest valid point on the surviving outputs. Recompute work areas and maximized, snapped and fullscreen placements. Repair current and restoration geometry for every floating window affected by a moved, resized, scaled or removed output so a draggable title-bar segment of at least 64 by 16 logical pixels is reachable; for undecorated windows expose an equivalent interaction region and retain the reserved move action. Preserve intentional offscreen placement during ordinary window movement. Window restoration operates on windows still alive and does not resurrect closed clients or undo subsequent user actions.

Recovery UI uses a compositor-owned overlay in physical output coordinates, above fullscreen and shell layers. It ignores theme assets, workspace visibility, client pointer locks, panel reservations and configurable bindings. It uses a built-in font and opaque high-contrast controls on every enabled output. Oversized panel reservations cannot cover it. Confirmation requires fresh local keyboard or pointer input after the candidate's first successful presentation; a settings client cannot send a blind `confirm=true`.

Reserve Ctrl+Alt+Backspace for reverting a trial, or entering safe defaults when no trial exists. Retain the existing Ctrl+Alt+Delete and Ctrl+Alt+Escape exit controls and native VT switching. Handle recovery before ordinary bindings, keyboard remapping, shortcuts inhibitors and client grabs. Nested operation depends on the parent delivering these keys, so the recovery overlay and timeout remain available independently. Synthetic IPC test input cannot confirm a trial in production.

## Generations and ownership

The event-loop thread owns a single coordinator and the published `ActiveConfig`. Each frame and each input dispatch uses one immutable generation, including its validated values, mappings, prepared assets and compiled bindings. Readers cannot observe a mixture of generations. Publication occurs between event-loop dispatch batches, never from a filesystem callback or midway through a frame.

Track these identities separately:

- `session_id`, regenerated at process startup.
- `generation`, increasing on every publication, including preview and rollback. Never reuse a generation number.
- `topology_epoch`, increasing on hotplug, seat activation changes and capability changes.
- `source_revision`, a content digest of the exact file bytes, with distinct missing-file state.
- `transaction_id` and caller `request_id`, used for status and bounded deduplication.

A proposed transaction names the session, expected generation, topology epoch and source revision. Validation reads immutable snapshots. Immediately before applying and again before publication, the coordinator rechecks those identities. Every asynchronous completion carries its transaction ID, candidate sequence and topology epoch. Hotplug, seat changes and new source revisions invalidate affected work in every nonterminal state. Obsolete completions cannot publish; their resources remain owned until completion or process recovery. Invalidation after device side effects initiates rollback against the current topology. Persistence invalidation follows the write-phase rules below. Stale work returns `conflict` or is discarded for a newer file revision. No implicit merging of simultaneous edits. A byte-identical reload is a no-op; a semantically identical document updates source diagnostics without a new active generation.

Use one storage worker for file reads and durable writes and one preparation worker for parsing and asset decoding. Each has a single owner and bounded admission. Work and result channels are bounded. Keep one preparing candidate and one replacement candidate, with latest-wins replacement only for file notifications and an explicitly identified preview stream. A submitted durable transaction is never silently dropped. Slow consumers cannot retain arbitrary generations. Retire GPU resources only after actual completion, with a fixed retirement budget; reject further changes if that budget is exhausted. The event loop never waits for file I/O, worker joins or GPU idle during application.

Preparation has a 2-second deadline and persistence a 5-second deadline. Decode loops check cancellation between bounded chunks. Recovery writes take priority over queued source reads and saves. A deadline rejects preparation or reports persistence as uncertain; it cannot cancel a blocked kernel syscall. A timed-out storage worker receives no new operations and is never replaced in a loop. Its owner retains handles and supervises eventual completion. Cheap in-memory previews may continue only under an already durable baseline marker and while their rollback uses no storage or new assets. New risky transactions and durable saves return `storage_unavailable`. Recovery to the retained in-memory baseline remains available. Any late write result is reconciled using its transaction and write phase before resuming storage service; process shutdown may require supervisor termination rather than a blocking join.

## Transaction state machine

The states are `received`, `preparing`, `ready`, `applying`, `trial`, `persisting`, and terminal `committed`, `rejected`, `reverted`, `superseded` or `recovery_required`. Every state exposes status through IPC. Only one transaction may apply, trial or persist at a time. Ordinary desktop input and client dispatch continue throughout.

1. Snapshot the base identities and compute a complete candidate plus dependency diff. Validate and prepare assets without changing live state. A backend adapter produces an owned plan containing candidate resources, previous resources, reversible device operations and completion requirements.
2. Classify the complete diff. Colors, bounded animation changes and keyboard layouts, model and options are ordinary: validation compiles the keymap first, and recovery stays reachable under any compiled layout because XKB layouts keep the function keys, Delete, Escape and BackSpace in place, and Ctrl+Alt+Backspace restores defaults that use the system layouts. Output enablement, layout, modes, scaling, transforms, bindings, pointer acceleration and cursor visibility changes are risky. Any risky field makes the whole transaction risky. Unsupported device setters or irreversible side effects reject the plan rather than allowing partial application.
3. Check identities again and reserve rollback capacity. Before any trial, durably record a pending-trial marker and baseline in the state directory. Failure to write this record prevents activation.
4. For a pure policy change, publish the complete candidate at a dispatch boundary. For device changes, enter `applying`, stage operations, and await bounded completion. Retain the prior published state until the backend can establish a coherent new mapping. Temporarily queue only a bounded amount of output-dependent input; cancel grabs and suppress such dispatch during the hardware transition. A transition lasting beyond 500 ms fails and triggers rollback. Emergency input always remains dispatchable.
5. Publish the candidate only when the backend plan succeeds. Queue Wayland output batches with appropriate completion events and window configures from the same plan. Client acknowledgements are asynchronous and do not block publication. Existing committed client content remains usable while clients resize.
6. Ordinary direct changes become committed in memory. All preview publications, including ordinary ones, remain provisional until an explicit finish; they never update the confirmed baseline by themselves. Risky changes enter a 15-second trial once the recovery overlay is presented on the intended outputs. Require the first candidate presentation within 2 seconds of activation, and continue requiring presentation progress while the visible countdown changes. Confirmation cannot arrive before that evidence. A timeout, cancellation, owner loss, hotplug, seat pause, renderer error or failed health check reverts the whole candidate.
7. For an IPC save, persist only after successful application and, when needed, local confirmation. For file edits, the source is already on disk; only acceptance state and the last-known-good record need writing. Durable success is distinct from runtime success. The terminal result reports both.

Logical publication is atomic. Physical scanout across unrelated outputs is not promised to switch at the same instant. Smithay tests and commits each CRTC separately, so the DRM backend runs one TEST_ONLY commit per changed output, restores the outputs it already changed when a later test fails, and modesets each output with its next frame. A test commit is a preflight, not proof that the real commit succeeds; the trial reverts the whole plan when any output fails to present. Keep affected outputs behind the recovery transition until completion. Backends that cannot stage and undo a requested change reject that live operation and advertise `restart_required` or `unsupported`; they must not apply setters one at a time and claim atomicity. Multi-device modesetting is outside the initial live contract. Nested output size and mode belong to the parent and cannot be configured as native monitors.

Rollback publishes a fresh generation derived from the saved baseline, revalidated against current topology. It restores relevant device settings and mappings, then repairs current window positions; it does not replay a stale desktop snapshot. If an old monitor has disappeared or the baseline cannot present, construct safe defaults on surviving outputs using preferred modes, scale 1, contiguous layout, default input, built-in cursor and disabled effects. If no output is connected, keep the process and IPC alive in a headless suspended state and apply safe placement when a usable output returns. Headless hot-unplug is not an excuse to accept an all-disabled configuration while monitors are available.

## File watching and persistence

Watch the containing directory as well as the current file, handling rename-over saves, create, delete, close-after-write and watcher overflow. Reinstall watches after directory replacement. Debounce for 50 ms with a maximum 250 ms delay during continuous writes. Read through a worker using a bounded regular-file descriptor; compare metadata before and after the read and reopen the path to check identity. If it changes, retry with a bounded backoff. Overflow triggers a rescan; a 2-second digest check provides fallback when notifications are lost.

A stable, valid document is one candidate. The watcher cannot infer a human's multi-save intent or guarantee that a paused in-place write is complete. Editors requiring multi-field atomicity must save by temporary-file rename or use IPC. Incomplete or invalid reads keep the previous generation. A notification schedules a read; it does not cancel a trial. Identical bytes, duplicate events and watcher echoes leave the trial intact. A newly observed stable revision or confirmed deletion cancels the trial before processing the new source, even if that revision is invalid. Unstable reads defer processing until a stable revision is available or the existing trial expires. Rejected or failed-trial content digests are quarantined until bytes change or the user explicitly requests retry; supersession by a newer source alone does not quarantine a candidate; repeated events must not reopen the same dangerous trial.

For application saves, write a mode-0600 temporary regular file in the same directory, flush it, sync it, verify the expected source revision again, rename it over the destination, then sync the directory. Reject symlink destinations for managed writes and report a manual-save requirement; read-only file watching may follow a user-selected symlink with identity checks and target watches. Preserve the original file on any failure before rename. After rename, directory-sync failure means durability is uncertain, not that the old file is intact.

Advisory locking serializes Floaters writers. An external editor that ignores locks can race the final revision check and rename; ordinary filesystems offer no general compare-and-swap by content. Preserve a recovery copy of the bytes observed before replacement, report subsequent divergent revisions, and document this limitation. Settings-app writes carry request IDs and digests so watcher echoes are recognized without suppressing real edits.

Disk, device state and memory do not share one atomic transaction. The API therefore distinguishes `active_generation`, `confirmed_generation`, `persisted_revision`, and `durability`. A save failure leaves the candidate active and reports `active_not_saved`; retrying save checks source revision again. The recovery journal makes crashes conservative. Never claim a transaction is durably saved before directory synchronization succeeds.

Store a versioned, checksummed last-known-good document and pending marker under `$XDG_STATE_HOME/floaters/`, defaulting to `$HOME/.local/state/floaters/`. Serialize them in one atomically replaced recovery record so confirmation cannot clear a marker independently of updating the baseline. Keep the prior valid record as backup. Records contain resolved preferences, relevant launch overrides, source digest and topology identity, not GPU handles. Validate records before use. Startup with an unconfirmed pending record uses the prior verified baseline or safe defaults and quarantines the failed candidate. Confirmed save intents follow the crash table below; corrupt records fall back conservatively. A source differing from the accepted digest enters the normal validation and trial flow after a safe desktop is running. Confirmed settings still undergo capability and topology validation on every startup. Safe mode never automatically reapplies the quarantined source.

### Crash and persistence contract

`save=false` is session-only and must not become the next startup default. Distinguish a session rollback baseline from the durable startup baseline. The recovery record stores the durable baseline document and digest, pending candidate digest, base source digest, intended target-file digest, operation kind and write phase. Launch locks remain session metadata and are reapplied only from the next launch, never as hidden permanent overrides. Digests of file bytes and resolved semantic configuration have separate fields.

All recovery-record replacement steps include file sync, rename and directory sync. For a risky or preview transaction, first write `pending` with the durable baseline before activation. After exact-candidate confirmation, an IPC save writes `confirmed_save_intent`, containing both old and intended file digests and the confirmed document, before replacing the config file. After the config rename and directory sync, replace the recovery record with `accepted` and the new durable baseline. Only then report `saved`. Ordinary IPC saves use the same save-intent sequence after validation and application. File-origin changes skip config replacement but follow confirmation, a fresh source-revision check, and accepted-record sync. Session-only finish clears pending state while preserving the durable baseline. Failure to clear it remains visible as `recovery_record_pending`.

| Last durable write at crash | Startup behavior |
| --- | --- |
| No pending record | Validate the accepted source; trial a changed risky source |
| Pending, candidate unconfirmed | Restore durable baseline; quarantine the pending candidate |
| Confirmed save intent, config still has base digest | Keep the old durable baseline; report interrupted save |
| Confirmed save intent, config has target digest | Validate recorded confirmed candidate against current capabilities; finish the accepted record before normal activation |
| Confirmed save intent, config has neither digest | Use durable baseline; report conflict and validate external bytes as a new candidate |
| Config rename occurred but directory sync is uncertain | Inspect actual bytes and use the same digest rules; do not report prior durable success |
| Accepted record synchronized | Validate accepted baseline against current topology; use safe defaults if it cannot present |
| Session-only finish or crash during its marker cleanup | Start from durable baseline, never the session-only candidate |

A changed topology can still require a fresh trial even for a recorded confirmed candidate. A corrupt primary record falls back to its valid backup, then safe defaults. A source conflict before rename aborts the save. After rename, cancellation cannot undo a completed file write: finish recording its actual phase, report `source_conflict` or `durability_uncertain`, and process the latest source separately. Never overwrite a newer external edit as part of rollback. Freeze configuration mutation during save finalization, but keep input, rendering and recovery dispatch active.

## Settings-app protocol

Extend the versioned private IPC contract with a separately negotiated configuration capability. Preserve version-1 desktop commands; add version 2 for configuration requests. Check peer credentials against the compositor user and retain owner-only socket permissions. This prevents other users from issuing changes; it is not a sandbox against malicious programs running as the same user.

| Request | Result |
| --- | --- |
| `config.get` | Effective and stored documents, origins, locks, identities, current trial, diagnostics and persistence state |
| `config.capabilities` | Schema, ranges, live/restart/unsupported classification, output identities and available modes |
| `config.validate` | Bounded patch or full-document validation without side effects; preparation is still required on apply |
| `config.apply` | Patch plus expected identities, request ID and `save` intent; immediate transaction receipt |
| `config.acquire_preview` | Subscription owner token plus expected identities; returns a lease ID and fixed baseline generation |
| `config.renew_preview` | Renew the named lease owned by that subscription |
| `config.preview` | Lease ID, sequence and patch; replaces the stream's previous preview after validation |
| `config.finish_preview` | Freeze `expected_sequence`, await that exact candidate, request local confirmation if risky, and optionally save |
| `config.cancel` | Cancel an owned preview or trial and roll back |
| `config.status` | Transaction outcome, including whether an uncertain disconnected request took effect |
| `config.subscribe` | Initial state and ordered change/diagnostic/trial events |
| `config.reset` | Explicit safe-default transaction with optional save |

Patch paths select schema fields, not arbitrary JSON pointers into internal state. Arrays such as bindings and output rules replace as a unit. Each request remains at most 64 KiB including the JSON envelope; full documents must fit that envelope or use the file path. Responses remain at most 1 MiB. Cap subscription clients at 8, with 64 KiB output queues each. Disconnect slow readers with a resync-required indication when possible. Events contain sequence numbers; reconnect obtains a full snapshot before processing new deltas. Keep one-request connections bounded at two seconds; long operations return receipts, not held-open requests. Subscriptions are a distinct persistent connection type with explicit close and ownership.

A persistent subscription issues an unguessable owner token. Preview leases and direct IPC trials bind to that subscription; file trials are coordinator-owned. Closing a one-request receipt connection does not cancel work. Closing the owner subscription cancels its unconfirmed work, while a confirmed transaction already persisting continues to a recorded result. Reconnect creates a new owner and reads state; it cannot resurrect a cancelled lease.

A preview lease lasts 5 seconds and requires renewal while the app is active. It owns one baseline. Preview updates replace that candidate relative to the same baseline, not by accumulating patches onto the last preview. A malformed update leaves the last valid preview until cancel or expiry. Disconnect, expiry or app crash restores the baseline. A risky preview's hard 15-second trial deadline cannot be extended by updates or lease renewal; after expiry a new trial requires a fresh explicit user action. A new stable file revision cancels the lease and produces a conflict event. Other settings writers receive `busy` rather than merging. Ordinary previews also expire and never become persistent merely because the app disappears.

Coalesce slider updates to at most one publication per display frame and at most 60 per second; retain only the newest pending sequence per lease. Cheap previews bypass file debounce and fsync after the baseline marker is established. Mode changes apply on release, not on every drag. Preview updates name the lease's fixed baseline generation, increasing sequence and current topology epoch; they do not race against the generation increment caused by their own preceding preview. Direct transactions still require the current generation. Stop accepting preview updates once finish starts. `finish_preview(expected_sequence)` rejects unknown, superseded or failed sequences and freezes the exact accepted sequence, waiting for preparation if necessary. Require presentation evidence for its exact generation and mapping on every required output before enabling local confirmation. The confirmation event carries that transaction, sequence and generation. Any replacement, rollback or topology change invalidates the evidence. The hard trial deadline includes waiting for the final sequence and cannot be restarted by finish. Register each mutating request at admission with a payload fingerprint, before starting work. Duplicate IDs return the same receipt or terminal result; different payloads under one ID reject. IDs comprise a server-issued client epoch and monotonically increasing request sequence. Retain at most 32 client epochs and 256 result records globally. Keep a high-water sequence per live epoch so evicted IDs return `unknown`, never execute again. Issue epochs only with expiry and advertise it to clients; expired epochs reject every request. Cache terminal results for up to 10 minutes, evicting oldest terminal records when capacity is needed; never evict in-flight records, and return `busy` when all slots are in flight. An unknown result requires state reconciliation. Session mismatch rejects all stale requests.

Latency acceptance targets on an idle reference machine are p95 receipt within 10 ms, p95 cheap visual preview within two refresh intervals, and valid rename-save activation within 250 ms excluding asset loading and display trials. These are targets to measure, not existing performance claims. Attribute preparation, publication, presentation and durability times separately. Saturation returns `busy` promptly and preserves input priority.

The dedicated settings app performs IPC and serialization off its UI thread; it must not reuse a blocking request helper from UI callbacks. Controls respond locally while showing a pending state distinct from the last presented sequence. Keep one outstanding preview update and one latest replacement per control group. Save freezes the acknowledged final sequence and shows separate applying, confirmation and saving states. Conflicts reload a snapshot and preserve unsent edits for explicit reapplication. Timeouts query status rather than repeat mutations under a new ID. Reconnect reconciles source revision, generation, ownership and persistence before enabling edits. Test UI input and repaint latency with 2-second delayed replies and 5-second persistence delays; UI p95 response to input must remain within two refresh intervals on the reference machine.

## Renderer health and recovery

Health observes event-loop progress, input dispatch and actual presentation completion, not only successful submissions or a spinning worker. While a trial overlay is visible, request periodic damage so an otherwise idle desktop produces measurable presentations. A two-second gap without required presentation progress fails the trial; suppress this check only when the seat is intentionally inactive, which itself cancels the trial. GPU fences and external buffer readiness are polled or watched asynchronously with deadlines. Do not call `device_wait_idle`, wait indefinitely on a fence, synchronously recreate a swapchain, or join a potentially blocked worker in an apply callback.

The Vulkan renderer is thread-confined, and the vendored native modeset path can block. Native modesets run on the event loop: a TEST_ONLY atomic commit checks the plan first, then the blocking modeset applies it. The supervisor bounds the stall (rollback request after 2 seconds, termination after 5), and a transition over the 500 ms budget fails and rolls back. The compositor logs each modeset's duration so the budget can be set from measurements. Moving the renderer and device resources to a worker would need a worker that owns and creates them on its thread, communicating through bounded commands; moving a borrowed renderer to an arbitrary worker is not a valid implementation. Before enabling live backend changes, audit all plan creation, activation, retirement and failure paths for hidden blocking calls. Put unavoidable driver work outside the event-loop thread with exclusive resource ownership and bounded admission. A timeout stops accepting its results; it does not prove the driver stopped using resources. Never free in-flight resources on timeout. If a backend cannot recover while keeping resource ownership sound, enter `recovery_required` and let the supervisor recover the process. The recovery marker survives.

Run a small supervisor process before GPU initialization. It receives monotonic progress counters over a private bounded channel. Arm supervision before the first device side effect and retain it through applying, presentation verification, trial, persistence and rollback. Send transaction identity, phase deadlines, event-loop counters and required presentation counters separately. Two seconds without event-loop progress requests rollback. Missing required presentation, an overdue backend operation, or explicit `recovery_required` also requests rollback even if the event loop is responsive. Start a separate 3-second recovery deadline on failure; failure to establish a presenting safe generation within that deadline triggers process termination. Five seconds without event-loop progress independently triggers termination. A safe-mode restart follows only when Floaters owns the session launch. A managed session instead exits with a documented recovery code for its launcher. The supervisor never issues concurrent DRM operations against a stuck compositor. Restart is bounded to one automatic attempt, skips the unconfirmed source, and reports client loss. A stuck kernel task may prevent cleanup or reacquiring DRM ownership; retain VT/console recovery and report failure rather than entering a restart loop. The supervisor protocol and default timeout constants are not configurable.

## Implementation sequence and acceptance

1. Implement the bounded schema, source precedence, diagnostic types, pure validation and generation coordinator. Connect ordinary policy settings with fake backend plans. No new live setting ships before rollback and conflict tests cover it.
2. Add file watching, durable recovery records, source revision checks and startup recovery. Expose inspect, validate, apply and status commands in `floatersctl`.
3. Add subscriptions and leased previews, then settings-app integration. Test disconnects, latest-wins queues, busy responses and request deduplication.
4. Add the built-in recovery overlay, reserved controls and supervisor. Enable risky input changes only when the confirmation and rollback path works without the shell.
5. Add native backend plans, presentation evidence and topology reconciliation. Enable output fields only for operations the backend advertises as tested, reversible and bounded. Keep unsupported fields rejected.

Required tests:

- Parser fuzzing and property tests cover arbitrary bytes, NaN/infinity, oversized documents, nesting, duplicate and unknown keys, integer overflow, extreme geometry and bounded asset inheritance. No input panics or produces unbounded allocations.
- Cover final-preview confirmation while a newer sequence is preparing, late device completion after hotplug, duplicate file notifications during a trial, lost in-flight receipts, deduplication eviction, blocked storage, and a stalled presentation worker with a healthy event loop.
- Model-test state transitions with fake clocks, workers, filesystem and backend. At every observable dispatch, all consumers use one generation. Inject failure at every preparation, device apply, publication, rollback and persistence stage.
- Exercise two settings writers, editor replacement during save, reordered worker results, duplicate request IDs, reconnect after lost replies, missing files, symlinks, watcher overflow, atomic rename, partial writes, disk full, permissions and directory-sync failure.
- Crash at every recovery-record and save boundary. Restart must select confirmed preferences or safe defaults and never repeatedly apply the failed digest. Cover invalid records and unavailable state storage.
- Test all-disabled, disconnected monitor rules, overlapping and separated layouts, extreme origins, stale mode IDs, unplug during commit and trial, VT pause/resume, no outputs, stale topology, and rollback with a removed monitor.
- Assert render and hit-test mappings agree for every supported transform. Verify reachable pointer, floating-window controls and confirmation overlay on physical output pixels. Test fullscreen clients, shortcut inhibition, pointer locks and a missing shell.
- Delay GPU completion, lose presentation events, stall a worker, exhaust retirement capacity and saturate IPC. Input dispatch stays bounded; failed candidates never release in-flight resources or silently become confirmed.
- In isolated nested sessions, measure preview latency and sustained 120-update/second slider traffic, retaining at most one queued replacement. Record p50/p95/p99 latency, input dispatch delay and memory high-water marks with and without updates.
- On native hardware, exercise multi-output mode trials, rollback, hotplug and supervisor recovery from controlled process stalls. Verify usable output and console restoration. GPU hangs cannot be established safe by a mock test; document actual tested driver/backend combinations and reject unsupported live paths.

Documentation and capability metadata must describe the implemented subset. This specification's safety gates are release requirements, not optional follow-up work.
