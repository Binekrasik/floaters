# Compositor configuration

Floaters reads UTF-8 TOML from `$XDG_CONFIG_HOME/floaters/config.toml` (or `~/.config/floaters/config.toml`). Pass `--config PATH` to select another file, or `--safe-mode` to boot with compiled safe defaults and ignore file and launch overrides.

If the file is missing at startup, Floaters writes a commented default template with `schema_version = 1` and reads it (`--safe-mode` writes nothing). Deleting the file during a session keeps the active settings and reports `source_missing`.

## Example

```toml
schema_version = 1

[animations]
enabled = true
duration_scale = 1.0
curve = [0.143, 0.737, 0.397, 1.0]

[layer_blur]
enabled = true
namespaces = ["floaters-taskbar", "floaters-launcher", "floaters-menu", "floaters-picker", "floaters-layouts", "floaters-volume", "floaters-sound"]
size = 12.0
passes = 3
saturation = 1.0
contrast = 1.0
color_bias = [0.0, 0.0, 0.0]

[decorations]
title_active = [0.14117648, 0.14117648, 0.14117648, 1.0]
title_inactive = [0.14117648, 0.14117648, 0.14117648, 1.0]
border_active = [0.2, 0.2, 0.2, 1.0]
border_inactive = [0.2, 0.2, 0.2, 1.0]
```

## Validation and precedence

- Every document requires `schema_version = 1`. Missing fields use defaults.
- Unknown keys, duplicate keys, unsupported versions, non-finite numbers, and out-of-range values reject the entire document.
- Limits: 64 KiB file size, 256 KiB expanded size, 16 nesting levels. No includes, substitutions, or executable values.
- Explicit `--pointer-accel`, `--pointer-speed`, and `--max-refresh-rate` CLI flags lock those fields for the session; cursor environment variables lock cursor defaults. Patching a locked field returns `locked_by_launch_option`.
- Pointer, cursor, decoration-dimension, and keybinding fields are validated by the parser but currently gated as `unsupported` for live changes. Query `floatersctl config capabilities` and `floatersctl config outputs` for live capability gates.
- `Ctrl+Alt+Shift+Backspace` reverts an active display trial, or cancels any preview and resets policy settings to safe defaults (suspending automatic file reloads for that process).

## Animations and decorations

All animation and decoration color fields reload live:

- **Colors** (`[decorations]`): Four floats in `[0.0, 1.0]`. `title_*` fill the title bar and need opaque alpha `1.0`; `border_*` color the outline drawn over the window's outermost pixels and may be translucent. The defaults are ThornyUI's dark title bar and a solid `#333333` outline. Maximized and fullscreen windows have no outline.
- **Animations** (`[animations]`): `duration_scale` is in `[0.0, 2.0]` (`0.0` disables transitions; effective duration caps at 600 ms). It also scales workspace switches and the overview. `curve` takes four cubic-bezier control points in `[0.0, 1.0]`; workspaces that slide in and out of the overview's strip keep a curve of their own. Changing animation settings finishes running transitions immediately.

## Layer blur

`[layer_blur]` filters content behind mapped layer-shell surfaces whose namespace matches an entry in `namespaces` (up to 64 entries, 1 to 128 bytes each, no control characters). The tiling indicator, Alt+Tab switcher and workspace overview use the same filter settings whenever `enabled = true`, regardless of `namespaces`.

- **`size` (`1`..`32`) and `passes` (`1`..`8`).** Sets blur strength (`passes` horizontal and vertical 5-tap Gaussian passes with `size / 2` physical-pixel tap spacing, about 10.4 px standard deviation at defaults). Computed on an output-locked downsampled grid so moving surfaces do not shimmer.
- **Color tuning.** `saturation` and `contrast` range from `0.0` to `2.0` (`1.0` neutral); `color_bias` adds `[R, G, B]` in `[-1.0, 1.0]` before clamping to `[0, 1]`.
- **Per-surface control.** Surfaces can declare rounded blur regions or disable blur via `floaters-shell-surface-v1`. Fully occluded blur regions run no filter and do not block direct scanout.
- **Damage and scanout.** Only frames whose damage intersects a blur region's sample area (region plus filter margin, 37 px at defaults and at most 167 px) run the blur. Elements intersecting a sample area cannot use direct scanout or overlay planes (hardware cursors remain unaffected).
- **Load suspension.** On DRM and headless outputs, 8 consecutive frames whose GPU completion exceeds 75% of a refresh interval suspend live blur and floating drop shadows on that output. Blurred surfaces switch to cached backdrop captures (updated at most every 300 ms with a 150 ms crossfade). Live blur returns once no frame exceeds 50% of the interval for 2 seconds (backing off up to 32 seconds on repeated slowdowns).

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

### Rules and layout

- Up to 32 rules. A rule matches by exact identity, or by `(make, model, serial)` across connectors when the EDID serial is unique among connected monitors. Ambiguous matches reject with `ambiguous_output`. Disconnected rules remain stored.
- `policy`: `preferred` (each monitor's preferred mode) or `max_refresh_rate` (fastest refresh at preferred size and scan type). Omit `mode` on a rule to use `policy`.
- `mode`: Mode ID from `floatersctl config outputs` (timing digest on DRM, `WIDTHxHEIGHT@MILLIHERTZ` on headless).
- `position`: `[x, y]` in logical pixels (`-32768`..`32767`). Outputs without rules are placed to the right of the rightmost enabled output, top-aligned.
- `scale`: A multiple of 1/120 from `1` to `3` that divides the mode, less its overscan, into whole logical pixels (`out_of_range` otherwise). A 1920x1080 mode takes `1.2`, `1.25`, `4/3`, `1.5`, `1.6`, `5/3`, `1.875`, `2`, `2.4`, `2.5`, `8/3` or `3`; 2560x1440 takes `1.25` or `1.6` but not `1.5`. Clients get the exact scale through `wp_fractional_scale_v1` and the rounded-up one through `wl_output.scale` and `wl_surface.preferred_buffer_scale`. X11 clients see the desktop in physical pixels of the largest output scale: Xwayland's outputs, window geometry and `_NET_WORKAREA` are logical coordinates times that scale, and `Xft.dpi` (`Xft/DPI` in XSETTINGS) and the X cursor size grow with it. Toolkits that follow the DPI scale their text; other X11 apps draw at 1x. Either way the buffer is drawn 1:1 on outputs of that scale and downscaled on the others. Scaled outputs draw the cursor with the scene instead of on the cursor plane, using the cursor theme's image nearest the scaled size at its own pixel size, so it stays sharp.
- `transform`: `normal`, `90`, `180`, or `270` (counter-clockwise). Rotated DRM outputs composite every frame without direct scanout or overlay planes. The cursor stays on its hardware plane.
- `overscan`: `0`..`10` percent inset on every edge. Shrinks the desktop area and keeps the pointer inside it.
- `vrr`: Enables CRTC `VRR_ENABLED` on VRR-capable connectors (frame scheduling keeps fixed-refresh deadlines so VRR waits for late frames). Temporarily disabled during modesets and re-enabled 1 second after the first frame.
- `color_profile`: Absolute path to an ICC profile (up to 4 MiB). Loads its `vcgt` gamma calibration curves into the CRTC legacy gamma table; omitting it loads a linear ramp. `config.outputs` lists up to 64 profiles found in `$XDG_DATA_HOME/icc`, `/usr/local/share/color/icc`, and `/usr/share/color/icc`.
- **Layout validity.** At least 1 and at most 16 enabled outputs, no overlaps, and every enabled output must share at least 64 logical pixels of edge with another (`invalid_layout` otherwise). `primary` must be enabled and at `[0, 0]` (`invalid_primary` otherwise).
- **Laptop lid.** A closed lid turns built-in screens off without changing these settings, even when none stays on; see [desktop.md](desktop.md#closing-a-laptops-lid).

### Live vs. confirmed display trials

`config.outputs` classifies each setting per backend as `live`, `confirm`, or `unsupported`:

- **Live (DRM and headless):** `position` and `primary`. Windows on a moved output move with it; grabs cancel and the pointer clamps to the nearest valid point.
- **Confirm (DRM and headless):** `enabled`, `mode`, `scale`, `transform`, `overscan`, `vrr`, and `color_profile`.
- **Nested backend:** All output settings are `unsupported`.

Risky (`confirm`) changes write a recovery marker, apply the new plan (running `TEST_ONLY` atomic commits per changed output on DRM first), and start a 15-second trial with a compositor-drawn **"Keep these display settings?"** card on every enabled output.

- **Confirm:** Click **Keep changes** or press `Enter`.
- **Revert:** Click **Revert**, press `Escape` or `Ctrl+Alt+Shift+Backspace`, wait for the countdown, disconnect the owning IPC subscription, or trigger hotplug / a new config file revision.
- Startup config applies without a trial because it was confirmed when saved. Previews cannot make `confirm` changes.

## Keyboard layouts

```toml
[keyboard]
layouts = ["us", "cz(qwerty)"]
model = "pc105"
options = "ctrl:nocaps,compose:ralt"
```

- `layouts`: 1 to 4 XKB layouts (`layout` or `layout(variant)`). Unset fields fall back to `XKB_DEFAULT_*`, then `/etc/vconsole.conf`, then `/etc/X11/xorg.conf.d/00-keyboard.conf`.
- Validation compiles the keymap against installed XKB data; unknown layouts or variants reject the document.
- All three fields reload live, rebuild and send the keymap to clients, select the first layout, and reset the `Super+Space` MRU order.

## Session lock

```toml
[lock]
command = ["swaylock", "--color", "102030"]
```

- `command`: The lock screen for `Super+L`, `loginctl lock-session` and suspend, as a program and up to 31 arguments of at most 1024 bytes. A change applies the next time Floaters starts a lock screen, also while the session is locked.
- The program must be an `ext-session-lock-v1` client. It inherits its connection through `WAYLAND_SOCKET`, so a wrapper script has to `exec` it, and it must not fork into the background.
- The default is `["hyprlock"]`, which reads your `hypr/hyprlock.conf`.

See [what unlocks a session](desktop.md#session-lock).

## Stylus

```toml
[stylus.acceleration]
enabled = false
threshold = 240.0
floor = 30.0
min_gain = 0.7
smoothing_ms = 10.0
```

When enabled, artist-mode stylus motion slows smoothly below `threshold` logical px/s down to `min_gain` at `floor` px/s (with exponential speed smoothing over `smoothing_ms`, `0` to disable smoothing). Bounds: `threshold` in `[1, 10000]`, `floor` in `[0, threshold)`, `min_gain` in `[0.1, 1.0]`, `smoothing_ms` in `[0, 100]`.

The cursor returns directly under the pen when entering proximity and catches up smoothly near output edges so pen and cursor reach the edge together. All five fields apply live from the next stylus event.

Tablets map onto the bounding box of all enabled outputs unless udev `WL_OUTPUT` binds them to one output. OpenTabletDriver reads output layout once at daemon startup, so restart its daemon after changing monitor arrangement.

## File reload, persistence, and recovery

- **Watching.** Watches the config file, its directory, and the parent directory with 50 ms debounce (250 ms max) plus a 2-second digest fallback. Use rename-over saves for atomic multi-field edits.
- **Quarantine.** Rejected file digests stay quarantined until the bytes change or an explicit IPC transaction retries them.
- **Managed saves.** Preserve comments and formatting via a mode-0600 temp file, `fsync`, revision check, rename, and directory sync, keeping `.floaters-source-backup.toml` beside the file. Symlinks and newer schema versions require a manual save (`manual_save_required`).
- **Recovery records.** Stored checksummed under `$XDG_STATE_HOME/floaters/<source-path-digest>/` (or `~/.local/state/floaters/...`). Unfinished trials or previews roll back to the last durable baseline on restart; session-only changes (`save = false`) never become a startup baseline.
- **Durability states.** Runtime activation and disk durability are tracked separately (`active_generation`, `confirmed_generation`, `persisted_revision`, `durability`). A failed save keeps the candidate running (`active_not_saved`); a failure after rename reports `durability_uncertain`.
- **Supervisor.** Starts before GPU initialization. After 2 seconds without event-loop progress, reverts an active display trial or preview and logs a warning; confirmed settings stay. Terminates the compositor after 5 seconds. Time the supervisor itself spends stopped, such as while the session is frozen for suspend, does not count. It performs no DRM operations and does not restart the session.

## Command-line client

Configuration commands use IPC version 2 on the owner-only Unix socket:

```sh
floatersctl config get
floatersctl config capabilities
floatersctl config outputs
floatersctl config validate ./preferences.toml
floatersctl config patch '{"animations.duration_scale":1.5}'
floatersctl config apply ./preferences.toml --save
floatersctl config reset --save
floatersctl config status EPOCH SEQUENCE
```

Mutations omit persistence unless `--save` is passed. `floatersctl` keeps its subscription open until the transaction finishes (or 30 seconds elapse) so display trials stay alive while you confirm on screen.

## Settings client workflow

Settings apps (such as `floaters-display-settings`) run IPC off the UI thread using DTOs in `floaters-ipc::config`:

1. Open a persistent `config.subscribe` connection to receive an owner token, an expiring client epoch (10-minute lifetime), and an initial compact snapshot. Use `config.get` for full source text.
2. Include the issued epoch and an increasing sequence in every mutation; `apply` and `reset` also include `session_id`, `generation`, `topology_epoch`, and `source_revision`.
3. For live slider previews: call `config.acquire_preview`, send `config.preview` updates (capped at 60/s, replacing relative to the fixed baseline), renew the 5-second lease with `config.renew_preview`, and freeze the final candidate with `config.finish_preview(expected_sequence, save)`.
4. Handle `busy` and conflicts by reloading the snapshot and preserving unsent edits. Query `config.status` after uncertain replies rather than re-sending under a new ID.

Limits: 64 KiB max request, 1 MiB max one-shot response, 2-second one-shot timeout, up to 8 subscriptions (64 KiB output budget each), 256 cached request results across 32 client epochs.

## Verification

- Unit tests: `cargo test -p floaters-compositor config::` and `cargo test -p floaters-compositor outputs::`.
- Smoke tests: `tests/smoke/outputs/configuration.py` (with optional `--supervisor`) and `tests/smoke/outputs/output_config.py`.
