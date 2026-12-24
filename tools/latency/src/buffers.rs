//! Response DMA-BUF buffers, allocated the way a fullscreen game's swapchain is.
//!
//! Buffers are XRGB8888 DMA-BUFs from GBM, cleared once on the GPU and never written again, so a
//! response costs the client no rendering and the compositor never waits for a client fence.
use crate::COLORS;
use anyhow::{Context, Result, ensure};
use floaters_vulkan::VulkanRenderer;
use smithay::{
    backend::{
        allocator::{
            Allocator, Buffer, Format, Fourcc, Modifier,
            dmabuf::{AsDmabuf, Dmabuf},
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{DrmNode, NodeType},
        renderer::{Color32F, Frame, Renderer},
    },
    utils::{Rectangle, Transform},
};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::FileExt,
};

/// Opaque, so the compositor can skip everything below a fullscreen buffer.
pub const FORMAT: Fourcc = Fourcc::Xrgb8888;
/// Bytes of one `format_table` entry: format, padding and modifier.
const TABLE_ENTRY: usize = 16;
/// Larger tables than any driver advertises are refused rather than allocated.
const MAX_TABLE: usize = 1024 * 1024;

/// One preference tranche of DMA-BUF feedback, reduced to the modifiers of [`FORMAT`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tranche {
    /// Whether this tranche carries the `Scanout` preference flag.
    pub scanout: bool,
    /// Modifiers advertised for [`FORMAT`] in this tranche.
    pub modifiers: Vec<u64>,
}

/// The modifiers to allocate with: those KMS planes can show once the compositor names them, and
/// otherwise everything it can import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preference {
    /// Whether `modifiers` came from a scanout tranche.
    pub scanout: bool,
    /// Ordered modifiers to offer to GBM.
    pub modifiers: Vec<u64>,
}

impl Preference {
    /// Returns `None` when no tranche offers [`FORMAT`].
    pub fn select(tranches: &[Tranche]) -> Option<Self> {
        let usable = |tranche: &&Tranche| !tranche.modifiers.is_empty();
        if let Some(tranche) = tranches
            .iter()
            .filter(usable)
            .find(|tranche| tranche.scanout)
        {
            return Some(Self {
                scanout: true,
                modifiers: tranche.modifiers.clone(),
            });
        }
        let mut modifiers: Vec<_> = tranches
            .iter()
            .flat_map(|tranche| tranche.modifiers.iter().copied())
            .collect();
        modifiers.sort_unstable();
        modifiers.dedup();
        (!modifiers.is_empty()).then_some(Self {
            scanout: false,
            modifiers,
        })
    }
}

/// Reads a `format_table` file of `size` bytes into (fourcc, modifier) pairs.
///
/// # Errors
/// Returns an error if `size` is invalid or reading fails.
pub fn read_format_table(file: &File, size: u32) -> Result<Vec<(u32, u64)>> {
    let size = usize::try_from(size)?;
    ensure!(
        size <= MAX_TABLE && size.is_multiple_of(TABLE_ENTRY),
        "DMA-BUF format table has an invalid size of {size} bytes"
    );
    let mut bytes = vec![0; size];
    file.read_exact_at(&mut bytes, 0)
        .context("read DMA-BUF format table")?;
    Ok(bytes
        .as_chunks::<TABLE_ENTRY>()
        .0
        .iter()
        .map(|entry| {
            let [a, b, c, d, _, _, _, _, modifier @ ..] = *entry;
            (
                u32::from_ne_bytes([a, b, c, d]),
                u64::from_ne_bytes(modifier),
            )
        })
        .collect())
}

/// The modifiers of [`FORMAT`] that a tranche's `indices` array of native-endian `u16` selects.
pub fn tranche_modifiers(table: &[(u32, u64)], indices: &[u8]) -> Vec<u64> {
    indices
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|index| table.get(usize::from(u16::from_ne_bytes(*index))))
        .filter(|(format, _)| *format == FORMAT as u32)
        .map(|(_, modifier)| *modifier)
        .collect()
}

/// Allocates and clears response buffers on the compositor's render device.
pub struct ResponseAllocator {
    gbm: GbmAllocator<File>,
    renderer: VulkanRenderer,
}

impl ResponseAllocator {
    /// Opens the render node of the feedback's `main_device`.
    ///
    /// # Errors
    /// Returns an error if the render node cannot be opened or Vulkan/GBM fails to initialize.
    pub fn open(main_device: u64) -> Result<Self> {
        let path = DrmNode::from_dev_id(main_device)
            .context("compositor's main DMA-BUF device")?
            .dev_path_with_type(NodeType::Render)
            .context("compositor's GPU has no render node")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        Ok(Self {
            gbm: GbmAllocator::new(
                GbmDevice::new(file).context("create GBM device")?,
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            ),
            renderer: VulkanRenderer::new(&path)?,
        })
    }

    /// One buffer of `size` pixels for each response color, indexed by token.
    ///
    /// # Errors
    /// Returns an error if no modifier is supported or allocation/clear fails.
    pub fn allocate(&mut self, size: (i32, i32), preference: &Preference) -> Result<[Dmabuf; 2]> {
        let modifiers: Vec<Modifier> = preference
            .modifiers
            .iter()
            .map(|modifier| Modifier::from(*modifier))
            .filter(|modifier| {
                self.renderer.supports_dmabuf_target(Format {
                    code: FORMAT,
                    modifier: *modifier,
                })
            })
            .collect();
        ensure!(
            !modifiers.is_empty(),
            "the GPU cannot render to any XRGB8888 modifier the compositor offers"
        );
        let [first, second] = COLORS;
        Ok([
            self.filled(size, &modifiers, first)?,
            self.filled(size, &modifiers, second)?,
        ])
    }

    fn filled(&mut self, size: (i32, i32), modifiers: &[Modifier], color: u32) -> Result<Dmabuf> {
        let dmabuf = self
            .gbm
            .create_buffer(
                u32::try_from(size.0)?,
                u32::try_from(size.1)?,
                FORMAT,
                modifiers,
            )
            .context("allocate scanout buffer")?
            .export()
            .context("export scanout buffer")?;
        let mut target = self.renderer.import_dmabuf_target(&dmabuf)?;
        let mut framebuffer = self.renderer.bind_dmabuf_image(&mut target)?;
        let mut frame = self
            .renderer
            .render(&mut framebuffer, size.into(), Transform::Normal)?;
        let [_, red, green, blue] = color
            .to_be_bytes()
            .map(|channel| f32::from(channel) / 255.0);
        frame.clear(
            Color32F::new(red, green, blue, 1.0),
            &[Rectangle::from_size(size.into())],
        )?;
        let rendered = frame.finish()?;
        self.renderer.wait(&rendered)?;
        Ok(dmabuf)
    }
}

/// The modifier `dmabuf` was allocated with.
pub fn modifier(dmabuf: &Dmabuf) -> u64 {
    dmabuf.format().modifier.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tranche(scanout: bool, modifiers: &[u64]) -> Tranche {
        Tranche {
            scanout,
            modifiers: modifiers.to_vec(),
        }
    }

    #[test]
    fn scanout_modifiers_win_and_render_modifiers_are_the_fallback() {
        let render = tranche(false, &[3, 1, 1]);
        assert_eq!(
            Preference::select(&[render.clone(), tranche(true, &[2])]),
            Some(Preference {
                scanout: true,
                modifiers: vec![2]
            })
        );
        // A scanout tranche without the probe's format cannot be allocated from.
        assert_eq!(
            Preference::select(&[tranche(true, &[]), render]),
            Some(Preference {
                scanout: false,
                modifiers: vec![1, 3]
            })
        );
        assert_eq!(Preference::select(&[tranche(true, &[])]), None);
    }

    #[test]
    fn format_tables_are_bounded_and_indices_outside_them_are_ignored() -> Result<()> {
        let mut file = crate::shared_file(32)?;
        for (format, modifier) in [(FORMAT as u32, 7_u64), (Fourcc::Argb8888 as u32, 9)] {
            file.write_all(&format.to_ne_bytes())?;
            file.write_all(&[0; 4])?;
            file.write_all(&modifier.to_ne_bytes())?;
        }
        let table = read_format_table(&file, 32)?;
        assert_eq!(table, [(FORMAT as u32, 7), (Fourcc::Argb8888 as u32, 9)]);
        let indices: Vec<u8> = [0_u16, 1, 500]
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect();
        assert_eq!(tranche_modifiers(&table, &indices), [7]);
        assert!(read_format_table(&file, 17).is_err());
        assert!(read_format_table(&file, 48).is_err());
        Ok(())
    }
}
