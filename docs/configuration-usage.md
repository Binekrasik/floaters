# Configuration

Floaters reads UTF-8 TOML from `$XDG_CONFIG_HOME/floaters/config.toml`, or `$HOME/.config/floaters/config.toml`. `--config PATH` selects another source. When the file is missing at startup, Floaters writes one with `schema_version = 1` and every other setting commented out at its default value, then reads it; `--safe-mode` writes nothing. Deleting a source during a session preserves the active preferences and reports `source_missing`.

```toml
schema_version = 1

[animations]
enabled = true
duration_scale = 1.0
curve = [0.143, 0.737, 0.397, 1.0]

[layer_blur]
enabled = true
namespaces = ["floaters-taskbar", "floaters-launcher", "floaters-menu", "floaters-picker", "floaters-layouts"]
size = 12.0
passes = 3
saturation = 1.0
contrast = 1.0
color_bias = [0.0, 0.0, 0.0]

[decorations]
title_active = [0.16, 0.21, 0.30, 1.0]
title_inactive = [0.14, 0.16, 0.20, 1.0]
border_active = [0.32, 0.46, 0.68, 1.0]
border_inactive = [0.22, 0.25, 0.31, 1.0]
```

Each document declares `schema_version = 1`. Missing preference fields use defaults. Unknown or duplicate fields, unsupported schema versions, invalid types, non-finite numbers and out-of-range values reject the whole document. Sources are limited to 64 KiB, expanded preferences to 256 KiB, and nesting to 16 levels. There are no includes, substitutions or executable settings.

All animation, decoration color, and layer blur fields in the example apply live, as do the [keyboard layout](#keyboard-layouts) fields. Colors use four components between 0 and 1 and require opaque alpha 1. Duration scale is between 0 and 2. A scale of zero disables transitions. Curve control points are between 0 and 1, and evaluation uses a fixed iteration limit. Window transitions last at most 600 ms at the maximum scale. Changing animation settings ends existing transitions and redraws the resulting geometry.

Layer blur filters the content behind mapped layer-shell surfaces whose namespace exactly matches an entry in `namespaces`. The defaults select the shell's taskbar, Start panel, menus, window pickers and keyboard layout switcher, which use translucent backgrounds. Other clients opt in by using a listed namespace and painting translucent pixels. Text, icons, and other foreground content remain sharp. By default the blur covers the layer's rectangular surface-tree bounds, including fully transparent pixels; it does not infer rounded corners or a per-pixel mask. A surface can instead declare a rounded blur region or turn blur off through the private `floaters-shell-surface-v1` protocol, as the shell does for its rounded panels and opaque mode. Opaque client pixels conceal the effect, and a surface whose blur region is hidden completely behind opaque content in front of it, including its own opaque fill, runs no filter and does not block direct scanout. An empty namespace list or `enabled = false` disables it. The compositor's window tiling indicator and Alt+Tab switcher use the same filter settings, clipped to their rounded corners, whenever `enabled` is true, independently of `namespaces`.

`size` (1 to 32) and `passes` (1 to 8) set the blur strength: that of `passes` horizontal and vertical five-tap Gaussian passes with taps `size / 2` physical output pixels apart, which is a Gaussian with a standard deviation of `size / 2 × √passes` pixels, about 10.4 pixels for the defaults. Larger values spread the blur further. The renderer computes that Gaussian on a downsampled copy of the backdrop whose grid is fixed to the output, so a moving blur region does not shimmer. A blurred pixel depends only on content within a fixed margin around it: 37 pixels for the defaults and at most 167 pixels. Saturation and contrast range from 0 to 2, with 1 neutral. Saturation 0 produces grayscale. After filtering, the renderer adjusts saturation, applies contrast around 0.5, adds `color_bias` in RGB order, then clamps to [0, 1]. Each bias component ranges from -1 to 1; `[0.15, 0.0, 0.0]` adds red. Color operations use the compositor's encoded RGB values. At most 64 namespace entries are accepted, each with 1 through 128 bytes and no control characters.

Both graphics and compute composition support blur; on a graphics queue that cannot run compute shaders, blur is disabled and the compositor logs a warning at startup. The renderer blurs each region in place: it reads the region and its margin from the frame being drawn, filters them in reduced-resolution scratch images sized to the largest area seen so far, and writes the result back inside the region. A region's sample area is the region plus that margin, clipped to the output. Only frames whose damage reaches a sample area run the blur, and they repaint the whole sample area. That includes changes to content drawn over the blur, such as the taskbar's own text. Overlapping sample areas repaint together. Outside the sample areas, ordinary damage tracking, occlusion culling, and direct scanout or overlay planes still apply, and frames without damage are skipped. Scene elements that intersect a sample area cannot use direct scanout or overlay planes, though cursors keep the cursor plane. Opaque content in front of a blurred surface does not cull what lies inside its sample area. When damage the scene cannot predict, such as merged damage rectangles or a plane reassignment, reaches only part of a sample area, the compositor renders that frame again in full; on DRM the next few frames also repaint in full. An output with more than 64 blurred surfaces, or graphics composition with a render target that cannot be read back, repaints its full scene without occlusion on every frame that has a blur. Disabling blur restores ordinary damage tracking and scanout eligibility. Blur does not schedule frames on its own. On DRM and headless outputs, live blur is suspended while composition is slow: eight consecutive frames whose GPU work took at least three quarters of a refresh interval to complete, as observed by the compositor, suspend it on that output. That time includes waiting behind other applications' GPU work. Blur returns once no frame took half the interval or more for two seconds, counted whether or not the output draws; an idle output draws one frame to restore it. When composition turns slow again within ten seconds of blur returning, the next wait doubles, up to 32 seconds. Floating windows lose their drop shadows on that output for the same time. Meanwhile each blurred surface shows a capture of its blurred backdrop: the first frame after suspension, and any frame where the surface moved or resized, captures at once. When content behind a surface changes, it captures again at most every 300 ms and blends the new capture in over 150 ms, so a capture can lag moving content by that long. When live blur returns, the last capture fades out over it in 150 ms. The log records each change as `backdrop blur suspension changed with composition speed`.

The parser also validates pointer preferences, cursor preferences, decoration dimensions and closed-action bindings from the design contract. A transaction that would change any of these effective settings rejects with `unsupported`. Output rules apply per output, as [Outputs](#outputs) describes. `config.capabilities` is authoritative for enabled fields and limits, and `config.outputs` for what each output can change.

Explicit `--pointer-accel`, `--pointer-speed` and `--max-refresh-rate` options lock the corresponding fields for that session. Cursor environment overrides lock cursor defaults. A settings patch to a locked field rejects with `locked_by_launch_option`. File edits retain the stored value and report its inactive status through field origins. Launch locks are excluded from saved preferences and recovery baselines. Implicit CLI defaults do not override the file.

`--safe-mode` uses default input, a built-in cursor and disabled effects, and ignores file preferences and launch preference overrides. Ctrl+Alt+Backspace reverts a running display trial, or else cancels a preview and selects safe policy defaults at the next dispatch boundary. It also suspends automatic file activation for the remainder of that process. Ctrl+Alt+Delete and Ctrl+Alt+Escape exit, and native VT controls remain reserved. Recovery is independent of shell visibility.

## Outputs

```toml
[outputs]
policy = "preferred"
primary = { connector = "DP-1" }

[[outputs.rules]]
identity = { connector = "DP-1" }
enabled = true
position = [0, 0]

[[outputs.rules]]
identity = { connector = "HDMI-A-1", make = "Samsung Electric Company", model = "S27F358", serial = "H4ZN404738" }
enabled = true
mode = "1920x1080@60000"
position = [2560, 360]
scale = 1.0
transform = "normal"
overscan = 0
vrr = false
hdr = false
```

`outputs.rules` holds up to 32 rules. A rule matches an output whose identity is equal. When the output's EDID serial number is unique among connected outputs, a rule with the same make, model and serial also matches on another connector, so a monitor keeps its settings when it moves ports. Two rules matching one output reject with `ambiguous_output`. Rules for disconnected outputs stay stored; only their types and bounds are checked. `mode` is an id from `config.outputs` (a digest of the full timings on DRM, `WIDTHxHEIGHT@MILLIHERTZ` on the headless backend) and is omitted to use `policy`: `preferred` takes each output's preferred mode, `max_refresh_rate` the fastest mode at the preferred size and scan type. `position` is the top-left corner in logical pixels, -32768 through 32767. `scale` is one of 1, 1.25, 1.5, 1.75, 2, 2.5 and 3; `transform` is `normal`, `90`, `180` or `270` (counter-clockwise); `overscan` is 0 through 10 percent of the mode on every edge; `color_profile` is an absolute path to an ICC profile. Fields after `position` can be left out and default to the values shown, and managed saves leave them out while they hold their default.

An output's logical rectangle is its mode size minus the overscan inset on each edge, rotated by `transform`, then divided by `scale` and rounded. Outputs without a rule are enabled with the policy's mode and placed right of the rightmost enabled output, top-aligned with it. The resulting layout must keep at least one output enabled, at most 16, none overlapping, and every enabled output must share at least 64 logical pixels of edge with another so the pointer can reach it; otherwise the transaction rejects with `invalid_layout`. `outputs.primary` names the main display. It must be enabled and sit at `[0, 0]`, or the transaction rejects with `invalid_primary`. Without it, the primary is the enabled output at the origin, else the first enabled output in connector order.

Connector names follow the kernel's spelling (`DP-1`, `HDMI-A-1`, `eDP-1`). On DRM, make, model and serial come from the monitor's EDID through libdisplay-info; the label is the EDID product name, else the make, else the connector. `config.outputs` returns `floaters_ipc::outputs::Outputs`: the topology epoch and every connected output in natural connector order (`DP-2` before `DP-10`), with its identity, its session output id while enabled, a label, physical size, whether it is primary, up to 256 modes, its current settings and `supports`. Each setting in `supports` is `live`, `confirm` or `unsupported` with a reason for a settings UI. Position and primary are `live` on the DRM and headless backends. Enabling, disabling, mode changes, rotation and overscan are `confirm` on both. Rotation sets the `wl_output` transform, and the renderer draws the desktop in the rotated space; rotated DRM outputs composite every frame, without direct scanout, overlay planes or the cursor plane. Overscan shrinks the output's desktop area by the inset and draws the desktop 1:1 inside it, so the inset shows the background colour and the pointer can't enter it. Clients learn each output's desktop area, its position and its size after overscan and rotation, through `zxdg_output_manager_v1` version 3; Xwayland arranges its RandR outputs and tablet drivers such as OpenTabletDriver their monitor layout from it. `vrr` is `confirm` on outputs whose connector reports `vrr_capable` (on headless, outputs with the `;vrr` flag) and turns on the CRTC's `VRR_ENABLED` property after a TEST_ONLY commit; frame scheduling keeps its fixed-refresh deadlines, so variable refresh only lets the display wait for a late frame instead of repeating the previous one. A mode change on a DRM output with variable refresh turns it off for the modeset and back on one second after the new mode's first frame, because some monitors show garbage while they resync with variable refresh on. `color_profile` is `confirm` on DRM outputs whose CRTC has a gamma table, and `supports.color_profiles` lists up to 64 ICC profiles found in `$XDG_DATA_HOME/icc`, `/usr/local/share/color/icc` and `/usr/share/color/icc` (and one level of subdirectories), named by their description. Floaters doesn't convert between colour spaces: it loads the profile's calibration curves (the `vcgt` tag) into the CRTC's gamma table through the legacy gamma ioctl, and a profile without them, or no profile, loads the linear ramp. The ramp is loaded again when the session becomes active. A profile that can't be read, isn't an ICC profile or is over 4 MiB rejects the transaction. The headless backend checks and records the profile without changing pixels. Scale is 1 on every backend. On DRM, a mode change is checked with a TEST_ONLY atomic commit for every changed output first, and a refusal restores the others; the blocking modeset happens with the output's next frame, and the log records it as `modeset committed` with its duration. Disabling an output drops its KMS state in one commit, which frees its CRTC, and removes its `wl_output`; enabling it again picks a free CRTC and the mode from the plan. The headless backend simulates these changes by reallocating or dropping an output's buffers and its `wl_output`. On live position changes, windows on a moved output move with it, maximized, snapped and fullscreen windows refit, layer surfaces rearrange, interactive grabs end and the pointer moves to the nearest point on an output. The file read at startup applies its output settings without a trial, since they were confirmed when they were saved; later edits to the file that need confirmation go through a trial owned by the compositor. Settings that are `unsupported` reject the transaction with that reason in the diagnostic's message. The nested backend's output belongs to the parent compositor, so everything there is unsupported. The topology epoch moves on hotplug and on every output change; a transaction's result arrives together with the epoch its change produced.

A transaction that changes outputs is `applying` until the backend has applied it, and is published only if that succeeds. A failure rejects it and leaves outputs as they were. Changes classified `confirm` first write a recovery marker, then apply, and then run a trial: the compositor draws a card on every enabled output, above fullscreen windows and shell layers, that asks "Keep these display settings?" with a countdown, a Revert button and a Keep changes button. The 15-second countdown starts once the card has been presented on every enabled output; Keep changes or Enter confirms, Revert, Escape or Ctrl+Alt+Backspace reverts. Pointer buttons and keys go only to the card while it is up, apart from the reserved controls. The trial also reverts if the card isn't presented within 2 seconds, if presentation stalls for 2 seconds, when the countdown ends, on `config.cancel` naming the trial (`snapshot.trial.id`) from the subscription that applied it, when that subscription disconnects, on hotplug and when a new source revision arrives. The transaction result reads `trial` with the trial id while it waits, then `committed` (saved if requested) or `reverted` with the reason as its error code. A revert publishes the previous preferences in a new generation and restores their outputs. Previews cannot make changes that need confirmation.

## File reload and persistence

The storage worker watches the file, its directory and the parent directory. Notifications debounce for 50 ms, with a 250 ms maximum delay. A two-second digest rescan catches lost notifications and directory replacement. Reads use nonblocking regular-file descriptors with size and identity checks. Unstable reads defer processing. A valid paused in-place write can be accepted, so use rename-over saves for changes that must arrive together.

A new stable revision cancels a preview even if the revision is invalid. Identical bytes and watcher echoes preserve it. Rejected source digests remain quarantined until bytes change or an explicit IPC transaction retries the preferences. Invalid input retains the active generation. Semantically identical input updates the stored source without publishing a generation.

Managed saves preserve comments and formatting on changed fields. A patch requiring structural replacement of an inline table returns `manual_save_required`; a complete document can be saved instead. Saves use a mode-0600 temporary file, file synchronization, an expected-revision check, rename and directory synchronization. Symlink destinations and newer schema versions require a manual save. Read-only watching may follow a symlink. A `.floaters-source-backup.toml` file beside the source retains the bytes observed before a managed replacement.

Floaters serializes its source writers with an advisory lock. An external editor can ignore that lock and race the last revision check and rename. This filesystem limitation cannot provide content compare-and-swap. Subsequent divergent revisions are processed separately. Rollback never writes the source file.

A successful save supersedes file observations queued before its completion. Later observations enter normal validation. Session-only applies, preview updates and session-only finish operate independently of source formatting or validity. Source serialization is required for persistence. A confirmed session-only preview finish remains committed if its marker cleanup is late or fails; `recovery_record_pending` reports the unresolved storage state.

Recovery-record errors retain the active preferences' underlying durability. A successful marker write restores that status, preserving the status of any newer emergency generation. A completed cleanup clears its pending state even when the worker returns after its deadline.

Checksummed recovery records and their previous valid backup live under `$XDG_STATE_HOME/floaters/<source-path-digest>/`, or `$HOME/.local/state/floaters/<source-path-digest>/`. A writer lock prevents two processes from changing the same recovery record concurrently. Recovery stores file preferences separately from session overrides. An unfinished preview starts from the durable baseline on restart. A confirmed save intent reconciles the actual source digest before completing the accepted record. Session-only changes never become a startup baseline.

Runtime success and durable success are separate. Snapshots and terminal results expose `active_generation`, `confirmed_generation`, `persisted_revision` and `durability`. `active_not_saved` retains the running candidate after a save failure. A failure after rename can report `durability_uncertain`. Query status before retrying. A timed-out storage operation retains its owner and freezes further storage admission until the completion is reconciled; input, rendering and in-memory recovery continue.

Transaction results name the candidate's `applied_generation`. A successful document save also names its `saved_generation`, and its `durability` reports that save's outcome. `active_generation` and `active_durability` describe the desktop when the result completes; fetch a snapshot for current state. Emergency recovery can publish a newer session-only generation while an earlier confirmed save finishes. That completion records the saved candidate without labeling the recovery preferences as saved. Startup record completion rechecks the current identities and safe-mode state before it can publish. Unfinished preview publications report `provisional` durability; cancellation restores the baseline's durability.

Startup storage has a five-second deadline. A late startup result reconciles the source and durable baseline after any admitted session edit finishes, and preserves the session's active preferences. A completed late storage operation restores write admission when its worker holds the writer lock, including when the operation itself failed.

Worker deadlines are checked before consuming completions or publishing ready candidates. A newer file revision observed during startup finalization enters normal validation after finalization completes. Safe mode retains its active preferences when such a revision arrives.

A separate supervisor starts before GPU initialization. It requests policy recovery after two seconds without event-loop progress and terminates a process still stalled after five seconds. It performs no DRM operations and does not restart the session. Termination disconnects clients. Supervised restart is not implemented; display trials do their own presentation monitoring. A driver or kernel hang can prevent cleanup, so VT and console recovery remain necessary.

## Keyboard layouts

```toml
[keyboard]
layouts = ["us", "cz(qwerty)"]
model = "pc105"
options = "ctrl:nocaps,compose:ralt"
```

`layouts` lists one to four XKB layouts in the order the keymap holds them, each as `layout` or `layout(variant)`. They are the layouts Super+Space switches between and the shell's layout switcher shows. `model` names the XKB keyboard model and `options` holds comma-separated XKB options; an empty `options` string selects none. Every field left unset comes from the system's layout configuration, which `config get` reports with the `system` source: the `XKB_DEFAULT_*` environment variables, then `/etc/vconsole.conf`, then `/etc/X11/xorg.conf.d/00-keyboard.conf`. Layouts and variants always come from the same place. A system configuration the installed XKB data cannot compile is logged and ignored. The compositor reads the system configuration at startup.

Names contain letters, digits, `_` and `-`, and options also `:` and `+`. Validation compiles the keymap against the installed XKB data, so an unknown layout or variant rejects the document. All three fields apply live: the keymap is rebuilt, sent to clients, starts on the first listed layout and resets the switching order. XKB options that switch groups on their own, such as `grp:alt_shift_toggle`, keep working alongside Super+Space.

## Stylus

```toml
[stylus.acceleration]
enabled = false
threshold = 240.0
floor = 30.0
min_gain = 0.7
smoothing_ms = 10.0
```

`enabled = true` slows the artist-mode stylus cursor while the pen moves slowly. At and above `threshold` logical pixels per second the cursor follows the pen one to one. Below it the cursor covers less ground than the pen, easing along a smoothstep down to `min_gain` of the pen's motion at `floor` logical pixels per second and slower. The pen's speed is smoothed exponentially with a time constant of `smoothing_ms`; 0 uses each event's speed as is. `threshold` and `floor` range from 0 to 10000 (`threshold` from 1) and `floor` must be below `threshold`; `min_gain` ranges from 0.1 to 1 and `smoothing_ms` from 0 to 100.

The cursor moves by the pen's scaled motion, so after slow strokes it sits off the pen's absolute position; it returns under the pen each time the pen enters proximity. The pen itself stops at the edge of the area its driver maps it to, usually an output's edge, so the cursor catches up while the pen moves toward an edge of the output beneath it: it trails the pen by at most half the pen's distance to that edge, moving at up to 1.5 times the pen's motion once it gets there, and reaches the edge together with the pen. Tablet-aware clients receive the cursor's position, so their strokes are scaled the same way. All five fields apply live, from the next stylus event.

A tablet maps its whole coordinate range onto the bounding box of every output, unless udev's `WL_OUTPUT` property binds it to one output. OpenTabletDriver's virtual devices, `OpenTabletDriver Virtual Artist Tablet` in artist mode and `OpenTabletDriver Virtual Tablet` in absolute mode, are an exception: OpenTabletDriver writes positions in layout coordinates scaled to a range that starts at (0, 0) and is as large as that bounding box, so their range maps onto that rectangle instead, and positions on outputs left of or above the origin arrive as negative coordinates. OpenTabletDriver reads the output layout once, when its daemon starts, so restart the daemon after changing the layout.

## Command-line client

Version-1 desktop commands retain their contract. Configuration requests use version 2 on the same owner-only Unix socket, with same-user peer credential checks.

```sh
floatersctl config get
floatersctl config capabilities
floatersctl config validate ./preferences.toml
floatersctl config patch '{"animations.duration_scale":1.5}'
floatersctl config apply ./preferences.toml --save
floatersctl config reset --save
floatersctl config status EPOCH SEQUENCE
```

Mutations keep their subscription open and print the terminal result with the request identity needed for `status`, or the latest state after 30 seconds. Closing the subscription would revert a display trial, so the CLI waits while the card is up and asks for confirmation there. `floatersctl config outputs` prints `config.outputs`. `--save` requests persistence after activation. Without it, preferences last only for the current process. A terminal result can report a rejected candidate or a running candidate that was not saved. The CLI uses blocking socket helpers and is intended for terminal use.

## Settings client workflow

Settings applications perform IPC and serialization away from their UI thread. They use a persistent `config.subscribe` connection to obtain an owner token, an expiring client epoch and an initial snapshot. Large stored documents are fetched with `config.get`; subscription snapshots omit stored source text. Events carry ordered state revisions and complete compact snapshots. Clients can reconcile a skipped revision directly from that snapshot. They must reconnect and fetch state after disconnection.

Every mutation includes a request identity with the issued epoch and an increasing sequence. Apply and reset also include the snapshot's session, generation, topology epoch and exact source revision. Retries retain the same identity and payload. Different payloads under one identity reject. Results are bounded to 256 records across 32 expiring client epochs. Evicted IDs return `unknown` and never execute again. Epochs expire after ten minutes; clients reconnect before further mutations.

One-shot receipt connections close within two seconds. Closing them does not cancel an admitted direct transaction. Subscriptions have separate ownership and a maximum of eight clients. Each subscription has a 64 KiB pending output budget; slow readers disconnect and obtain a new snapshot on reconnect. Requests fit 64 KiB including the JSON envelope, and one-shot responses fit 1 MiB.

A typical preview uses this sequence:

1. Acquire `config.acquire_preview` with the owner token, request ID and current identities. Wait for its durable baseline marker to become ready.
2. Send `config.preview` with the lease, increasing preview sequence, patch and the lease's original baseline identities. Each update replaces the previous candidate relative to that baseline. The baseline generation remains fixed across preview publications.
3. Renew the five-second lease with `config.renew_preview`. Renewal is a mutation with its own request ID. Drain subscription events while the control is active.
4. On Save, freeze the latest admitted sequence with `config.finish_preview(expected_sequence, save)`. Stop sending updates. Finish waits for that exact sequence; failed or superseded sequences cannot finish another candidate.
5. Display applying and saving separately. Query the original request ID after an uncertain reply. A confirmed finish that has entered persistence completes even if the owner disconnects.

Preview publications are limited to 60 per second. The coordinator retains one preparation and one latest replacement. Malformed updates preserve the last valid preview. Other writers receive `busy`. Cancel, owner loss, lease expiry, topology changes and new stable source revisions restore the lease baseline in a fresh generation. Closing the owner while its frozen final sequence is still preparing cancels that unconfirmed finish. Configuration publication and rollback occur at dispatch boundaries.

Cancellation admission closes the lease to updates, renewals and finish requests immediately; rollback follows at the dispatch boundary. Owner loss preserves an already admitted cancellation receipt. A frozen final sequence can still be cancelled while it is preparing. Once finish has confirmed that exact candidate and entered persistence, cancellation cannot undo the write.

Protocol DTOs are in `floaters-ipc::config`. Edits select named schema paths; bindings and output rule arrays replace as a unit. Errors include a stable code, field path, message and source span when available. An app should preserve unsent edits across conflicts, fetch a fresh snapshot, and require explicit reapplication. It should keep controls responsive while receipts, preparation and persistence are pending.

## Verification

`cargo test -p floaters-compositor config::` covers parsing limits, precedence, transaction conflicts, fixed preview baselines, owner loss, final-sequence freezing, request eviction, file echoes, interrupted saves, corrupt records, symlinks and storage deadlines.

`scripts/configuration-smoke.py` exercises real IPC and graphical redraws under isolated headless Cage, records slider receipt and synthetic-input round-trip percentiles, and checks owner loss, rename-over edits and managed saves. `--supervisor` also stops only that isolated compositor to exercise recovery requests and termination. Its metrics are observations of that run, not native hardware latency guarantees. `cargo test -p floaters-compositor outputs::` covers output matching, layout rules and classification, and `config::tests::` the applying stage and every trial path against a fake output backend.
