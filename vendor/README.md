# Local dependency patches

Cargo uses the complete crates.io sources of Smithay 0.7.0, wayland-backend 0.3.17, Naga 29.0.4, gpui-ce 0.3.0 and gpui_ce_render 0.3.0 in this directory. Their licenses and package manifests are included. Their versions match the workspace lockfile. The original registry checksums are recorded in the table below for comparison with downloaded packages.

| Package | Registry SHA-256 |
| --- | --- |
| smithay 0.7.0 | `740cea6927892bc182d5bf70c8f79806c8bc9f68f2fb96e55a30be171b63af98` |
| wayland-backend 0.3.17 | `38a91b4eaddff87b1cd1074985e3713da4af2c49742d1b356b2c01670a67a078` |
| naga 29.0.4 | `b2bf919621e7975acb27d881bae2fb993e0d45c8e0446e85e6272971e00dc8df` |
| gpui_ce_render 0.3.0 | `3b326f0a39d3ca9c3e40efa3156bf4d371158e1c2281258bb6dafd97a6f321ca` |
| gpui-ce 0.3.0 | `7691a905fc9b283228c14b9b5ca93d002be88e203aa5878746152210b33c8dbf` |

Smithay adds `DrmCompositor::queue_cursor_position`, its `CursorUpdate` result, and `LibinputInputBackend::dispatch_new_events`. The cursor method retains plane ownership and uses the normal atomic flip completion path. It permits position updates while a desktop frame is prepared, with kernel flip ownership still enforced. `refresh_prepared_cursor` updates a prepared hardware cursor from the latest matching image and transformed coordinates before KMS submission. `clear_prepared_cursor` disables a prepared cursor while preserving desktop progress. `discard_prepared_frame` retires a prepared frame and invalidates its damage history. The input method delivers at most 256 events without waiting. The existing calloop interface drains all batches. Cursor uploads clear unused mapped padding.

Xwayland readiness reports an error when its display pipe closes before startup completes. XWM clipboard offers flush immediately so clients receive them without waiting for another X11 event. X11 surfaces expose EWMH ping support and client disconnection. The XWM delivers root-window ping replies with their originating window and timestamp so Floaters can detect hung X11 applications without signalling Xwayland itself.

XWM event and clipboard-transfer callbacks hold weak event-loop handles so shutdown releases native seat and device sources. The libseat notifier acknowledges session suspension after the compositor pauses its input and DRM devices.

Implicit pointer grabs retain their target while accepting updated target origins from motion events. Moving a grabbed window keeps surface coordinates relative to its current position.

Pointer focus departure deactivates only active constraints. Explicit compositor deactivation followed by a pointer leave sends one unlock event; inactive one-shot constraints remain available for activation.

Viewport validation leaves surfaces without a viewport unmarked. Attaching a viewport to an already-buffered surface installs the commit hook that rejects fractional crop sizes without a destination.

wayland-backend adds `Backend::dispatch_all_clients_bounded` for the Linux Rust backend. It limits requests and elapsed time between callbacks, rotates clients after 64 requests, and retains buffered clients between turns. Its result tells the caller when another dispatch must run without waiting for socket readiness. Floaters uses this API in both backends.

Naga's SPIR-V writer emits `Offset`, `ArrayStride` and `MatrixStride` only for types reached by a global with a host-visible layout. Vulkan rejects those decorations on function-local and private memory with `VUID-StandaloneSpirv-None-10684` ([wgpu issue #7696](https://github.com/gfx-rs/wgpu/issues/7696)). A type used both in a buffer and by a local `var` keeps its decorations and still fails, so `gpui_ce_render`'s `shadow_paint` picks its `Bounds` without a local variable. `crates/floaters-shell/tests/gpui_spirv_layout.rs` checks the SPIR-V compiled from GPUI's WGSL without a GPU.

gpui-ce bounds the accessibility action queue of each window at 256 requests. Its AT-SPI callback is the only sender, and it drops the newest request when the queue is full rather than waiting on the D-Bus thread or growing without limit.

gpui-ce hit-tests no hitboxes while the pointer is outside the window, so `.hover()` and `.group_hover()` styles end when it leaves. After a Wayland pointer leave the window still holds the last position inside it, and a new window holds a placeholder position at the origin, so neither position can stand for the pointer. A window starts with the pointer outside unless the platform reports it hovered. Every positional pointer event except file drops marks the pointer inside, and hover styles also update on `MouseExitEvent`. The `hover_styles_need_the_pointer_inside_the_window` test in `src/elements/div.rs` covers these. The crate's lib tests run only from a copy outside the workspace, with the SVG renderer's `gpui_fonts` lines removed, because the published package omits that crate.

The [Smithay](patches/smithay.patch), [wayland-backend](patches/wayland-backend.patch), [Naga](patches/naga.patch), [gpui-ce](patches/gpui-ce.patch) and [gpui_ce_render](patches/gpui_ce_render.patch) patches contain the complete source differences against the registry packages. The workspace regression tests exercise buffered draining, ordering and shader layout. These patches are specific to the pinned versions; update the sources, patches and tests together when changing any of these dependencies.

The checked cursor-copy helper has a standalone regression test for source strides, transparent padding and invalid extents:

```sh
rustc --edition 2021 --test vendor/smithay-0.7.0/src/backend/drm/compositor/cursor_copy.rs -o /tmp/floaters-cursor-copy-tests
/tmp/floaters-cursor-copy-tests
```
