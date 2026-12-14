# Local dependency patches

Cargo uses the complete crates.io sources of Smithay 0.7.0, wayland-backend 0.3.17 and Naga 30.0.2 in this directory. Their licenses and package manifests are included. Their versions match the workspace lockfile. The original registry checksums are recorded in the table below for comparison with downloaded packages.

| Package | Registry SHA-256 |
| --- | --- |
| smithay 0.7.0 | `740cea6927892bc182d5bf70c8f79806c8bc9f68f2fb96e55a30be171b63af98` |
| wayland-backend 0.3.17 | `38a91b4eaddff87b1cd1074985e3713da4af2c49742d1b356b2c01670a67a078` |
| naga 30.0.2 | `fd0dd362bf26c0ffdd143df6da66a25d287e196eff482f117771010b207ad163` |

Smithay adds `DrmCompositor::queue_cursor_position`, its `CursorUpdate` result, `DrmCompositor::queue_frame_with_tearing` (backed by `DrmSurface::page_flip_with_tearing`, falling back to vsync when the driver rejects `DRM_MODE_PAGE_FLIP_ASYNC`), and `LibinputInputBackend::dispatch_new_events`. The cursor method moves the assigned cursor plane and, when the cursor image changed but still fits the plane and has memory or shm storage, swaps in a buffer showing the new image, so shape changes need no desktop render. It retains plane ownership and uses the normal atomic flip completion path. It permits cursor updates while a desktop frame is prepared, with kernel flip ownership still enforced. `refresh_prepared_cursor` applies the same image and transformed coordinates to a prepared hardware cursor before KMS submission. Each compositor keeps its 32 most recently used cursor-plane buffers and framebuffers, keyed by element, commit, size and transform, so a shape shown before is reused instead of allocated and copied again. `clear_prepared_cursor` disables a prepared cursor while preserving desktop progress. `discard_prepared_frame` retires a prepared frame and invalidates its damage history. The input method delivers at most 256 events without waiting. The existing calloop interface drains all batches. Cursor uploads clear unused mapped padding.

Xwayland readiness reports an error when its display pipe closes before startup completes. XWM clipboard offers flush immediately so clients receive them without waiting for another X11 event. X11 surfaces expose EWMH ping support and client disconnection. The XWM delivers root-window ping replies with their originating window and timestamp so Floaters can detect hung X11 applications without signalling Xwayland itself.

XWM event and clipboard-transfer callbacks hold weak event-loop handles so shutdown releases native seat and device sources. The libseat notifier acknowledges session suspension after the compositor pauses its input and DRM devices.

Implicit pointer grabs retain their target while accepting updated target origins from motion events. Moving a grabbed window keeps surface coordinates relative to its current position.

Pointer focus departure deactivates only active constraints. Explicit compositor deactivation followed by a pointer leave sends one unlock event; inactive one-shot constraints remain available for activation.

Viewport validation leaves surfaces without a viewport unmarked. Attaching a viewport to an already-buffered surface installs the commit hook that rejects fractional crop sizes without a destination.

`xdg_toplevel_icon_v1` returns immediately after posting `immutable` on `set_name` or `add_buffer` (avoiding a debug panic on mutating an already-bound icon), rejects non-positive buffer extents or scale `< 1` with `invalid_buffer`, and unregisters SHM destruction hooks when the icon resource is destroyed. `ShmBufferUserData::remove_destruction_hook` matches `hook.id == hook_id` (fixing an inverted `!=` check that left hooks registered and falsely killed clients destroying a `wl_buffer` after `xdg_toplevel_icon_v1.destroy`).

wayland-backend adds `Backend::dispatch_all_clients_bounded` for the Linux Rust backend. It limits requests and elapsed time between callbacks, rotates clients after 64 requests, and retains buffered clients between turns. Its result tells the caller when another dispatch must run without waiting for socket readiness. Floaters uses this API in both backends.

Naga's SPIR-V writer emits `Offset`, `ArrayStride` and `MatrixStride` only for types reached by a global with a host-visible layout. Vulkan rejects those decorations on function-local and private memory with `VUID-StandaloneSpirv-None-10684` ([wgpu issue #7696](https://github.com/gfx-rs/wgpu/issues/7696)), which otherwise fires on `thornyui`'s `Varyings` vertex output struct.

The [Smithay](patches/smithay.patch), [wayland-backend](patches/wayland-backend.patch) and [Naga](patches/naga.patch) patches contain the complete source differences against the registry packages. The workspace regression tests exercise buffered draining and ordering, and the Vulkan smoke scripts validate compiled shell shaders through the Vulkan validation layers. These patches are specific to the pinned versions; update the sources, patches and tests together when changing any of these dependencies.

The checked cursor-copy helper has a standalone regression test for source strides, transparent padding and invalid extents:

```sh
rustc --edition 2021 --test vendor/smithay-0.7.0/src/backend/drm/compositor/cursor_copy.rs -o /tmp/floaters-cursor-copy-tests
/tmp/floaters-cursor-copy-tests
```
