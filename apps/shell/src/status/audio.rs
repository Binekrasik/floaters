//! The default output and microphone and the applications' streams on them, through the `PulseAudio`
//! protocol on a thread of their own.
//!
//! `PipeWire` serves the same protocol, so one client covers both servers. The thread subscribes
//! to the server's changes, reads a default device again whenever it or the choice of default
//! changes, reads the streams again whenever one of them does, and reports what it read. Only changes are reported, each with the serial of the last
//! request it includes, so the shell can ignore readings older than what it asked for. Without a
//! server both devices read as `None`, and the thread connects again every [`RETRY`].
//!
//! Threading: `libpulse` objects never leave the thread. [`AudioRequests::send`] queues a request
//! and writes a byte to a socket in the `libpulse` main loop, so it never blocks and the thread
//! picks the request up at once. `libpulse` callbacks only record answers in [`Answers`]; the
//! loop in [`Worker::follow`] acts on them between iterations.
mod streams;

pub(crate) use streams::{AppStream, LOUDEST_APP, Origin, StreamsEvent};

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
    cell::{Cell, RefCell},
    io::{Read as _, Write as _},
    os::{fd::AsRawFd as _, unix::net::UnixStream},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use streams::Stream;

/// How often the thread looks for the service stopping.
const STOP_POLL: Duration = Duration::from_millis(250);
/// How long the thread waits before connecting to the audio server again.
const RETRY: Duration = Duration::from_secs(2);
/// Requests queued before new ones are dropped.
const REQUEST_CAPACITY: usize = 64;
/// How far one press of a volume key or one wheel notch moves a volume, in percent.
const STEP: u8 = 2;
/// How long a new default device may still settle on its stored volume before a change counts as
/// an adjustment.
const SETTLE: Duration = Duration::from_secs(1);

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
    /// The last request this reading includes.
    pub(crate) serial: u64,
    /// Whether something adjusted the device, as opposed to another one taking its place.
    pub(crate) adjusted: bool,
}

/// What the shell asks of the audio server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AudioRequest {
    /// Moves `device` one [`STEP`], up to 100 %. Turning the output up also unmutes it; the
    /// microphone stays muted until it is asked to record.
    Step { device: Device, up: bool },
    /// Sets `device` to `percent`, from 0 to 100. Any volume but 0 unmutes the output; the
    /// microphone stays muted until it is asked to record.
    SetVolume { device: Device, percent: u8 },
    /// Mutes or unmutes a device.
    ToggleMute(Device),
    /// Sets the `streams` of an application on `device` to `percent`, from 0 to [`LOUDEST_APP`].
    /// Any volume but 0 unmutes streams that play; those that record stay muted.
    SetAppVolume {
        device: Device,
        streams: Vec<u32>,
        percent: u8,
    },
    /// Mutes or unmutes the `streams` of an application on `device`.
    SetAppMuted {
        device: Device,
        streams: Vec<u32>,
        muted: bool,
    },
}

/// The shell's end of the request queue.
pub(crate) struct AudioRequests {
    queue: SyncSender<AudioRequest>,
    wake: UnixStream,
    /// Requests queued so far.
    sent: Cell<u64>,
}

impl AudioRequests {
    /// Queues `request` without blocking and returns its serial, counting from 1. A full queue
    /// drops the request and returns `None`.
    pub(crate) fn send(&self, request: AudioRequest) -> Option<u64> {
        self.queue.try_send(request).ok()?;
        // A full socket already has a wake-up waiting in it.
        let _ = (&self.wake).write(&[1]);
        self.sent.set(self.sent.get() + 1);
        Some(self.sent.get())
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
            sent: Cell::new(0),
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
        handled: 0,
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
    /// The server's number for the device, which its streams refer to.
    index: u32,
    name: String,
    volume: ChannelVolumes,
    muted: bool,
}

impl Endpoint {
    fn of_sink(info: &SinkInfo<'_>) -> Option<Self> {
        Some(Self {
            index: info.index,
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
            index: info.index,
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

/// The volume that reads as `percent`; above 100 the server amplifies.
fn volume_of(percent: u8) -> Volume {
    let volume = u64::from(Volume::NORMAL.0) * u64::from(percent) / 100;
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
    /// Changes the worker asked for that the server has not confirmed.
    changing: u32,
}

impl<T> Default for Answer<T> {
    fn default() -> Self {
        Self {
            stale: false,
            asked: false,
            reply: None,
            changing: 0,
        }
    }
}

impl<T> Answer<T> {
    /// Whether to ask now; one question per subject is on its way at a time, so a burst of
    /// changes costs one or two readings. Nothing is asked while a change is on its way, since
    /// the answer would already be out of date.
    fn take_question(&mut self) -> bool {
        let ask = self.stale && !self.asked && self.changing == 0;
        if ask {
            self.stale = false;
            self.asked = true;
        }
        ask
    }

    fn answer(&mut self, reply: T) {
        self.asked = false;
        if self.changing == 0 {
            self.reply = Some(reply);
        }
    }

    /// Notes that the server has answered a change, whether or not it made it.
    fn confirm(&mut self) {
        self.changing = self.changing.saturating_sub(1);
        self.stale = true;
    }
}

/// What the callbacks record for the loop.
#[derive(Default)]
struct Answers {
    defaults: Answer<Defaults>,
    sink: Answer<Option<Endpoint>>,
    source: Answer<Option<Endpoint>>,
    /// The streams that play on any output.
    playing: Answer<Vec<Stream>>,
    /// The streams that record from any source.
    recording: Answer<Vec<Stream>>,
}

impl Answers {
    fn device(&mut self, device: Device) -> &mut Answer<Option<Endpoint>> {
        match device {
            Device::Sink => &mut self.sink,
            Device::Source => &mut self.source,
        }
    }

    fn streams(&mut self, device: Device) -> &mut Answer<Vec<Stream>> {
        match device {
            Device::Sink => &mut self.playing,
            Device::Source => &mut self.recording,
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
    /// When `endpoint` became another device than before.
    since: Option<Instant>,
    /// A key or the wheel asked for a step, so the next reading is an adjustment even if nothing moved.
    stepped: bool,
    /// The last reading sent to the shell, or `None` before the first.
    reported: Option<AudioEvent>,
    /// The streams on every device of this kind, not only the default one.
    streams: Vec<Stream>,
    /// The last streams sent to the shell, or `None` before the first.
    reported_streams: Option<StreamsEvent>,
}

struct Worker<'a, S> {
    send: S,
    inbox: &'a AudioInbox,
    stop: &'a AtomicBool,
    sink: Tracked,
    source: Tracked,
    /// Requests taken from the queue so far.
    handled: u64,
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
                self.handled += 1;
                self.handle(request, &context, &answers);
            }
            self.ask(&context, &answers);
        }
        Ok(())
    }

    /// Forgets both devices and their streams after the connection ended.
    fn disconnected(&mut self) {
        while self.inbox.queue.try_recv().is_ok() {
            self.handled += 1;
        }
        for device in [Device::Sink, Device::Source] {
            self.tracked(device).name = None;
            self.adopt(device, None);
            self.adopt_streams(device, Vec::new());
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
        for device in [Device::Sink, Device::Source] {
            let streams = answers.borrow_mut().streams(device).reply.take();
            if let Some(streams) = streams {
                self.adopt_streams(device, streams);
            }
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

    /// Makes `endpoint` the current reading of `device` and reports it if it says anything new.
    fn adopt(&mut self, device: Device, endpoint: Option<Endpoint>) {
        let serial = self.handled;
        let now = Instant::now();
        let tracked = self.tracked(device);
        let name = |endpoint: &Option<Endpoint>| endpoint.as_ref().map(|it| it.name.clone());
        let same_device = endpoint.is_some() && name(&tracked.endpoint) == name(&endpoint);
        if !same_device {
            tracked.since = Some(now);
        }
        let settled = tracked
            .since
            .is_none_or(|since| now.saturating_duration_since(since) >= SETTLE);
        let level = endpoint.as_ref().map(Endpoint::level);
        let index = |endpoint: &Option<Endpoint>| endpoint.as_ref().map(|it| it.index);
        // A device that was plugged in again keeps its name and gets another number.
        let renumbered = index(&tracked.endpoint) != index(&endpoint);
        tracked.endpoint = endpoint;
        let last = tracked.reported;
        let moved = last.is_none_or(|last| last.level != level);
        let stepped = std::mem::take(&mut tracked.stepped);
        let reading = AudioEvent {
            device,
            level,
            serial,
            adjusted: level.is_some() && (stepped || (moved && same_device && settled)),
        };
        if moved || stepped || last.is_none_or(|last| last.serial != serial) {
            tracked.reported = Some(reading);
            (self.send)(StatusEvent::Audio(reading));
        }
        if renumbered {
            self.report_streams(device);
        }
    }

    /// Makes `streams` the current reading of everything on devices of `device`'s kind.
    fn adopt_streams(&mut self, device: Device, streams: Vec<Stream>) {
        self.tracked(device).streams = streams;
        self.report_streams(device);
    }

    /// Reports the streams on the default device if they say anything new.
    fn report_streams(&mut self, device: Device) {
        let serial = self.handled;
        let tracked = self.tracked(device);
        let default = tracked.endpoint.as_ref().map(|endpoint| endpoint.index);
        let reading = StreamsEvent {
            device,
            streams: tracked
                .streams
                .iter()
                .filter(|stream| Some(stream.device) == default)
                .map(Stream::reading)
                .collect(),
            serial,
        };
        if tracked.reported_streams.as_ref() != Some(&reading) {
            tracked.reported_streams = Some(reading.clone());
            (self.send)(StatusEvent::Streams(reading));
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
        if answers.borrow_mut().playing.take_question() {
            let answers = Rc::clone(answers);
            let mut found = Vec::new();
            introspector.get_sink_input_info_list(move |result| match result {
                ListResult::Item(info) => streams::collect(&mut found, Stream::playing(info)),
                ListResult::End | ListResult::Error => {
                    let found = std::mem::take(&mut found);
                    answers.borrow_mut().playing.answer(found);
                }
            });
        }
        if answers.borrow_mut().recording.take_question() {
            let answers = Rc::clone(answers);
            let mut found = Vec::new();
            introspector.get_source_output_info_list(move |result| match result {
                ListResult::Item(info) => streams::collect(&mut found, Stream::recording(info)),
                ListResult::End | ListResult::Error => {
                    let found = std::mem::take(&mut found);
                    answers.borrow_mut().recording.answer(found);
                }
            });
        }
    }

    fn handle(&mut self, request: AudioRequest, context: &Context, answers: &SharedAnswers) {
        match request {
            AudioRequest::Step { device, up } => {
                let tracked = self.tracked(device);
                let Some(level) = tracked.endpoint.as_ref().map(Endpoint::level) else {
                    return;
                };
                tracked.stepped = true;
                // Even a step that moves nothing is worth showing.
                answers.borrow_mut().device(device).stale = true;
                if up && level.muted && device == Device::Sink {
                    self.set_muted(device, false, context, answers);
                }
                if let Some(percent) = stepped(level.percent, up) {
                    self.set_volume(device, percent, context, answers);
                }
            }
            AudioRequest::SetVolume { device, percent } => {
                let muted = self
                    .tracked(device)
                    .endpoint
                    .as_ref()
                    .is_some_and(|endpoint| endpoint.muted);
                if muted && device == Device::Sink && percent > 0 {
                    self.set_muted(device, false, context, answers);
                }
                self.set_volume(device, percent, context, answers);
            }
            AudioRequest::ToggleMute(device) => {
                let muted = self
                    .tracked(device)
                    .endpoint
                    .as_ref()
                    .map(|endpoint| endpoint.muted);
                if let Some(muted) = muted {
                    self.set_muted(device, !muted, context, answers);
                }
            }
            AudioRequest::SetAppVolume {
                device,
                streams,
                percent,
            } => {
                let unmutes = device == Device::Sink && percent > 0;
                self.change_streams(device, &streams, context, answers, |stream| {
                    let scaled = stream.volume.scale(volume_of(percent.min(LOUDEST_APP)));
                    StreamChange {
                        volume: scaled.is_some(),
                        muted: unmutes && std::mem::take(&mut stream.muted),
                    }
                });
            }
            AudioRequest::SetAppMuted {
                device,
                streams,
                muted,
            } => {
                self.change_streams(device, &streams, context, answers, |stream| {
                    stream.muted = muted;
                    StreamChange {
                        volume: false,
                        muted: true,
                    }
                });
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
        let target = volume_of(percent.min(100));
        if endpoint.volume.scale(target).is_none() {
            return;
        }
        let done = Some(begin_change(device, answers));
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
        let done = Some(begin_change(device, answers));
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

    /// Applies `change` to the readings of the streams numbered `indices` and sends the server
    /// what it changed. Streams that ended meanwhile are left out.
    fn change_streams(
        &mut self,
        device: Device,
        indices: &[u32],
        context: &Context,
        answers: &SharedAnswers,
        change: impl Fn(&mut Stream) -> StreamChange,
    ) {
        // The shell waits for a reading with this request's serial, even if it changes nothing.
        answers.borrow_mut().streams(device).stale = true;
        let mut introspector = context.introspect();
        let streams = &mut self.tracked(device).streams;
        for stream in streams
            .iter_mut()
            .filter(|stream| indices.contains(&stream.index))
        {
            let changed = change(stream);
            if changed.volume {
                let done = Some(begin_stream_change(device, answers));
                match device {
                    Device::Sink => {
                        introspector.set_sink_input_volume(stream.index, &stream.volume, done);
                    }
                    Device::Source => {
                        introspector.set_source_output_volume(stream.index, &stream.volume, done);
                    }
                }
            }
            if changed.muted {
                let done = Some(begin_stream_change(device, answers));
                match device {
                    Device::Sink => {
                        introspector.set_sink_input_mute(stream.index, stream.muted, done);
                    }
                    Device::Source => {
                        introspector.set_source_output_mute(stream.index, stream.muted, done);
                    }
                }
            }
        }
    }
}

/// Which parts of a stream's reading to send to the server.
struct StreamChange {
    volume: bool,
    muted: bool,
}

/// The server's or `libpulse`'s words for `error`.
fn describe(error: PAErr) -> String {
    error
        .to_string()
        .unwrap_or_else(|| format!("libpulse error {}", error.0))
}

/// Holds readings of `device` back until the returned completion callback has run.
fn begin_change(device: Device, answers: &SharedAnswers) -> Box<dyn FnMut(bool)> {
    answers.borrow_mut().device(device).changing += 1;
    let answers = Rc::clone(answers);
    Box::new(move |_| answers.borrow_mut().device(device).confirm())
}

/// [`begin_change`] for the streams on devices of `device`'s kind.
fn begin_stream_change(device: Device, answers: &SharedAnswers) -> Box<dyn FnMut(bool)> {
    answers.borrow_mut().streams(device).changing += 1;
    let answers = Rc::clone(answers);
    Box::new(move |_| answers.borrow_mut().streams(device).confirm())
}

/// Marks what changes as stale from now on, and everything once to begin with.
fn subscribe(context: &mut Context, answers: &SharedAnswers) {
    let changed = Rc::clone(answers);
    context.set_subscribe_callback(Some(Box::new(move |facility, _, _| {
        let mut answers = changed.borrow_mut();
        match facility {
            Some(Facility::Sink) => answers.sink.stale = true,
            Some(Facility::Source) => answers.source.stale = true,
            Some(Facility::SinkInput) => answers.playing.stale = true,
            Some(Facility::SourceOutput) => answers.recording.stale = true,
            Some(Facility::Server) => answers.defaults.stale = true,
            _ => {}
        }
    })));
    context.subscribe(
        InterestMaskSet::SINK
            | InterestMaskSet::SOURCE
            | InterestMaskSet::SINK_INPUT
            | InterestMaskSet::SOURCE_OUTPUT
            | InterestMaskSet::SERVER,
        |_| {},
    );
    let mut answers = answers.borrow_mut();
    answers.defaults.stale = true;
    answers.playing.stale = true;
    answers.recording.stale = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(name: &str, percent: u8, muted: bool) -> Endpoint {
        let mut volume = ChannelVolumes::default();
        volume.set(2, volume_of(percent));
        Endpoint {
            index: name.bytes().next().unwrap_or_default().into(),
            name: name.to_owned(),
            volume,
            muted,
        }
    }

    #[test]
    fn percentages_survive_the_trip_to_server_units_and_back() {
        for percent in 0..=LOUDEST_APP {
            assert_eq!(percent_of(volume_of(percent)), u16::from(percent));
        }
        assert_eq!(percent_of(Volume(Volume::NORMAL.0 / 2 * 3)), 150);
        assert_eq!(percent_of(Volume(u32::MAX)), u16::MAX);
    }

    #[test]
    fn steps_stop_at_the_ends_and_keep_an_amplified_volume() {
        assert_eq!(stepped(40, true), Some(42));
        assert_eq!(stepped(99, true), Some(100));
        assert_eq!(stepped(100, true), None);
        assert_eq!(stepped(130, true), None);
        assert_eq!(stepped(40, false), Some(38));
        assert_eq!(stepped(1, false), Some(0));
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
    fn a_change_on_its_way_holds_readings_back() {
        let mut answer = Answer::<u8> {
            stale: true,
            ..Answer::default()
        };
        assert!(answer.take_question());
        answer.changing = 2;
        answer.answer(1);
        assert_eq!(answer.reply, None, "the answer predates the change");
        answer.confirm();
        assert!(!answer.take_question(), "one change is still on its way");
        answer.confirm();
        assert!(answer.take_question());
        answer.answer(2);
        assert_eq!(answer.reply, Some(2));
    }

    #[test]
    fn readings_tell_an_adjustment_from_another_device() {
        let sent = RefCell::new(Vec::new());
        let audio_only = |event| {
            if let StatusEvent::Audio(event) = event {
                sent.borrow_mut().push(event);
            }
        };
        let (_requests, inbox) = channel().expect("a socket pair");
        let stop = AtomicBool::new(false);
        let mut worker = Worker {
            send: audio_only,
            inbox: &inbox,
            stop: &stop,
            sink: Tracked::default(),
            source: Tracked::default(),
            handled: 0,
        };
        let settle = |worker: &mut Worker<'_, _>| {
            worker.sink.since = Instant::now().checked_sub(SETTLE);
        };
        worker.adopt(Device::Source, None);
        worker.adopt(Device::Sink, Some(endpoint("a", 40, false)));
        worker.adopt(Device::Sink, Some(endpoint("a", 45, false)));
        settle(&mut worker);
        worker.adopt(Device::Sink, Some(endpoint("a", 45, false)));
        worker.adopt(Device::Sink, Some(endpoint("a", 45, true)));
        worker.adopt(Device::Sink, Some(endpoint("b", 60, true)));
        worker.sink.stepped = true;
        worker.handled = 1;
        worker.adopt(Device::Sink, Some(endpoint("b", 60, true)));
        worker.adopt(Device::Sink, Some(endpoint("b", 60, true)));
        worker.disconnected();
        let readings: Vec<_> = sent
            .borrow()
            .iter()
            .map(|event| {
                (
                    event.device,
                    event.level.map(|level| (level.percent, level.muted)),
                    event.serial,
                    event.adjusted,
                )
            })
            .collect();
        assert_eq!(
            readings,
            [
                (Device::Source, None, 0, false),
                (Device::Sink, Some((40, false)), 0, false),
                // Still settling on its stored volume.
                (Device::Sink, Some((45, false)), 0, false),
                (Device::Sink, Some((45, true)), 0, true),
                (Device::Sink, Some((60, true)), 0, false),
                // A key at the end of the range moves nothing and still shows.
                (Device::Sink, Some((60, true)), 1, true),
                (Device::Sink, None, 1, false),
                (Device::Source, None, 1, false),
            ]
        );
    }

    #[test]
    fn streams_are_reported_for_the_default_device_only() {
        let sent = RefCell::new(Vec::new());
        let streams_only = |event| {
            if let StatusEvent::Streams(event) = event {
                sent.borrow_mut().push((
                    event.device,
                    event
                        .streams
                        .iter()
                        .map(|stream| (stream.index, stream.level.percent))
                        .collect::<Vec<_>>(),
                ));
            }
        };
        let (_requests, inbox) = channel().expect("a socket pair");
        let stop = AtomicBool::new(false);
        let mut worker = Worker {
            send: streams_only,
            inbox: &inbox,
            stop: &stop,
            sink: Tracked::default(),
            source: Tracked::default(),
            handled: 0,
        };
        let stream = |index, device: u8, percent| Stream {
            index,
            device: device.into(),
            volume: endpoint("any", percent, false).volume,
            muted: false,
            origin: Origin::default(),
        };
        let playing = vec![stream(1, b'a', 130), stream(2, b'b', 40)];
        worker.adopt_streams(Device::Sink, playing.clone());
        worker.adopt(Device::Sink, Some(endpoint("a", 40, false)));
        worker.adopt(Device::Sink, Some(endpoint("a", 45, false)));
        worker.adopt_streams(Device::Sink, playing);
        worker.adopt(Device::Sink, Some(endpoint("b", 45, false)));
        worker.disconnected();
        assert_eq!(
            *sent.borrow(),
            [
                (Device::Sink, vec![]),
                (Device::Sink, vec![(1, 130)]),
                (Device::Sink, vec![(2, 40)]),
                (Device::Sink, vec![]),
                (Device::Source, vec![]),
            ]
        );
    }
}
