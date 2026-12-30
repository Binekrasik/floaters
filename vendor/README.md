# Local dependency patches

Cargo patches three crates.io dependencies to the local copies in this directory. Their versions match `Cargo.lock`, and their original registry checksums are listed below.

| Package | Registry SHA-256 | Patch |
| --- | --- | --- |
| `smithay` 0.7.0 | `740cea6927892bc182d5bf70c8f79806c8bc9f68f2fb96e55a30be171b63af98` | [smithay.patch](patches/smithay.patch) |
| `wayland-backend` 0.3.17 | `38a91b4eaddff87b1cd1074985e3713da4af2c49742d1b356b2c01670a67a078` | [wayland-backend.patch](patches/wayland-backend.patch) |
| `naga` 30.0.2 | `fd0dd362bf26c0ffdd143df6da66a25d287e196eff482f117771010b207ad163` | [naga.patch](patches/naga.patch) |

Keep the vendored sources, `.patch` files, and tests in sync whenever updating these dependencies.

## Smithay 0.7.0

- **Hardware cursor fast path.** Adds `DrmCompositor::queue_cursor_position` (with `CursorUpdate`), `refresh_prepared_cursor`, `clear_prepared_cursor`, and `discard_prepared_frame`. Moves or swaps cached cursor-plane buffers (32-entry LRU per compositor) via nonblocking atomic commits without rebuilding the desktop scene, even while a desktop frame is prepared. Clears unused mapped cursor padding. Copies the cursor image rotated on rotated outputs, which upstream leaves without a cursor plane.
- **Async page flips (tearing).** Adds `DrmCompositor::queue_frame_with_tearing` backed by `DrmSurface::page_flip_with_tearing`, falling back to vsync when the driver rejects `DRM_MODE_PAGE_FLIP_ASYNC`.
- **Postponed plane tests.** Adds `FrameFlags::POSTPONE_PLANE_TESTS`, which draws a frame without asking KMS whether planes can show its elements unless the planes keep what they show, and `DrmCompositor::postponed_plane_test`, which tells whether such a test was left out. amdgpu waits for pending flips during these tests. Elements refused this way aren't remembered as failed. A cursor image that only moved doesn't count as a change (`PlaneProperties::needs_no_test_after`); upstream tests again, and a postponed test would take every overlay off its plane.
- **Modes of unused CRTCs.** Doesn't destroy the property blob 0 of a CRTC that had no mode, which failed with a warning at every start.
- **Bounded libinput dispatch.** Adds `LibinputInputBackend::dispatch_new_events`, delivering at most 256 events per batch without blocking.
- **Xwayland and XWM.** Reports an error if Xwayland's display pipe closes before startup completes; flushes XWM clipboard offers immediately; exposes EWMH ping support, root-window ping replies, and client disconnect; exposes the server's process ID through `XWaylandClientData::process_id`, which its CPU scheduling needs; holds weak event-loop handles in XWM callbacks so shutdown releases seat/device sources; converts a new X11 window's geometry with the exact fractional client scale instead of one truncated to a whole number.
- **Session and pointer grabs.** Acknowledges libseat suspension only after input and DRM devices pause. Implicit pointer grabs update target origins during motion. Pointer focus departure deactivates only active constraints (preserving inactive one-shot constraints). Adds `PointerHandle::current_focus_and_origin`, which tells whether a client already knows where a resting pointer is.
- **Viewporter.** Leaves surfaces without a viewport unmarked and installs the fractional-crop commit hook when attaching a viewport to an already-buffered surface.
- **Drag-and-drop offers.** Sends `wl_data_offer.source_actions` only to clients that bound version 3 of the data device manager. Wine binds version 2, and libwayland aborts a client on an event its listener has no handler for.
- **`xdg_toplevel_icon_v1` and SHM hooks.** Returns immediately after posting `immutable` on `set_name`/`add_buffer`, rejects non-positive extents or `scale < 1` with `invalid_buffer`, cleans up SHM destruction hooks on icon destroy and once `set_icon` has handed the pixels to the compositor (Wine destroys an assigned icon's buffers before the icon, which would otherwise be a fatal `no_buffer`), and fixes `ShmBufferUserData::remove_destruction_hook` (`hook.id == hook_id` instead of `!=`).

Run the standalone cursor-copy regression test:

```sh
rustc --edition 2021 --test vendor/smithay-0.7.0/src/backend/drm/compositor/cursor_copy.rs -o /tmp/floaters-cursor-copy-tests
/tmp/floaters-cursor-copy-tests
```

## `wayland-backend` 0.3.17

- Adds `Backend::dispatch_all_clients_bounded` for the Linux Rust backend, bounding per-turn requests and elapsed time, rotating clients after 64 requests, and tracking clients with buffered unread messages so callers re-dispatch without sleeping on epoll.
- Withholds events newer than the version the client bound, for every interface, and logs each kind once per client. A logged event means its sender is missing a version check.

## Naga 30.0.2

- Emits `Offset`, `ArrayStride`, and `MatrixStride` SPIR-V decorations only for types reachable from host-visible globals. Fixes `VUID-StandaloneSpirv-None-10684` on function-local structs such as `thornyui`'s `Varyings` vertex output ([wgpu#7696](https://github.com/gfx-rs/wgpu/issues/7696)).
