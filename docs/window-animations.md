# Window animation reference

Desktop window transitions in [`animations.rs`](../crates/floaters-compositor/src/animations.rs) use `cubic-bezier(0.143, 0.737, 0.397, 1)` for geometry and opacity by default, evaluated against a monotonic clock (`Instant`) independently of frame rate. Configure enablement, duration scale, and easing in [configuration-usage.md](configuration-usage.md#animations-and-decorations).

## Default durations and behavior

All durations below assume `duration_scale = 1.0`. Interrupted transitions continue from their current visual geometry and opacity.

| Action | Duration | Behavior |
| --- | ---: | --- |
| Open | 167 ms | Scale up from 90% centered with an 83 ms fade-in |
| Close | 120 ms | Shrink to 90% centered while fading out (retains last content and stacking until done) |
| Minimize | 167 ms | Fade out toward the window's taskbar button; bottom edge meets the taskbar's top edge |
| Restore from minimized | 250 ms | Emerge above the taskbar button with geometry and opacity arriving together |
| Maximize | 300 ms | Stay opaque; most resizing occurs early, then settles |
| Restore from maximized | 250 ms | Stay opaque; return to floating bounds along the shared curve |
| Snap / fullscreen | 200 ms | Shared curve for geometry, 83 ms fade if opacity changes |
| Tile swap, or a dragged tile returning | 200 ms | Shared curve for geometry |
| Alt+Tab activation | 0 ms | Immediate settlement (including restoring minimized windows) |

Wayland popups, X11 menus, tooltips, notifications, shell layers, and recovery prompts do not use window animations. Animation timers stop when no transitions are active.

## Maximize, restore, and resize content handling

Maximize and restore from maximized request the final client size immediately. While waiting for the client to commit its new buffer:

- Committed client content stays at native scale, anchored at the animated window's top-left content corner.
- Shrinking crops the right and bottom edges; growing repeats the last one-pixel column, row, and corner (nearest sampling) across exposed space while the interior stays unstretched.
- Server title bars and caption buttons follow the animated bounds at normal size; pointer hit testing matches the animated geometry.
- Ordinary interactive resizes use the same crop and edge-extension behavior until the client commits the requested size.

## Windows 10 reference capture

Durations and minimize/restore scale endpoints were estimated from `windows 10 demo.mp4` (SHA-256 `c0fa637934eb4fff2db2ac7908f328a80e3792b5e713f7edbeeefff50f42736e`, 1855 frames at 1920x1080, 1/165 s time base, guest desktop ~1732x1080). Raw samples are in [window-animation-samples.csv](window-animation-samples.csv).

| Action | First change | Last change | Observed span |
| --- | ---: | ---: | ---: |
| First restore | 1.758 s | 1.982 s | 224 ms |
| Minimize | 2.885 s | 3.018 s | 133 ms |
| Second restore | 3.842 s | 4.042 s | 200 ms |
| Maximize | 5.194 s | 5.467 s | 273 ms |
| Restore from maximized | 6.515 s | 6.727 s | 212 ms |

Because the host recorded a VM whose guest presentation cadence is unknown (held frames of 18 to 42 ms, up to 73 ms during maximize), the chosen durations add roughly 33 ms for the unobserved start and have about 20 to 40 ms uncertainty.

### Geometry normalization

In the capture, the floating window is `[349, 120, 1061, 802]` and its taskbar button is `[666, 1026, 66, 54]` (`[x, y, w, h]`). Normalized against each window's own bounds and taskbar entry:

- **Minimize** shrinks width and height to `0.48` and `0.49` of the distance toward the taskbar entry size, stopping when the window's bottom edge hits the taskbar's top edge.
- **Restore** starts above the taskbar entry with size progress `[0.22, 0.21]` from the taskbar size toward the window's bounds, easing geometry and opacity together.
