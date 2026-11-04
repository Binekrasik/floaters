//! One bounded preparation worker owns TOML parsing and syntax-preserving document edits.
use super::schema::{self, Document};
use floaters_ipc::config::{Diagnostic, Edit};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub(super) struct Job {
    pub(super) transaction: u64,
    pub(super) base: Document,
    pub(super) source_text: Option<String>,
    pub(super) edit: Edit,
}
pub(super) struct Prepared {
    pub(super) transaction: u64,
    pub(super) result: Result<(Document, String), Diagnostic>,
}
pub(super) struct Worker {
    sender: SyncSender<Job>,
    receiver: Option<Receiver<Prepared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    pub(super) fn start() -> std::io::Result<Self> {
        let (sender, jobs) = mpsc::sync_channel::<Job>(1);
        let (results, receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("floaters-config-prepare".into())
            .spawn(move || {
                while !cancellation.load(Ordering::Relaxed) {
                    let job = match jobs.recv_timeout(Duration::from_millis(50)) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    };
                    let result = (|| {
                        let document = schema::edit(&job.base, &job.edit)?;
                        let text = if let Some(source_text) = &job.source_text {
                            match &job.edit {
                                Edit::Document { text } => text.clone(),
                                Edit::Patch { .. } => schema::render(
                                    source_text,
                                    &schema::parse(source_text)?,
                                    &document,
                                )?,
                            }
                        } else {
                            String::new()
                        };
                        Ok((document, text))
                    })();
                    if results
                        .send(Prepared {
                            transaction: job.transaction,
                            result,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            })?;
        Ok(Self {
            sender,
            receiver: Some(receiver),
            stop,
            thread: Some(thread),
        })
    }
    pub(super) fn submit(&self, job: Job) -> Result<(), Diagnostic> {
        self.sender
            .try_send(job)
            .map_err(|e| schema::error("busy", "", e.to_string()))
    }
    pub(super) fn poll(&self) -> Result<Prepared, TryRecvError> {
        self.receiver
            .as_ref()
            .expect("preparation worker alive")
            .try_recv()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.receiver.take();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("configuration preparation worker panicked");
        }
    }
}
