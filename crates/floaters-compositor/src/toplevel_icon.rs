//! `xdg_toplevel_icon_manager_v1` / `xdg_toplevel_icon_v1`: client-supplied window icons.
//!
//! Uses Smithay's [`XdgToplevelIconManager`] for protocol validation and buffer-destruction hooks,
//! and snapshots any attached square `wl_shm` buffer into a private per-session PNG cache on
//! `set_icon` so `floaters-shell` can render the icon in the taskbar, hover picker and window
//! switcher even after the client destroys its icon resource and buffers.
use crate::protocol::State;
use sha2::{Digest, Sha256};
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        wayland_server::{
            DisplayHandle,
            protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
        },
    },
    wayland::{
        compositor::{Cacheable, with_states},
        shm::{BufferData, with_buffer_contents},
        xdg_toplevel_icon::{
            ToplevelIconCachedState, XdgToplevelIconHandler, XdgToplevelIconManager,
        },
    },
};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Write,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
};

/// Preferred logical icon sizes advertised to clients on bind.
const PREFERRED_SIZES: [i32; 6] = [16, 24, 32, 48, 64, 128];
/// Target physical pixel edge preferred when selecting among multiple client-provided icon sizes.
const TARGET_ICON_SIZE: i32 = 64;
/// Largest pixel edge decoded into a cached PNG to keep memory and disk usage bounded.
const MAX_ICON_SIZE: i32 = 512;
/// Maximum number of distinct cached icon files kept per session.
const MAX_CACHED_ICONS: usize = 128;
/// Maximum UTF-8 character count retained from an application-supplied icon name.
const MAX_ICON_NAME_CHARS: usize = 256;

/// Advertises `xdg_toplevel_icon_manager_v1` v1 with preferred icon sizes.
pub(crate) fn init(display: &DisplayHandle) {
    let mut manager = XdgToplevelIconManager::new::<State>(display);
    for size in PREFERRED_SIZES {
        manager.add_icon_size(size);
    }
}

/// Resolved icon metadata exposed to IPC and shell chrome.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct WindowIcon {
    /// Theme icon name supplied by `xdg_toplevel_icon_v1.set_name`.
    pub(crate) name: Option<String>,
    /// Absolute path to a cached PNG decoded from `xdg_toplevel_icon_v1.add_buffer`.
    pub(crate) path: Option<String>,
}

/// Double-buffered resolved icon stored on a toplevel's `wl_surface`.
#[derive(Clone, Debug, Default)]
struct ResolvedIconCachedState {
    icon: WindowIcon,
    dirty: bool,
}

impl Cacheable for ResolvedIconCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        let dirty = std::mem::take(&mut self.dirty);
        Self {
            icon: self.icon.clone(),
            dirty,
        }
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        let dirty = self.dirty || into.dirty;
        *into = Self {
            icon: self.icon,
            dirty,
        };
    }
}

/// Returns whether a new icon was committed on `surface` since the last check.
pub(crate) fn take_icon_changed(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        let mut guard = states.cached_state.get::<ResolvedIconCachedState>();
        std::mem::take(&mut guard.current().dirty)
    })
}

/// Returns the committed `xdg_toplevel_icon_v1` metadata for `surface`, if any.
pub(crate) fn window_icon(surface: &WlSurface) -> WindowIcon {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<ResolvedIconCachedState>()
            .current()
            .icon
            .clone()
    })
}

/// Per-session content-addressed PNG cache for decoded `xdg_toplevel_icon_v1` pixel buffers.
#[derive(Default)]
pub(crate) struct ToplevelIconCache {
    dir: Option<PathBuf>,
    entries: HashMap<[u8; 16], PathBuf>,
    order: VecDeque<[u8; 16]>,
    next_temp: u64,
}

impl ToplevelIconCache {
    fn ensure_dir(&mut self) -> Option<&PathBuf> {
        if self.dir.is_none() {
            let base = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|path| !path.is_empty())
                .map_or_else(std::env::temp_dir, PathBuf::from);
            let dir = base
                .join("floaters")
                .join(format!("icons-{}", std::process::id()));
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            if let Err(error) = builder.create(&dir) {
                tracing::warn!(?error, path = %dir.display(), "create toplevel icon cache dir");
                return None;
            }
            self.dir = Some(dir);
        }
        self.dir.as_ref()
    }

    fn store_png(&mut self, png: &[u8]) -> Option<String> {
        let digest = Sha256::digest(png);
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest[..16]);
        if let Some(existing) = self.entries.get(&key)
            && existing.is_file()
        {
            return existing.to_str().map(ToOwned::to_owned);
        }
        let dir = self.ensure_dir()?.clone();
        while self.order.len() >= MAX_CACHED_ICONS {
            if let Some(oldest) = self.order.pop_front()
                && let Some(path) = self.entries.remove(&oldest)
            {
                let _ = fs::remove_file(path);
            }
        }
        let hex = hex_16(&key);
        let final_path = dir.join(format!("{hex}.png"));
        let temp_id = self.next_temp;
        self.next_temp = self.next_temp.wrapping_add(1);
        let temp_path = dir.join(format!(".{hex}.{temp_id}.tmp"));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&temp_path)?;
            file.write_all(png)?;
            file.flush()?;
            fs::rename(&temp_path, &final_path)?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            tracing::warn!(?error, path = %final_path.display(), "write toplevel icon PNG");
            return None;
        }
        self.entries.insert(key, final_path.clone());
        self.order.push_back(key);
        final_path.to_str().map(ToOwned::to_owned)
    }
}

impl Drop for ToplevelIconCache {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn hex_16(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

impl XdgToplevelIconHandler for State {
    fn set_icon(&mut self, _toplevel: XdgToplevel, wl_surface: WlSurface) {
        let (name, png) = with_states(&wl_surface, |states| {
            let mut guard = states.cached_state.get::<ToplevelIconCachedState>();
            let pending = guard.pending();
            let name = pending.icon_name().and_then(|raw| {
                let sanitized: String = raw
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(MAX_ICON_NAME_CHARS)
                    .collect();
                (!sanitized.is_empty()).then_some(sanitized)
            });
            let png = pick_best_buffer(pending.buffers()).and_then(encode_shm_icon_png);
            (name, png)
        });
        let path = png.and_then(|bytes| self.toplevel_icons.store_png(&bytes));
        with_states(&wl_surface, |states| {
            let mut guard = states.cached_state.get::<ResolvedIconCachedState>();
            let pending = guard.pending();
            pending.icon = WindowIcon { name, path };
            pending.dirty = true;
        });
        self.mark_ipc_dirty();
    }
}

/// Chooses the sharpest valid square SHM buffer up to [`MAX_ICON_SIZE`]: the smallest one covering
/// [`TARGET_ICON_SIZE`], or the largest available when none covers it.
fn pick_best_buffer(buffers: &[(WlBuffer, i32)]) -> Option<&WlBuffer> {
    let mut best_covering: Option<(i32, &WlBuffer)> = None;
    let mut best_smaller: Option<(i32, &WlBuffer)> = None;
    for (buffer, _scale) in buffers {
        let Ok(spec) = with_buffer_contents(buffer, |_, _, spec| spec) else {
            continue;
        };
        let side = spec.width;
        if side <= 0 || side != spec.height || side > MAX_ICON_SIZE {
            continue;
        }
        if !matches!(
            spec.format,
            wl_shm::Format::Argb8888
                | wl_shm::Format::Xrgb8888
                | wl_shm::Format::Abgr8888
                | wl_shm::Format::Xbgr8888
        ) {
            continue;
        }
        if side >= TARGET_ICON_SIZE {
            if best_covering.is_none_or(|(best, _)| side < best) {
                best_covering = Some((side, buffer));
            }
        } else if best_smaller.is_none_or(|(best, _)| side > best) {
            best_smaller = Some((side, buffer));
        }
    }
    best_covering.or(best_smaller).map(|(_, buffer)| buffer)
}

#[expect(
    unsafe_code,
    reason = "reading client wl_shm pixel rows inside Smithay's SIGBUS-guarded with_buffer_contents callback"
)]
fn encode_shm_icon_png(buffer: &WlBuffer) -> Option<Vec<u8>> {
    let rgba = with_buffer_contents(
        buffer,
        |ptr, pool_len, spec: BufferData| -> Option<(u32, Vec<u8>)> {
            let width = usize::try_from(spec.width).ok()?;
            let height = usize::try_from(spec.height).ok()?;
            if width == 0 || width != height || width > usize::try_from(MAX_ICON_SIZE).ok()? {
                return None;
            }
            let offset = usize::try_from(spec.offset).ok()?;
            let stride = usize::try_from(spec.stride).ok()?;
            let row_bytes = width.checked_mul(4)?;
            if stride < row_bytes {
                return None;
            }
            let required = height
                .checked_sub(1)?
                .checked_mul(stride)?
                .checked_add(row_bytes)?
                .checked_add(offset)?;
            if required > pool_len {
                return None;
            }
            let mut pixels = vec![0u8; width.checked_mul(height)?.checked_mul(4)?];
            for y in 0..height {
                let src_offset = offset + y * stride;
                // SAFETY: `src_offset <= required <= pool_len` stays within the mapped SHM pool.
                let row_ptr = unsafe { ptr.add(src_offset) };
                // SAFETY: `src_offset + row_bytes <= required <= pool_len` lies inside the mapped
                // SHM pool guarded by Smithay's SIGBUS handler.
                let src_row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                let dst_row = &mut pixels[y * row_bytes..(y + 1) * row_bytes];
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    match spec.format {
                        wl_shm::Format::Argb8888 => {
                            let a = src[3];
                            dst[0] = src[2].min(a);
                            dst[1] = src[1].min(a);
                            dst[2] = src[0].min(a);
                            dst[3] = a;
                        }
                        wl_shm::Format::Xrgb8888 => {
                            dst[0] = src[2];
                            dst[1] = src[1];
                            dst[2] = src[0];
                            dst[3] = 255;
                        }
                        wl_shm::Format::Abgr8888 => {
                            let a = src[3];
                            dst[0] = src[0].min(a);
                            dst[1] = src[1].min(a);
                            dst[2] = src[2].min(a);
                            dst[3] = a;
                        }
                        wl_shm::Format::Xbgr8888 => {
                            dst[0] = src[0];
                            dst[1] = src[1];
                            dst[2] = src[2];
                            dst[3] = 255;
                        }
                        _ => return None,
                    }
                }
            }
            Some((u32::try_from(width).ok()?, pixels))
        },
    )
    .ok()??;

    let size = resvg::tiny_skia::IntSize::from_wh(rgba.0, rgba.0)?;
    let pixmap = resvg::tiny_skia::Pixmap::from_vec(rgba.1, size)?;
    pixmap.encode_png().ok()
}
