# Window animation reference

Desktop window transitions in
[`animations.rs`](../crates/floaters-compositor/src/animations.rs) use
`cubic-bezier(0.143, 0.737, 0.397, 1)` for geometry and opacity by default.
[Animation preferences](configuration-usage.md) control enablement, duration scale and easing.
The durations in this reference use the default scale of 1. The compositor solves the
curve's x coordinate for elapsed time, then samples its y coordinate for progress.
Sampling runs against `Instant`, independently of the compositor's frame rate.
Settled maximize and restore-from-maximized windows stay opaque. Interrupted animations
retain their current geometry and opacity. Windows 10 capture measurements inform the
durations and scale endpoints.

| Action | Duration | Geometry and opacity |
| --- | ---: | --- |
| Minimize | 167 ms | Fade out with the bottom edge arriving at the taskbar's top edge; width and height ease toward the reference scale endpoint. |
| Restore from minimized | 250 ms | Start above the current taskbar entry with the bottom edge at the taskbar's top edge; geometry and opacity arrive together. |
| Maximize | 300 ms | Most resizing occurs early, followed by a small settling movement. |
| Restore from maximized | 250 ms | Position and size follow the shared curve toward the floating bounds. |

Alt+Tab activation settles the selected window immediately, including restoration from minimized.
The switcher has no opening, dismissal or selection transitions.

Opening uses a 90% centered scale over 167 ms and an 83 ms fade-in. Closing shrinks to 90%
over 120 ms while fading out. Placement changes that neither enter nor leave maximized
placement take 200 ms, including snapping and fullscreen changes. Geometry and opacity
use the same curve, with opening and placement fades completing in 83 ms.
Server decorations leave the client area transparent and paint borders only around the window's outer edges.

## Maximize and restore content

Maximize and restore from maximized request the final client size and placement state
immediately. The client content uses its committed logical size at native scale, anchored
at the animated window's top-left content origin. The animated bounds crop the right and
bottom edges as the window expands or contracts.
When the animated content bounds exceed the committed client layout, the final one-pixel
column and row extend across the exposed right and bottom areas. The corner pixel fills
their intersection. These copies use nearest sampling; the client interior keeps its
normal sampling and native size. Client decoration margins stay outside the sampled edges.
Server title bars and caption buttons paint at the current bounds with their normal sizes.
Pointer coordinates use the same content origin and clipping bounds.
Geometry changes during either transition retain this crop while adjusting to the new bounds over 200 ms.

Client buffers arrive asynchronously. A pending redraw keeps the existing buffer at native
scale until the client commits its final layout, including after the decorations settle.
Ordinary compositor resizes use the same native-size content and edge copies while waiting
for the client. Shrinking crops the old frame; growing extends its right and bottom edges.
Once the client layout matches the requested size, its decoration margins render normally.
Minimize and close retain the clipped content and edge copies when they interrupt either
transition. Restore from maximized uses the shared curve over 250 ms. Minimize and restore
align their taskbar endpoints by the window's bottom edge and ease geometry and opacity together.

## Capture and timing limits

The source is `windows 10 demo.mp4`, SHA-256
`c0fa637934eb4fff2db2ac7908f328a80e3792b5e713f7edbeeefff50f42736e`.
It contains 1855 frames at 1920 by 1080, with a presentation time base of 1/165 second.
The visible guest desktop occupies approximately 1732 by 1080 pixels.
The action order is restore, minimize, restore, maximize, restore from maximized, close, open.

165 fps is the host recording rate. Windows runs in a virtual machine with a separate,
unknown presentation cadence. Animation images commonly remain unchanged for 18 to 42 ms;
maximize contains a hold of about 73 ms. Codec refinement, cursor movement, taskbar changes,
and partial guest repaints also change captured pixels without advancing the window animation.
The host frame count does not establish Windows' refresh rate.

[`window-animation-samples.csv`](window-animation-samples.csv) records distinct observed states
at their capture timestamps. Frame indices start at zero. The timestamps use the file's
presentation time base, so repeated guest images consume elapsed time without adding motion
samples. Opacity estimates fit the white Explorer interior over the unobstructed wallpaper.
Text, shadows, clipped edges and partial repaints are excluded from fitting when visible.
Typical interior-edge uncertainty is a few pixels.

| Action | First changing guest image | Last visible change | Observed span |
| --- | ---: | ---: | ---: |
| First restore | 1.758 s | 1.982 s | 224 ms |
| Minimize | 2.885 s | 3.018 s | 133 ms |
| Second restore | 3.842 s | 4.042 s | 200 ms |
| Maximize | 5.194 s | 5.467 s | 273 ms |
| Restore from maximized | 6.515 s | 6.727 s | 212 ms |

The first changed images already contain substantial animation progress. Duration estimates
allow roughly 33 ms for the missing beginning and round the observed endpoints. The restore
duration uses both restore observations. This allowance is an inference, not a recovered
guest timestamp. The chosen durations are visual estimates with roughly 20 to 40 ms uncertainty
in ordinary delivery. Longer VM stalls can hide additional timing information. The footage
cannot establish exact DWM durations or the guest's original refresh rate.

## Geometry normalization

The measured floating window is approximately `[349, 120, 1061, 802]`, expressed as x, y, width,
height in capture pixels. Its taskbar button is approximately `[666, 1026, 66, 54]`.
Scale endpoints are normalized against these bounds, then applied to each compositor
window's own bounds and taskbar button on its output.

Minimize moves horizontally to the taskbar entry and vertically until the window's bottom
edge reaches the taskbar's top edge. Width and height end at fractions `0.48` and `0.49`
of the distance toward the taskbar entry's size, independently of travel distance.
The invisible restore origin aligns horizontally with the current taskbar entry and uses
size progress `[0.22, 0.21]` against the window's current bounds, with its bottom edge at
the taskbar's top edge. Restore uses the same progress for geometry and opacity.

The first captured maximize image contains an incompletely repainted client interior, so
its incomplete rectangle does not determine window size. No deliberate opacity dip is visible
in the captured maximize states. Maximize and restore from maximized keep a settled window
opaque and ease an interrupted entrance's opacity toward one.
