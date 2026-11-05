# Local dependency patches

Cargo uses the complete crates.io sources of Smithay 0.7.0 and wayland-backend 0.3.17 in this directory. Their licenses and package manifests are included. Their versions match the workspace lockfile. The original registry checksums are recorded in the table below for comparison with downloaded packages.

| Package | Registry SHA-256 |
| --- | --- |
| smithay 0.7.0 | `740cea6927892bc182d5bf70c8f79806c8bc9f68f2fb96e55a30be171b63af98` |
| wayland-backend 0.3.17 | `38a91b4eaddff87b1cd1074985e3713da4af2c49742d1b356b2c01670a67a078` |

Smithay adds `DrmCompositor::queue_cursor_position`, its `CursorUpdate` result, and `LibinputInputBackend::dispatch_new_events`. The cursor method retains plane ownership and uses the normal atomic flip completion path. It permits position updates while a desktop frame is prepared, with kernel flip ownership still enforced. `refresh_prepared_cursor` updates a prepared hardware cursor from the latest matching image and transformed coordinates before KMS submission. `clear_prepared_cursor` disables a prepared cursor while preserving desktop progress. `discard_prepared_frame` retires a prepared frame and invalidates its damage history. The input method delivers at most 256 events without waiting. The existing calloop interface drains all batches. Cursor uploads clear unused mapped padding.

Xwayland readiness reports an error when its display pipe closes before startup completes. XWM clipboard offers flush immediately so clients receive them without waiting for another X11 event. X11 surfaces expose EWMH ping support and client disconnection. The XWM delivers root-window ping replies with their originating window and timestamp so Floaters can detect hung X11 applications without signalling Xwayland itself.

XWM event and clipboard-transfer callbacks hold weak event-loop handles so shutdown releases native seat and device sources. The libseat notifier acknowledges session suspension after the compositor pauses its input and DRM devices.

Implicit pointer grabs retain their target while accepting updated target origins from motion events. Moving a grabbed window keeps surface coordinates relative to its current position.

Pointer focus departure deactivates only active constraints. Explicit compositor deactivation followed by a pointer leave sends one unlock event; inactive one-shot constraints remain available for activation.

Viewport validation leaves surfaces without a viewport unmarked. Attaching a viewport to an already-buffered surface installs the commit hook that rejects fractional crop sizes without a destination.

wayland-backend adds `Backend::dispatch_all_clients_bounded` for the Linux Rust backend. It limits requests and elapsed time between callbacks, rotates clients after 64 requests, and retains buffered clients between turns. Its result tells the caller when another dispatch must run without waiting for socket readiness. Floaters uses this API in both backends.

[Smithay patch](patches/smithay.patch) and [wayland-backend patch](patches/wayland-backend.patch) contain the complete source differences against the registry packages. The workspace regression tests exercise buffered draining and ordering. These patches are specific to the pinned versions; update the sources, patches and tests together when changing either dependency.

The checked cursor-copy helper has a standalone regression test for source strides, transparent padding and invalid extents:

```sh
rustc --edition 2021 --test vendor/smithay-0.7.0/src/backend/drm/compositor/cursor_copy.rs -o /tmp/floaters-cursor-copy-tests
/tmp/floaters-cursor-copy-tests
```
