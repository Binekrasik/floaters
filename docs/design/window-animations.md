# Window animation reference

Desktop window transitions in [`animation/`](../../apps/compositor/src/animation/mod.rs) use `cubic-bezier(0.143, 0.737, 0.397, 1)` for geometry and opacity by default, evaluated against a monotonic clock (`Instant`) independently of frame rate. Configure enablement, duration scale, and easing in [configuration.md](../guide/configuration.md#animations-and-decorations).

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
| Workspace switch | 300 ms | Slide the workspaces sideways along the shared curve; set by `WORKSPACE_SWITCH_DURATION` in [`animation/workspaces.rs`](../../apps/compositor/src/animation/workspaces.rs) |
| Overview open / close | 300 ms | Move windows between their places and their cards; the strip rises from the bottom edge, and the shell's panels fade in the first third |
| Overview press | 110 ms, then a spring | Shrink a card or workspace by 4%, shared with Alt+Tab in `floaters_ui::press` |
| Overview card picked up / flying back / landing | 150 / 250 / 200 ms | Shrink the card to its window at the size of a miniature under the pointer; its position follows the pointer directly. A finger picks it up after resting on it for 400 ms, whatever the duration scale |
| Overview cards rearranging | 200 ms | Shared curve for card geometry |
| Overview workspace appearing / disappearing | 350 / 250 ms | Slide up from below the bottom edge at full size and opacity, 3% past its place and back; the same backwards on the way out. The outline of the current workspace moves to a new one only after that has settled, and a workspace leaves only after the outline has; the others close up when it is nearly gone. Both have curves of their own instead of the shared one. A window dropped on the add button settles over the same 350 ms |
| Overview workspace carried / flying back or landing | 150 / 250 ms | Shrink to 90% under the pointer; the others make room in 200 ms along the shared curve |
| Overview button turning into a workspace | 200 ms | Widen from the button to a miniature while fading over; back in 250 ms when nothing takes it |
| Alt+Tab activation | 0 ms | Immediate settlement (including restoring minimized windows) |

Wayland popups, X11 menus, tooltips, notifications, shell layers, and recovery prompts do not use window animations. Animation timers stop when no transitions are active.

## Gestures

A three-finger swipe doesn't start an animation. The workspace slide and the overview each have one position, and both drawing and hit testing read it. While fingers hold it they set it directly, one touch event at a time, and no timer runs. When they lift, the same position glides to its target along the shared curve in the duration above. Touching again takes hold of it wherever it is.

- **Axis.** The first 8 touchpad units or 12 logical pixels decide between sideways and vertical. The position starts moving from there, so nothing jumps.
- **Distance.** A workspace is 400 of libinput's unaccelerated units on a touchpad and the output's width on a touchscreen. The overview is 300 units, or 35% of the output's height.
- **Release.** The position is projected 150 ms ahead at the fingers' speed over the last 100 ms. The slide goes to the nearest workspace of that, at most one away, and the overview to the nearer of open and closed.
- **Ends.** A swipe past the last workspace shows the one it would create. Where none can be created, the view resists instead.

### The overview's canvas

The view over the cards is a point of the plane and a magnification, in [`overlays/overview/canvas.rs`](../../apps/compositor/src/overlays/overview/canvas.rs). What drags it sets both directly, so what the fingers touch stays under them.

- **Throw.** Let go, it keeps the speed of the last 100 ms and slows down by friction of 3.2 per second, so it travels its speed divided by that. Fingers that rest for 60 ms before they lift leave it where it is.
- **Limits.** The middle of the output stays over the circle of cards. Fingers pull it past that by up to 15% of the output's height, against growing resistance, and a critically damped spring of 15 per second brings it back. The same goes for the smallest and the largest zoom. Zooming out, the limits close in until all cards are in view.
- **Wheel.** A notch zooms by 1.2 around the pointer, on the same spring. More notches add up without a jump, as the spring keeps its speed.
- **Sharpness.** The cards' titles and outlines are painted again for every frame of a zoom, at the size they show at. A frame paints up to 16 titles that only changed their size, those painted longest ago first, so with more of them in view some are stretched for a frame or more. An outline is painted as one corner, which is mirrored, and stretched between the corners.
- **Strip.** It sinks with the distance the canvas is dragged and is tucked away, except for its top 22 pixels, after 120. It comes back on the same spring when the canvas has less than 40 pixels to go.

With animations disabled, everything still follows the fingers and then jumps to its target, and a thrown canvas stays where it was let go.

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
