//! One owned presentation worker. A single pending request excludes all other queue submissions.
use crate::Error;
use ash::vk;
use std::{
    fs::File,
    io::Write,
    os::fd::{FromRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

pub(super) type Reply = Receiver<Result<bool, vk::Result>>;
struct Request {
    chain: vk::SwapchainKHR,
    index: u32,
    semaphore: vk::Semaphore,
    fence: vk::Fence,
    reply: SyncSender<Result<bool, vk::Result>>,
}
pub(in crate::ffi) struct Presenter {
    sender: Option<SyncSender<Request>>,
    worker: Option<JoinHandle<()>>,
    busy: Arc<AtomicBool>,
    wakeup: File,
}
impl Presenter {
    pub(in crate::ffi) fn new(
        instance: &ash::Instance,
        device: &ash::Device,
        queue: vk::Queue,
    ) -> Result<Self, Error> {
        // SAFETY: eventfd returns a new descriptor, with no pointers or retained Rust state.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: Successful eventfd creation transfers unique descriptor ownership here.
        let wakeup = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let mut notification = wakeup.try_clone()?;
        let (sender, receiver) = mpsc::sync_channel::<Request>(1);
        let busy = Arc::new(AtomicBool::new(false));
        let active = Arc::clone(&busy);
        let loader = ash::khr::swapchain::Device::new(instance, device);
        let worker = thread::Builder::new()
            .name("floaters-present".into())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    let waits = [request.semaphore];
                    let chains = [request.chain];
                    let indices = [request.index];
                    let fences = [request.fence];
                    let mut release = vk::SwapchainPresentFenceInfoEXT::default().fences(&fences);
                    let info = vk::PresentInfoKHR::default()
                        .wait_semaphores(&waits)
                        .swapchains(&chains)
                        .image_indices(&indices)
                        .push_next(&mut release);
                    // SAFETY: Engine excludes other queue access until busy clears; the reply owner retains all resources.
                    let result = unsafe { loader.queue_present(queue, &info) };
                    let _receiver_alive = request.reply.send(result);
                    active.store(false, Ordering::Release);
                    // A full eventfd already carries a wakeup; notification errors cannot invalidate presentation resources.
                    let _notified = notification.write_all(&1u64.to_ne_bytes());
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            busy,
            wakeup,
        })
    }
    pub(in crate::ffi) fn busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }
    pub(in crate::ffi) fn wakeup_fd(&self) -> Result<OwnedFd, Error> {
        Ok(self.wakeup.try_clone()?.into())
    }
    pub(in crate::ffi) fn present(
        &self,
        chain: vk::SwapchainKHR,
        index: u32,
        semaphore: vk::Semaphore,
        fence: vk::Fence,
    ) -> Result<Reply, Error> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(Error::Busy);
        }
        let (reply, result) = mpsc::sync_channel(1);
        let request = Request {
            chain,
            index,
            semaphore,
            fence,
            reply,
        };
        if self
            .sender
            .as_ref()
            .is_none_or(|sender| sender.try_send(request).is_err())
        {
            self.busy.store(false, Ordering::Release);
            return Err(Error::Unsupported("presentation worker stopped"));
        }
        Ok(result)
    }
}
impl Drop for Presenter {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _completed = worker.join();
        }
    }
}
