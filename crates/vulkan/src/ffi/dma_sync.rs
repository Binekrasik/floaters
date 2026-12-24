//! Fences exchanged with DMA-BUF reservation objects.
use crate::Error;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

#[repr(C)]
struct DmaSync {
    flags: u32,
    fd: i32,
}
/// A sync file of the writes to a DMA-BUF that are pending now. Work submitted later doesn't
/// extend it, unlike polling the DMA-BUF itself.
/// # Errors
/// When the kernel or the exporting driver doesn't support sync files.
pub fn pending_writes(dma: BorrowedFd<'_>) -> Result<OwnedFd, Error> {
    export_dma_sync(dma.as_raw_fd(), false)
}
pub(super) fn export_dma_sync(dma: i32, write: bool) -> Result<OwnedFd, Error> {
    let mut argument = DmaSync {
        flags: if write { 3 } else { 1 },
        fd: -1,
    };
    // SAFETY: DMA_BUF_IOCTL_EXPORT_SYNC_FILE takes this initialized UAPI struct and returns one owned sync-file.
    let result = unsafe { libc::ioctl(dma, 0xc008_6202_u64, &raw mut argument) };
    if result < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if argument.fd < 0 {
        return Err(Error::Invalid("kernel returned invalid sync-file"));
    }
    // SAFETY: Successful ioctl returned a fresh owned file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(argument.fd) })
}
pub(super) fn import_dma_sync(dma: i32, sync: i32, write: bool) -> Result<(), Error> {
    let mut argument = DmaSync {
        flags: if write { 2 } else { 1 },
        fd: sync,
    };
    // SAFETY: DMA_BUF_IOCTL_IMPORT_SYNC_FILE borrows both descriptors and reads this UAPI struct.
    if unsafe { libc::ioctl(dma, 0x4008_6203_u64, &raw mut argument) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
