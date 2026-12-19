//! The default output and microphone, through the `PulseAudio` protocol on a thread of their own.
//!
//! `PipeWire` serves the same protocol, so one client covers both servers. The thread subscribes
//! to the server's changes, reads a default device again whenever it or the choice of default
//! changes, and reports what it read. Only changes are reported. Without a server both devices
//! read as `None`, and the thread connects again every [`RETRY`].
//!
//! Threading: `libpulse` objects never leave the thread. [`AudioRequests::send`] queues a request
//! and writes a byte to a socket in the `libpulse` main loop, so it never blocks and the thread
//! picks the request up at once. `libpulse` callbacks only record answers in [`Answers`]; the
//! loop in [`Worker::follow`] acts on them between iterations.
use super::StatusEvent;
use libpulse_binding::{
    callbacks::ListResult,
    context::{
        Context, FlagSet as ContextFlags, State,
        introspect::{SinkInfo, SourceInfo},
        subscribe::{Facility, InterestMaskSet},
    },
    error::PAErr,
    mainloop::{api::Mainloop as _, events::io::FlagSet as IoFlags, standard::Mainloop},
    time::MicroSeconds,
    volume::{ChannelVolumes, Volume},
};
use std::{
    cell::RefCell,
    io::{Read as _, Write as _},
    os::{fd::AsRawFd as _, unix::net::UnixStream},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::Duration,
};

/// How often the thread looks for the service stopping.
const STOP_POLL: Duration = Duration::from_millis(250);
/// How long the thread waits before connecting to the audio server again.
const RETRY: Duration = Duration::from_secs(2);
/// Requests queued before new ones are dropped.
const REQUEST_CAPACITY: usize = 64;
/// How far one press of a volume key moves the volume, in percent.
const STEP: u8 = 5;

/// One of the two default devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Device {
    /// The output everything plays on unless told otherwise.
    Sink,
    /// The microphone everything records from unless told otherwise.
    Source,
}

/// How loud a device is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Level {
    /// The loudest channel's volume; above 100 when the server amplifies.
    pub(crate) percent: u16,
    pub(crate) muted: bool,
}

/// A new reading of one device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AudioEvent {
    pub(crate) device: Device,
    /// `None` when there is no such device or no server.
    pub(crate) level: Option<Level>,
}

/// What the shell asks of the audio server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioRequest {
    /// Moves the output's volume one [`STEP`], up to 100 %. Turning it up also unmutes it.
    Step { up: bool },
}

/// The shell's end of the request queue.
pub(crate) struct AudioRequests {
    queue: SyncSender<AudioRequest>,
    wake: UnixStream,
}

impl AudioRequests {
    /// Queues `request` without blocking; a full queue drops it.
    pub(crate) fn send(&self, request: AudioRequest) {
        if self.queue.try_send(request).is_ok() {
            // A full socket already has a wake-up waiting in it.
            let _ = (&self.wake).write(&[1]);
        }
    }
}

/// The thread's end of the request queue.
pub(crate) struct AudioInbox {
    queue: Receiver<AudioRequest>,
    wake: UnixStream,
}

/// A request queue between the shell and [`run`].
///
/// # Errors
/// Returns an error when the OS refuses to create the socket that wakes the thread.
pub(crate) fn channel() -> std::io::Result<(AudioRequests, AudioInbox)> {
    let (sender, receiver) = UnixStream::pair()?;
    sender.set_nonblocking(true)?;
    receiver.set_nonblocking(true)?;
    let (queue, requests) = mpsc::sync_channel(REQUEST_CAPACITY);
    Ok((
        AudioRequests {
            queue,
            wake: sender,
        },
        AudioInbox {
            queue: requests,
            wake: receiver,
        },
    ))
}

/// Follows the default devices until `stop` is set, calling `send` with each change.
pub(crate) fn run(send: impl Fn(StatusEvent), inbox: &AudioInbox, stop: &AtomicBool) {
    let mut worker = Worker {
        send,
        inbox,
        stop,
        sink: Tracked::default(),
        source: Tracked::default(),
    };
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        if let Err(error) = worker.follow() {
            if !warned {
                eprintln!("floaters-shell: volume unavailable: {error}");
                warned = true;
            }
            worker.disconnected();
        }
        let mut waited = Duration::ZERO;
        while waited < RETRY && !stop.load(Ordering::Relaxed) {
            thread::sleep(STOP_POLL);
            waited += STOP_POLL;
        }
    }
}

/// A device as the server described it.
#[derive(Clone, Debug, PartialEq)]
struct Endpoint {
    name: String,
    volume: ChannelVolumes,
    muted: bool,
}

impl Endpoint {
    fn of_sink(info: &SinkInfo<'_>) -> Option<Self> {
        Some(Self {
            name: info.name.as_ref()?.to_string(),
            volume: info.volume,
            muted: info.mute,
        })
    }

    /// `None` for an output's monitor, which servers offer as the default source when there is
    /// no microphone.
    fn of_source(info: &SourceInfo<'_>) -> Option<Self> {
        if info.monitor_of_sink.is_some() {
            return None;
        }
        Some(Self {
            name: info.name.as_ref()?.to_string(),
            volume: info.volume,
            muted: info.mute,
        })
    }

    fn level(&self) -> Level {
        Level {
            percent: percent_of(self.volume.max()),
            muted: self.muted,
        }
    }
}

/// `volume` in percent of the server's unamplified volume, rounded as other mixers round it.
fn percent_of(volume: Volume) -> u16 {
    let normal = u64::from(Volume::NORMAL.0);
    let percent = (u64::from(volume.0) * 100 + normal / 2) / normal;
    u16::try_from(percent).unwrap_or(u16::MAX)
}

/// The volume that reads as `percent`.
fn volume_of(percent: u8) -> Volume {
    let volume = u64::from(Volume::NORMAL.0) * u64::from(percent.min(100)) / 100;
    Volume(u32::try_from(volume).unwrap_or(Volume::NORMAL.0))
}

/// Where one step from `percent` leads. Turning up never lowers an amplified volume.
fn stepped(percent: u16, up: bool) -> Option<u8> {
    let target = if up {
        (percent + u16::from(STEP)).min(100)
    } else {
        percent.saturating_sub(u16::from(STEP)).min(100)
    };
    let moves = if up {
        target > percent
    } else {
        target < percent
    };
    moves.then(|| u8::try_from(target).unwrap_or(100))
}

/// The server's names for the default devices.
#[derive(Clone, Debug, Default, PartialEq)]
struct Defaults {
    sink: Option<String>,
    source: Option<String>,
}

/// What the callbacks have recorded about one subject since the loop last looked.
struct Answer<T> {
    /// The subject changed, so the last reading is stale.
    stale: bool,
    /// A question is on its way to the server.
    asked: bool,
    reply: Option<T>,
}

impl<T> Default for Answer<T> {
    fn default() -> Self {
        Self {
            stale: false,
            asked: false,
            reply: None,
        }
    }
}

impl<T> Answer<T> {
    /// Whether to ask now; one question per subject is on its way at a time, so a burst of
    /// changes costs one or two readings.
    fn take_question(&mut self) -> bool {
        let ask = self.stale && !self.asked;
        if ask {
            self.stale = false;
            self.asked = true;
        }
        ask
    }

    fn answer(&mut self, reply: T) {
        self.asked = false;
        self.reply = Some(reply);
    }
}

/// What the callbacks record for the loop.
#[derive(Default)]
struct Answers {
    defaults: Answer<Defaults>,
    sink: Answer<Option<Endpoint>>,
    source: Answer<Option<Endpoint>>,
}

impl Answers {
    fn device(&mut self, device: Device) -> &mut Answer<Option<Endpoint>> {
        match device {
            Device::Sink => &mut self.sink,
            Device::Source => &mut self.source,
        }
    }
}

type SharedAnswers = Rc<RefCell<Answers>>;

/// What the thread knows about one device.
#[derive(Default)]
struct Tracked {
    /// The server's name for the default device.
    name: Option<String>,
    endpoint: Option<Endpoint>,
    /// The last reading sent to the shell, or `None` before the first.
    reported: Option<AudioEvent>,
}

struct Worker<'a, S> {
    send: S,
    inbox: &'a AudioInbox,
    stop: &'a AtomicBool,
    sink: Tracked,
    source: Tracked,
}

impl<S: Fn(StatusEvent)> Worker<'_, S> {
    /// Serves one connection until `stop` is set, or returns why it ended.
    fn follow(&mut self) -> Result<(), String> {
        let mut mainloop = Mainloop::new().ok_or("libpulse has no main loop")?;
        let mut wake = self
            .inbox
            .wake
            .try_clone()
            .map_err(|error| error.to_string())?;
        let _wake_event = mainloop
            .new_io_event(
                wake.as_raw_fd(),
                IoFlags::INPUT,
                Box::new(move |_, _, _| {
                    // The bytes only wake the loop, which then drains the queue.
                    while wake.read(&mut [0; 64]).is_ok_and(|read| read > 0) {}
                }),
            )
            .ok_or("libpulse cannot watch the request socket")?;
        let mut context = Context::new(&mainloop, "Floaters").ok_or("libpulse has no context")?;
        context
            .connect(None, ContextFlags::NOAUTOSPAWN, None)
            .map_err(|_| describe(context.errno()))?;
        let answers = SharedAnswers::default();
        let mut subscribed = false;
        while !self.stop.load(Ordering::Relaxed) {
            let timeout = u64::try_from(STOP_POLL.as_micros()).unwrap_or(u64::MAX);
            mainloop
                .prepare(Some(MicroSeconds(timeout)))
                .and_then(|()| mainloop.poll())
                .and_then(|_| mainloop.dispatch())
                .map_err(describe)?;
            match context.get_state() {
                State::Ready => {}
                State::Failed | State::Terminated => return Err(describe(context.errno())),
                _ => continue,
            }
            if !subscribed {
                subscribed = true;
                subscribe(&mut context, &answers);
            }
            self.adopt_answers(&answers);
            while let Ok(request) = self.inbox.queue.try_recv() {
                self.handle(request, &context, &answers);
            }
            self.ask(&context, &answers);
        }
        Ok(())
    }

    /// Forgets both devices after the connection ended.
    fn disconnected(&mut self) {
        while self.inbox.queue.try_recv().is_ok() {}
        for device in [Device::Sink, Device::Source] {
            self.tracked(device).name = None;
            self.adopt(device, None);
        }
    }

    fn tracked(&mut self, device: Device) -> &mut Tracked {
        match device {
            Device::Sink => &mut self.sink,
            Device::Source => &mut self.source,
        }
    }

    /// Takes in what the callbacks recorded, then reports what changed.
    fn adopt_answers(&mut self, answers: &SharedAnswers) {
        let (defaults, sink, source) = {
            let mut answers = answers.borrow_mut();
            (
                answers.defaults.reply.take(),
                answers.sink.reply.take(),
                answers.source.reply.take(),
            )
        };
        if let Some(endpoint) = sink {
            self.adopt(Device::Sink, endpoint);
        }
        if let Some(endpoint) = source {
            self.adopt(Device::Source, endpoint);
        }
        if let Some(defaults) = defaults {
            for (device, name) in [
                (Device::Sink, defaults.sink),
                (Device::Source, defaults.source),
            ] {
                let tracked = self.tracked(device);
                let gone = name.is_none();
                tracked.name = name;
                if gone {
                    self.adopt(device, None);
                } else {
                    answers.borrow_mut().device(device).stale = true;
                }
            }
        }
    }

    /// Makes `endpoint` the current reading of `device` and reports it if its level is new.
    fn adopt(&mut self, device: Device, endpoint: Option<Endpoint>) {
        let tracked = self.tracked(device);
        let level = endpoint.as_ref().map(Endpoint::level);
        tracked.endpoint = endpoint;
        let reading = AudioEvent { device, level };
        if tracked.reported != Some(reading) {
            tracked.reported = Some(reading);
            (self.send)(StatusEvent::Audio(reading));
        }
    }

    /// Asks the server about everything stale.
    fn ask(&self, context: &Context, answers: &SharedAnswers) {
        let introspector = context.introspect();
        if answers.borrow_mut().defaults.take_question() {
            let answers = Rc::clone(answers);
            introspector.get_server_info(move |info| {
                let name = |name: &Option<std::borrow::Cow<'_, str>>| {
                    name.as_ref()
                        .filter(|name| !name.is_empty())
                        .map(ToString::to_string)
                };
                answers.borrow_mut().defaults.answer(Defaults {
                    sink: name(&info.default_sink_name),
                    source: name(&info.default_source_name),
                });
            });
        }
        if let Some(name) = &self.sink.name
            && answers.borrow_mut().sink.take_question()
        {
            let answers = Rc::clone(answers);
            let mut found = None;
            introspector.get_sink_info_by_name(name, move |result| match result {
                ListResult::Item(info) => found = Endpoint::of_sink(info),
                ListResult::End | ListResult::Error => {
                    answers.borrow_mut().sink.answer(found.take());
                }
            });
        }
        if let Some(name) = &self.source.name
            && answers.borrow_mut().source.take_question()
        {
            let answers = Rc::clone(answers);
            let mut found = None;
            introspector.get_source_info_by_name(name, move |result| match result {
                ListResult::Item(info) => found = Endpoint::of_source(info),
                ListResult::End | ListResult::Error => {
                    answers.borrow_mut().source.answer(found.take());
                }
            });
        }
    }

    fn handle(&mut self, request: AudioRequest, context: &Context, answers: &SharedAnswers) {
        match request {
            AudioRequest::Step { up } => {
                let Some(level) = self.sink.endpoint.as_ref().map(Endpoint::level) else {
                    return;
                };
                if up && level.muted {
                    self.set_muted(Device::Sink, false, context, answers);
                }
                if let Some(percent) = stepped(level.percent, up) {
                    self.set_volume(Device::Sink, percent, context, answers);
                }
            }
        }
    }

    /// Sets the loudest channel of `device` to `percent`, keeping the balance between channels.
    ///
    /// The reading changes at once, so a second step before the server answers adds up.
    fn set_volume(
        &mut self,
        device: Device,
        percent: u8,
        context: &Context,
        answers: &SharedAnswers,
    ) {
        let Some(endpoint) = &mut self.tracked(device).endpoint else {
            return;
        };
        if endpoint.volume.scale(volume_of(percent)).is_none() {
            return;
        }
        let done = Some(reread(device, answers));
        let mut introspector = context.introspect();
        match device {
            Device::Sink => {
                introspector.set_sink_volume_by_name(&endpoint.name, &endpoint.volume, done);
            }
            Device::Source => {
                introspector.set_source_volume_by_name(&endpoint.name, &endpoint.volume, done);
            }
        }
    }

    fn set_muted(
        &mut self,
        device: Device,
        muted: bool,
        context: &Context,
        answers: &SharedAnswers,
    ) {
        let Some(endpoint) = &mut self.tracked(device).endpoint else {
            return;
        };
        endpoint.muted = muted;
        let done = Some(reread(device, answers));
        let mut introspector = context.introspect();
        match device {
            Device::Sink => {
                introspector.set_sink_mute_by_name(&endpoint.name, muted, done);
            }
            Device::Source => {
                introspector.set_source_mute_by_name(&endpoint.name, muted, done);
            }
        }
    }
}

/// The server's or `libpulse`'s words for `error`.
fn describe(error: PAErr) -> String {
    error
        .to_string()
        .unwrap_or_else(|| format!("libpulse error {}", error.0))
}

/// A completion callback that reads `device` again, whether or not the change succeeded.
fn reread(device: Device, answers: &SharedAnswers) -> Box<dyn FnMut(bool)> {
    let answers = Rc::clone(answers);
    Box::new(move |_| {
        answers.borrow_mut().device(device).stale = true;
    })
}

/// Marks what changes as stale from now on, and everything once to begin with.
fn subscribe(context: &mut Context, answers: &SharedAnswers) {
    let changed = Rc::clone(answers);
    context.set_subscribe_callback(Some(Box::new(move |facility, _, _| {
        let mut answers = changed.borrow_mut();
        match facility {
            Some(Facility::Sink) => answers.sink.stale = true,
            Some(Facility::Source) => answers.source.stale = true,
            Some(Facility::Server) => answers.defaults.stale = true,
            _ => {}
        }
    })));
    context.subscribe(
        InterestMaskSet::SINK | InterestMaskSet::SOURCE | InterestMaskSet::SERVER,
        |_| {},
    );
    answers.borrow_mut().defaults.stale = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(name: &str, percent: u8, muted: bool) -> Endpoint {
        let mut volume = ChannelVolumes::default();
        volume.set(2, volume_of(percent));
        Endpoint {
            name: name.to_owned(),
            volume,
            muted,
        }
    }

    #[test]
    fn percentages_survive_the_trip_to_server_units_and_back() {
        for percent in 0..=100 {
            assert_eq!(percent_of(volume_of(percent)), u16::from(percent));
        }
        assert_eq!(percent_of(Volume(Volume::NORMAL.0 / 2 * 3)), 150);
        assert_eq!(percent_of(Volume(u32::MAX)), u16::MAX);
    }

    #[test]
    fn steps_stop_at_the_ends_and_keep_an_amplified_volume() {
        assert_eq!(stepped(40, true), Some(45));
        assert_eq!(stepped(98, true), Some(100));
        assert_eq!(stepped(100, true), None);
        assert_eq!(stepped(130, true), None);
        assert_eq!(stepped(40, false), Some(35));
        assert_eq!(stepped(3, false), Some(0));
        assert_eq!(stepped(0, false), None);
        assert_eq!(stepped(130, false), Some(100));
    }

    #[test]
    fn a_burst_of_changes_asks_once_more_after_the_answer() {
        let mut answer = Answer::<u8> {
            stale: true,
            ..Answer::default()
        };
        assert!(answer.take_question());
        answer.stale = true;
        answer.stale = true;
        assert!(!answer.take_question(), "one question at a time");
        answer.answer(1);
        assert!(answer.take_question());
        answer.answer(2);
        assert!(!answer.take_question());
    }

    #[test]
    fn readings_are_reported_only_when_their_level_changes() {
        let sent = RefCell::new(Vec::new());
        let (_requests, inbox) = channel().expect("a socket pair");
        let stop = AtomicBool::new(false);
        let mut worker = Worker {
            send: |event| sent.borrow_mut().push(event),
            inbox: &inbox,
            stop: &stop,
            sink: Tracked::default(),
            source: Tracked::default(),
        };
        worker.adopt(Device::Source, None);
        worker.adopt(Device::Sink, Some(endpoint("a", 40, false)));
        worker.adopt(Device::Sink, Some(endpoint("b", 40, false)));
        worker.adopt(Device::Sink, Some(endpoint("b", 40, true)));
        worker.disconnected();
        let event = |device, level| StatusEvent::Audio(AudioEvent { device, level });
        let level = |muted| Some(Level { percent: 40, muted });
        assert_eq!(
            *sent.borrow(),
            [
                event(Device::Source, None),
                event(Device::Sink, level(false)),
                event(Device::Sink, level(true)),
                event(Device::Sink, None),
            ]
        );
    }
}
