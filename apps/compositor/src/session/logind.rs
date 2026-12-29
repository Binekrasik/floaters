//! What the compositor does through logind: locking, also before sleep, the lid and brightness.
//!
//! `loginctl lock-session` and `unlock-session`, and their `-sessions` forms, make logind emit
//! `Lock` and `Unlock` on the session's object on the system bus. A thread listens for them on
//! the session the compositor runs in and forwards them to the event loop, where `Unlock` is one
//! of the two ways out of a locked session (see [`crate::session::lock`]). In the other direction it
//! keeps the session's `LockedHint` current. logind also tells whether the lid is closed, which
//! turns the laptop's own screen off (see [`crate::outputs::lid`]), and sets the backlights the
//! brightness keys change (see [`crate::session::brightness`]).
//!
//! Before the system sleeps, logind emits `PrepareForSleep`, and the session locks. The compositor
//! holds a delay inhibitor until the locked session is on every screen, so the desktop doesn't
//! show for a moment after waking up. logind waits for at most `InhibitDelayMaxSec`, 5 seconds by
//! default, then sleeps anyway.
//!
//! logind decides who may ask for either. What this module has to rule out is a signal that
//! logind didn't send: the system bus lets any local user address a signal straight at this
//! connection, past its match rules. So a signal only counts when its sender, which the bus
//! stamps on every message, is the unique name that owns `org.freedesktop.login1`, and its path
//! and interface are those of this session, or of logind's manager for the lid and sleep. Without
//! a system bus, logind or a session, the thread retries and the signals do nothing; the session
//! never unlocks for that reason.
use super::brightness::{Adjustment, Lights};
use crate::state::State;
use anyhow::{Context as _, Result};
use futures_lite::{FutureExt as _, future};
use smithay::reexports::calloop::{LoopHandle, channel};
use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zbus::{
    Connection, MatchRule, MessageStream,
    export::ordered_stream::{self, OrderedStream, OrderedStreamExt as _},
    message,
    zvariant::{OwnedObjectPath, Value},
};

const LOGIN1: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
/// Time before the first attempt to connect again, doubled up to [`MAX_RETRY`].
const RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);
/// Signals zbus holds before it stops reading the bus. Enough for a flood from another local user
/// not to stall the few calls made while connecting.
const QUEUE: usize = 1024;
/// Brightness keys that wait for the thread; more are dropped.
const BRIGHTNESS_QUEUE: usize = 8;
/// How long a bus call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// What the listener reports to the event loop.
enum Event {
    /// Connected to logind as the session with this ID.
    Connected(String),
    Lock,
    Unlock,
    /// The lid is closed, or open.
    Lid(bool),
    /// The system is about to sleep, or woke up.
    Sleep(bool),
    /// The next sleep waits until this is dropped.
    Inhibitor(OwnedFd),
}

/// The connection to logind. Dropping it ends the listener thread.
pub(crate) struct Logind {
    locked: Arc<AtomicBool>,
    /// Wakes the thread after `locked` changed.
    changed: async_channel::Sender<()>,
    session: Option<String>,
    brightness: async_channel::Sender<Adjustment>,
    /// Delays the system's sleep while it exists.
    inhibitor: Option<OwnedFd>,
    /// Whether the system waits to sleep until the session is locked.
    falling_asleep: bool,
}

impl Logind {
    /// Changes a backlight, without waiting for it.
    pub(crate) fn adjust_brightness(&self, adjustment: Adjustment) {
        if self.brightness.try_send(adjustment).is_err() {
            tracing::debug!(?adjustment, "logind is busy; dropping a brightness key");
        }
    }

    /// Lets a system that is about to sleep do so. Call it once nothing of the desktop shows.
    pub(crate) fn allow_sleep(&mut self) {
        if std::mem::take(&mut self.falling_asleep) && self.inhibitor.take().is_some() {
            tracing::info!("the session is locked; the system may sleep");
        }
    }

    /// Publishes whether the session is locked.
    pub(crate) fn set_locked_hint(&self, locked: bool) {
        self.locked.store(locked, Ordering::Release);
        // A full queue already holds a wakeup that will read the new value.
        let _ = self.changed.try_send(());
    }

    /// The ID of the compositor's logind session, once known.
    pub(crate) fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }
}

/// Starts listening for the session's `Lock` and `Unlock`.
///
/// # Errors
/// Fails when the thread or its event source can't be created. A missing bus or logind isn't an
/// error; the thread keeps trying.
pub(crate) fn start(handle: &LoopHandle<'static, State>) -> Result<Logind> {
    let (events, source) = channel::channel();
    let (wake, changes) = async_channel::bounded(1);
    let (brightness, adjustments) = async_channel::bounded(BRIGHTNESS_QUEUE);
    let locked = Arc::new(AtomicBool::new(false));
    handle
        .insert_source(source, |event, (), state| {
            let channel::Event::Msg(event) = event else {
                return;
            };
            match event {
                Event::Connected(session) => {
                    tracing::info!(session, "following logind's Lock and Unlock");
                    if let Some(logind) = &mut state.logind {
                        logind.session = Some(session);
                    }
                }
                Event::Lock => {
                    tracing::info!("logind locks the session");
                    state.lock_and_start_locker();
                }
                Event::Unlock => state.unlock_from_logind(),
                Event::Lid(closed) => state.set_lid_closed(closed),
                Event::Sleep(asleep) => {
                    if let Some(logind) = &mut state.logind {
                        logind.falling_asleep = asleep;
                    }
                    if asleep {
                        tracing::info!("locking the session before the system sleeps");
                        state.lock_and_start_locker();
                    }
                }
                Event::Inhibitor(inhibitor) => {
                    if let Some(logind) = &mut state.logind {
                        logind.inhibitor = Some(inhibitor);
                    }
                }
            }
        })
        .map_err(|error| error.error)
        .context("register logind events")?;
    let hint = Arc::clone(&locked);
    // Not joined: the thread only holds its own bus connection and ends when `changed` closes.
    std::thread::Builder::new()
        .name("logind".into())
        .spawn(move || zbus::block_on(follow(&events, &hint, &changes, &adjustments)))
        .context("start the logind listener")?;
    Ok(Logind {
        locked,
        changed: wake,
        session: None,
        brightness,
        inhibitor: None,
        falling_asleep: false,
    })
}

/// Listens until the compositor drops its end, connecting again after failures.
async fn follow(
    events: &channel::Sender<Event>,
    locked: &AtomicBool,
    changes: &async_channel::Receiver<()>,
    adjustments: &async_channel::Receiver<Adjustment>,
) {
    let mut lights = Lights::default();
    let mut retry = RETRY;
    let mut reported = false;
    loop {
        let mut connected = false;
        match listen(
            events,
            locked,
            changes,
            adjustments,
            &mut lights,
            &mut connected,
        )
        .await
        {
            Ok(()) => return,
            Err(error) if connected || !reported => {
                tracing::warn!(
                    "loginctl can't lock or unlock this session until logind answers: {error:#}"
                );
                reported = true;
            }
            Err(error) => tracing::debug!("connect to logind: {error:#}"),
        }
        if connected {
            retry = RETRY;
        }
        let timer = async {
            async_io::Timer::after(retry).await;
            true
        };
        let closed = async {
            while changes.recv().await.is_ok() {}
            false
        };
        if !timer.or(closed).await {
            return;
        }
        retry = retry.saturating_mul(2).min(MAX_RETRY);
    }
}

async fn timed<T>(call: impl Future<Output = zbus::Result<T>>) -> Result<T> {
    async { Ok(call.await?) }
        .or(async {
            async_io::Timer::after(CALL_TIMEOUT).await;
            anyhow::bail!("the bus call timed out")
        })
        .await
}

enum Wake {
    Signal(Option<zbus::Result<zbus::Message>>),
    Hint(bool),
    Brightness(Adjustment),
    Inhibitor(Result<OwnedFd>),
}

/// Every signal [`listen`] follows, in the order the bus sent them, so a signal is judged by who
/// owned logind's name at that time.
async fn subscribe(
    connection: &Connection,
    session: &OwnedObjectPath,
) -> Result<
    impl OrderedStream<Data = zbus::Result<zbus::Message>, Ordering = message::Sequence> + Unpin,
> {
    let follow = async |rule: MatchRule<'_>, what: &'static str| {
        timed(MessageStream::for_match_rule(rule, connection, Some(QUEUE)))
            .await
            .context(what)
    };
    let signal = || MatchRule::builder().msg_type(message::Type::Signal);
    let owners = signal()
        .sender(BUS)?
        .interface(BUS)?
        .member("NameOwnerChanged")?
        .add_arg(LOGIN1)?
        .build();
    let session = signal()
        .sender(LOGIN1)?
        .interface(SESSION)?
        .path(session.as_str())?
        .build();
    let sleep = signal()
        .sender(LOGIN1)?
        .interface(MANAGER)?
        .path(MANAGER_PATH)?
        .member("PrepareForSleep")?
        .build();
    let properties = signal()
        .sender(LOGIN1)?
        .interface(PROPERTIES)?
        .path(MANAGER_PATH)?
        .add_arg(MANAGER)?
        .build();
    Ok(ordered_stream::join(
        ordered_stream::join(
            follow(owners, "follow logind's bus name").await?,
            follow(session, "subscribe to the session's signals").await?,
        ),
        ordered_stream::join(
            follow(sleep, "follow the system's sleep").await?,
            follow(properties, "follow logind's properties").await?,
        ),
    ))
}

/// Serves one bus connection. Returns `Ok` when the compositor dropped its end.
async fn listen(
    events: &channel::Sender<Event>,
    locked: &AtomicBool,
    changes: &async_channel::Receiver<()>,
    adjustments: &async_channel::Receiver<Adjustment>,
    lights: &mut Lights,
    connected: &mut bool,
) -> Result<()> {
    let connection = timed(Connection::system())
        .await
        .context("connect to the system bus")?;
    let (session, path) = session(&connection).await?;
    let mut signals = subscribe(&connection, &path).await?;
    // Read after subscribing to its changes, so no change is missed.
    let mut owner = owner(&connection).await?;
    let _ = events.send(Event::Connected(session));
    *connected = true;
    match lid_closed(&connection).await {
        Ok(closed) => {
            let _ = events.send(Event::Lid(closed));
        }
        Err(error) => tracing::warn!("logind doesn't report the laptop lid: {error:#}"),
    }
    set_hint(&connection, &path, locked).await;
    // Keys pressed while logind was away are stale.
    while adjustments.try_recv().is_ok() {}
    let mut inhibiting = Some(Box::pin(inhibit_sleep(&connection)));
    loop {
        // Nothing here waits for a reply: zbus stops reading the bus while a queue of signals is
        // full, and any local user can fill one. The reply to `Inhibit` is awaited next to the
        // signals for that reason. Signals come last so that a flood can't hold the rest back.
        let wake = async { Wake::Hint(changes.recv().await.is_ok()) }
            .or(async {
                let Some(call) = &mut inhibiting else {
                    return future::pending().await;
                };
                Wake::Inhibitor(call.as_mut().await)
            })
            .or(async {
                match adjustments.recv().await {
                    Ok(adjustment) => Wake::Brightness(adjustment),
                    // `changes` closes along with it and ends the loop.
                    Err(_) => future::pending().await,
                }
            })
            .or(async { Wake::Signal(signals.next().await) })
            .await;
        match wake {
            Wake::Signal(message) => {
                let message = message.context("the system bus closed the connection")??;
                let header = message.header();
                // Only the bus itself can send under this name.
                if header.sender().is_some_and(|name| name == BUS)
                    && header
                        .member()
                        .is_some_and(|name| name == "NameOwnerChanged")
                {
                    let (_, _, new): (String, String, String) = message.body().deserialize()?;
                    owner = Some(new).filter(|new| !new.is_empty());
                    tracing::info!(running = owner.is_some(), "logind's bus name changed hands");
                    if owner.is_some() {
                        set_hint(&connection, &path, locked).await;
                        inhibiting = Some(Box::pin(inhibit_sleep(&connection)));
                    }
                } else if let Some(event) = session_event(&message, owner.as_deref(), path.as_str())
                    .or_else(|| lid_event(&message, owner.as_deref()))
                    .or_else(|| sleep_event(&message, owner.as_deref()))
                {
                    // The last inhibitor went when the system fell asleep.
                    if matches!(event, Event::Sleep(false)) {
                        inhibiting = Some(Box::pin(inhibit_sleep(&connection)));
                    }
                    if events.send(event).is_err() {
                        return Ok(());
                    }
                }
            }
            Wake::Hint(true) => set_hint(&connection, &path, locked).await,
            Wake::Hint(false) => return Ok(()),
            Wake::Inhibitor(inhibitor) => {
                inhibiting = None;
                match inhibitor {
                    Ok(inhibitor) => {
                        let _ = events.send(Event::Inhibitor(inhibitor));
                    }
                    Err(error) => tracing::warn!(
                        "the system may sleep before the lock screen shows: {error:#}"
                    ),
                }
            }
            Wake::Brightness(adjustment) => {
                set_brightness(&connection, &path, lights, adjustment).await;
            }
        }
    }
}

/// The event in `message` when `owner`, the connection that owns logind's name, sent it for the
/// session at `path`; see the module documentation.
fn session_event(message: &zbus::Message, owner: Option<&str>, path: &str) -> Option<Event> {
    let header = message.header();
    let event = match header.member()?.as_str() {
        "Lock" => Event::Lock,
        "Unlock" => Event::Unlock,
        _ => return None,
    };
    if !is_from(&header, owner, path, SESSION) {
        // Once is enough to notice; the sender decides how often this happens.
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                sender = header.sender().map(zbus::names::UniqueName::as_str),
                "ignoring session lock signals that logind didn't send"
            );
        }
        return None;
    }
    Some(event)
}

/// The lid's new state in `message`, when `owner` sent it as a change of logind's properties.
fn lid_event(message: &zbus::Message, owner: Option<&str>) -> Option<Event> {
    let header = message.header();
    if header.member()? != "PropertiesChanged" || !is_from(&header, owner, MANAGER_PATH, PROPERTIES)
    {
        return None;
    }
    let body = message.body();
    let (interface, changed, _): (&str, HashMap<&str, Value<'_>>, Vec<&str>) =
        body.deserialize().ok()?;
    match changed.get("LidClosed") {
        Some(Value::Bool(closed)) if interface == MANAGER => Some(Event::Lid(*closed)),
        _ => None,
    }
}

/// The start or end of the system's sleep in `message`, when `owner` sent it.
fn sleep_event(message: &zbus::Message, owner: Option<&str>) -> Option<Event> {
    let header = message.header();
    if header.member()? != "PrepareForSleep" || !is_from(&header, owner, MANAGER_PATH, MANAGER) {
        return None;
    }
    message.body().deserialize().ok().map(Event::Sleep)
}

/// Whether `header` is of a signal that the connection `owner` sent for `interface` at `path`.
fn is_from(header: &message::Header<'_>, owner: Option<&str>, path: &str, interface: &str) -> bool {
    owner.is_some()
        && header.message_type() == message::Type::Signal
        && header.sender().map(zbus::names::UniqueName::as_str) == owner
        && header.interface().is_some_and(|name| name == interface)
        && header.path().is_some_and(|sent| sent.as_str() == path)
}

/// Whether logind sees the lid closed. A machine without a lid counts as open.
async fn lid_closed(connection: &Connection) -> Result<bool> {
    let reply = timed(connection.call_method(
        Some(LOGIN1),
        MANAGER_PATH,
        Some(PROPERTIES),
        "Get",
        &(MANAGER, "LidClosed"),
    ))
    .await?;
    let closed: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
    Ok(bool::try_from(closed)?)
}

/// The unique name that owns logind's bus name.
async fn owner(connection: &Connection) -> Result<Option<String>> {
    let reply = timed(connection.call_method(
        Some(BUS),
        "/org/freedesktop/DBus",
        Some(BUS),
        "GetNameOwner",
        &(LOGIN1,),
    ))
    .await
    .context("find logind on the system bus")?;
    Ok(Some(reply.body().deserialize()?))
}

/// Makes the system wait before it sleeps, for as long as the returned descriptor is open.
async fn inhibit_sleep(connection: &Connection) -> Result<OwnedFd> {
    let reply = timed(connection.call_method(
        Some(LOGIN1),
        MANAGER_PATH,
        Some(MANAGER),
        "Inhibit",
        &("sleep", "Floaters", "Locking the screen", "delay"),
    ))
    .await
    .context("delay the system's sleep")?;
    let inhibitor: zbus::zvariant::OwnedFd = reply.body().deserialize()?;
    Ok(inhibitor.into())
}

/// Changes the backlights `adjustment` is about. Doesn't ask for a reply, so a refusal only shows
/// in the light staying as it is.
async fn set_brightness(
    connection: &Connection,
    path: &OwnedObjectPath,
    lights: &mut Lights,
    adjustment: Adjustment,
) {
    let targets = lights.adjust(adjustment);
    if targets.is_empty() {
        tracing::debug!(?adjustment, "this machine has no such backlight");
    }
    for target in targets {
        let send = async {
            let call = zbus::Message::method_call(path.as_str(), "SetBrightness")?
                .destination(LOGIN1)?
                .interface(SESSION)?
                .with_flags(message::Flags::NoReplyExpected)?
                .build(&(target.subsystem, target.device.as_str(), target.level))?;
            connection.send(&call).await
        };
        if let Err(error) = timed(send).await {
            tracing::warn!(?target, "set the brightness: {error:#}");
        }
    }
}

/// Publishes the lock state. Doesn't ask for a reply; logind refuses only other users' hints.
async fn set_hint(connection: &Connection, path: &OwnedObjectPath, locked: &AtomicBool) {
    let hint = locked.load(Ordering::Acquire);
    let send = async {
        let call = zbus::Message::method_call(path.as_str(), "SetLockedHint")?
            .destination(LOGIN1)?
            .interface(SESSION)?
            .with_flags(message::Flags::NoReplyExpected)?
            .build(&(hint,))?;
        connection.send(&call).await
    };
    if let Err(error) = timed(send).await {
        tracing::warn!(hint, "set the session's LockedHint: {error:#}");
    }
}

/// The logind session that contains this process, or the one `XDG_SESSION_ID` names when there
/// is none, as under uwsm, which runs the compositor as a user service.
async fn session(connection: &Connection) -> Result<(String, OwnedObjectPath)> {
    let by_process = timed(connection.call_method(
        Some(LOGIN1),
        MANAGER_PATH,
        Some(MANAGER),
        "GetSessionByPID",
        &(std::process::id(),),
    ))
    .await;
    let reply = match by_process {
        Ok(reply) => reply,
        Err(error) => {
            let id = std::env::var("XDG_SESSION_ID")
                .ok()
                .filter(|id| valid_session_id(id))
                .ok_or(error)
                .context("find the logind session")?;
            timed(connection.call_method(
                Some(LOGIN1),
                MANAGER_PATH,
                Some(MANAGER),
                "GetSession",
                &(id,),
            ))
            .await
            .context("find the logind session XDG_SESSION_ID names")?
        }
    };
    let path: OwnedObjectPath = reply.body().deserialize()?;
    let reply = timed(connection.call_method(
        Some(LOGIN1),
        path.as_str(),
        Some(PROPERTIES),
        "Get",
        &(SESSION, "Id"),
    ))
    .await
    .context("read the logind session's ID")?;
    let id: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
    Ok((String::try_from(id)?, path))
}

/// Whether `id` looks like a logind session ID, which is short and alphanumeric.
fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/org/freedesktop/login1/session/_33";

    fn signal(sender: &str, path: &str, interface: &str, member: &str) -> zbus::Message {
        zbus::Message::signal(path, interface, member)
            .and_then(|builder| builder.sender(sender))
            .and_then(|builder| builder.build(&()))
            .expect("valid signal")
    }

    #[test]
    fn only_loginds_own_signals_for_this_session_count() {
        let event = |message: &zbus::Message, owner| session_event(message, owner, PATH);
        let unlock = signal(":1.4", PATH, SESSION, "Unlock");
        assert!(matches!(event(&unlock, Some(":1.4")), Some(Event::Unlock)));
        assert!(matches!(
            event(&signal(":1.4", PATH, SESSION, "Lock"), Some(":1.4")),
            Some(Event::Lock)
        ));
        assert!(event(&unlock, Some(":1.5")).is_none(), "another sender");
        assert!(event(&unlock, None).is_none(), "logind isn't running");
        let other = "/org/freedesktop/login1/session/_34";
        assert!(event(&signal(":1.4", other, SESSION, "Unlock"), Some(":1.4")).is_none());
        assert!(event(&signal(":1.4", PATH, MANAGER, "Unlock"), Some(":1.4")).is_none());
        assert!(event(&signal(":1.4", PATH, SESSION, "PauseDevice"), Some(":1.4")).is_none());
    }

    #[test]
    fn only_loginds_own_lid_changes_count() {
        let change = |sender: &str, interface: &str, property: &str, value: Value<'_>| {
            let changed = HashMap::from([(property, value)]);
            zbus::Message::signal(MANAGER_PATH, PROPERTIES, "PropertiesChanged")
                .and_then(|builder| builder.sender(sender))
                .and_then(|builder| builder.build(&(interface, changed, Vec::<&str>::new())))
                .expect("valid signal")
        };
        let closed = change(":1.4", MANAGER, "LidClosed", Value::Bool(true));
        assert!(matches!(
            lid_event(&closed, Some(":1.4")),
            Some(Event::Lid(true))
        ));
        let opened = change(":1.4", MANAGER, "LidClosed", Value::Bool(false));
        assert!(matches!(
            lid_event(&opened, Some(":1.4")),
            Some(Event::Lid(false))
        ));
        assert!(lid_event(&closed, Some(":1.5")).is_none(), "another sender");
        assert!(lid_event(&closed, None).is_none(), "logind isn't running");
        for other in [
            change(":1.4", SESSION, "LidClosed", Value::Bool(true)),
            change(":1.4", MANAGER, "Docked", Value::Bool(true)),
            change(":1.4", MANAGER, "LidClosed", Value::U32(1)),
        ] {
            assert!(lid_event(&other, Some(":1.4")).is_none());
        }
        let malformed = signal(":1.4", MANAGER_PATH, PROPERTIES, "PropertiesChanged");
        assert!(lid_event(&malformed, Some(":1.4")).is_none());
    }

    #[test]
    fn only_loginds_own_sleep_signals_count() {
        let sleep = |sender: &str, path: &str, asleep: bool| {
            zbus::Message::signal(path, MANAGER, "PrepareForSleep")
                .and_then(|builder| builder.sender(sender))
                .and_then(|builder| builder.build(&(asleep,)))
                .expect("valid signal")
        };
        for asleep in [true, false] {
            let signal = sleep(":1.4", MANAGER_PATH, asleep);
            assert!(matches!(
                sleep_event(&signal, Some(":1.4")),
                Some(Event::Sleep(value)) if value == asleep
            ));
            assert!(
                sleep_event(&signal, Some(":1.5")).is_none(),
                "another sender"
            );
            assert!(sleep_event(&signal, None).is_none(), "logind isn't running");
        }
        assert!(sleep_event(&sleep(":1.4", PATH, true), Some(":1.4")).is_none());
        let malformed = signal(":1.4", MANAGER_PATH, MANAGER, "PrepareForSleep");
        assert!(sleep_event(&malformed, Some(":1.4")).is_none());
    }

    #[test]
    fn session_ids_from_the_environment_are_short_and_alphanumeric() {
        assert!(valid_session_id("3"));
        assert!(valid_session_id("c2"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("../3"));
        assert!(!valid_session_id(&"9".repeat(65)));
    }
}
