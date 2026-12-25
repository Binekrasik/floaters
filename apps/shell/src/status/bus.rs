//! What the status workers share: staying connected to the system bus, calling services on it, and
//! queueing their signals.
use futures_lite::{Stream, StreamExt as _, future, stream};
use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use zbus::{
    Connection, MatchRule, Message, MessageStream,
    message::Type as MessageType,
    proxy::{Builder as ProxyBuilder, CacheProperties, MethodFlags},
    zvariant::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedValue},
};

/// How long a service gets to answer one call.
pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a worker looks for the service stopping.
pub(super) const STOP_POLL: Duration = Duration::from_millis(250);
/// How long a worker waits before connecting to the system bus again.
const RETRY: Duration = Duration::from_secs(10);
/// Signals the bus connection holds for one match rule. A full queue also holds up replies, so
/// [`Signals::during`] empties it while a call is on its way.
const SIGNAL_CAPACITY: usize = 64;

pub(super) const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub(super) const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";

/// An object's properties by interface.
pub(super) type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;
/// Everything a service's object manager lists, by path.
pub(super) type Objects = HashMap<OwnedObjectPath, Interfaces>;

/// Runs `follow` until `stop` is set, starting it again [`RETRY`] after it lost the connection.
/// `follow` returns `Ok` once `stop` is set. `what` names the worker's subject in the log.
pub(super) async fn stay_connected(
    what: &str,
    stop: &AtomicBool,
    mut follow: impl AsyncFnMut() -> zbus::Result<()>,
) {
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let Err(error) = follow().await else {
            return;
        };
        if !warned {
            eprintln!("floaters-shell: {what} status unavailable: {error}");
            warned = true;
        }
        let mut waited = Duration::ZERO;
        while waited < RETRY && !stop.load(Ordering::Relaxed) {
            async_io::Timer::after(STOP_POLL).await;
            waited += STOP_POLL;
        }
    }
}

/// The error of a bus connection that ended.
pub(super) fn closed() -> zbus::Error {
    zbus::Error::Failure("the system bus connection closed".to_owned())
}

/// Calls `method` of a service that is already running, or returns `None` when it isn't, refuses or
/// takes longer than [`CALL_TIMEOUT`].
pub(super) async fn call<B, R>(
    connection: &Connection,
    (service, path, interface): (&str, &str, &str),
    method: &str,
    arguments: &B,
) -> Option<R>
where
    B: serde::Serialize + DynamicType,
    R: for<'d> DynamicDeserialize<'d>,
{
    let reply = async {
        let proxy: zbus::Proxy<'_> = ProxyBuilder::new(connection)
            .destination(service)
            .ok()?
            .path(path)
            .ok()?
            .interface(interface)
            .ok()?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .ok()?;
        proxy
            .call_with_flags(method, MethodFlags::NoAutoStart.into(), arguments)
            .await
            .ok()?
    };
    future::or(reply, async {
        async_io::Timer::after(CALL_TIMEOUT).await;
        None
    })
    .await
}

/// Every object of `service`, whose object manager is at `path`.
pub(super) async fn objects(connection: &Connection, service: &str, path: &str) -> Option<Objects> {
    let manager = (service, path, OBJECT_MANAGER);
    call(connection, manager, "GetManagedObjects", &()).await
}

/// The names of the properties a `PropertiesChanged` signal reports, with their interface.
pub(super) fn changed_properties(message: &Message) -> Option<(String, Vec<String>)> {
    let body = message.body();
    let (interface, changed, dropped): (String, HashMap<String, OwnedValue>, Vec<String>) =
        body.deserialize().ok()?;
    Some((interface, changed.into_keys().chain(dropped).collect()))
}

/// The signals of one service that matter to a worker, in order.
pub(super) struct Signals<T> {
    messages: Pin<Box<dyn Stream<Item = zbus::Result<Message>>>>,
    /// What a message means to the worker, if anything.
    read: fn(&Message) -> Option<T>,
    waiting: VecDeque<T>,
}

impl<T> Signals<T> {
    /// Subscribes to `rules` and to `service` starting and stopping.
    ///
    /// # Errors
    /// When the bus refuses a rule or the connection ended.
    pub(super) async fn subscribe(
        connection: &Connection,
        service: &'static str,
        rules: impl IntoIterator<Item = MatchRule<'static>>,
        read: fn(&Message) -> Option<T>,
    ) -> zbus::Result<Self> {
        let owner = signal_rule()
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .add_arg(service)?
            .build();
        let mut messages: Pin<Box<dyn Stream<Item = zbus::Result<Message>>>> =
            Box::pin(MessageStream::for_match_rule(owner, connection, Some(4)).await?);
        for rule in rules {
            let more =
                MessageStream::for_match_rule(rule, connection, Some(SIGNAL_CAPACITY)).await?;
            messages = Box::pin(stream::race(messages, more));
        }
        Ok(Self {
            messages,
            read,
            waiting: VecDeque::new(),
        })
    }

    /// The next signal, or `None` once the connection ended. Dropping the future loses nothing.
    pub(super) async fn next(&mut self) -> Option<T> {
        loop {
            if let Some(signal) = self.waiting.pop_front() {
                return Some(signal);
            }
            if let Some(signal) = (self.read)(&self.messages.next().await?.ok()?) {
                return Some(signal);
            }
        }
    }

    /// Signals that arrived already.
    pub(super) fn take_waiting(&mut self) -> VecDeque<T> {
        std::mem::take(&mut self.waiting)
    }

    /// Waits for `call` while queueing signals, and then queues those that arrived before its
    /// reply.
    pub(super) async fn during<R>(&mut self, call: impl Future<Output = R>) -> R {
        let queue = async {
            while let Some(Ok(message)) = self.messages.next().await {
                self.waiting.extend((self.read)(&message));
            }
            future::pending().await
        };
        let result = future::or(call, queue).await;
        while let Some(Some(Ok(message))) = future::poll_once(self.messages.next()).await {
            self.waiting.extend((self.read)(&message));
        }
        result
    }
}

/// A match rule for signals, to complete with what they come from.
pub(super) fn signal_rule() -> zbus::match_rule::Builder<'static> {
    MatchRule::builder().msg_type(MessageType::Signal)
}
