//! The D-Bus side of the notification area, on its own thread.
//!
//! The thread owns `org.kde.StatusNotifierWatcher` when nothing else does, so applications find
//! a tray to register with. When another watcher already runs, it registers with that one as a
//! host instead. Either way it registers `org.kde.StatusNotifierHost-<pid>`, reads each item's
//! properties, follows their change signals and drops items whose bus name goes away.
//!
//! Every call to an application has a timeout, so a hung application only delays the others.
//! The thread ends when the shell drops its request channel or the service stops.
use super::{MenuNode, PIXMAP_SIZE, TrayEvent, TrayIcon, TrayItem, TrayRequest, TrayStatus};
use futures_lite::{StreamExt as _, future};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use thornyui::Image;
use zbus::{
    Connection, MatchRule, MessageStream, fdo, interface,
    message::{Header, Type as MessageType},
    object_server::SignalEmitter,
    zvariant::{OwnedValue, Value},
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_INTERFACE: &str = "com.canonical.dbusmenu";
/// How long an application gets to answer one call.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the thread looks for the service stopping.
const STOP_POLL: Duration = Duration::from_millis(250);
/// Items followed at once; more registrations are ignored.
const MAX_ITEMS: usize = 64;
/// Rows read from one menu, all levels together.
const MAX_MENU_ROWS: usize = 256;
const MAX_MENU_DEPTH: usize = 4;
const MAX_TEXT: usize = 256;

/// Runs the host until `requests` closes or `stop` is set. Errors end the tray quietly: a
/// session without a bus simply has no tray icons.
pub(crate) fn run(
    send: impl Fn(TrayEvent),
    requests: &async_channel::Receiver<TrayRequest>,
    stop: &AtomicBool,
) {
    if let Err(error) = zbus::block_on(host(&send, requests, stop)) {
        eprintln!("floaters-shell: notification area unavailable: {error}");
    }
}

/// A registration the watcher interface received, for the host loop.
struct Registered(String);

/// The watcher this process serves when no other runs.
struct Watcher {
    items: Arc<Mutex<Vec<String>>>,
    registered: async_channel::Sender<Registered>,
}

#[expect(
    clippy::unused_self,
    reason = "zbus passes every interface member `&self`"
)]
#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::Failed("no sender".to_owned()))?;
        let address = item_address(sender.as_str(), service)
            .ok_or_else(|| fdo::Error::InvalidArgs("not a bus name or path".to_owned()))?;
        {
            let mut items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
            if items.contains(&address) {
                return Ok(());
            }
            if items.len() >= MAX_ITEMS {
                return Err(fdo::Error::LimitsExceeded("too many items".to_owned()));
            }
            items.push(address.clone());
        }
        Self::status_notifier_item_registered(&emitter, &address).await?;
        self.registered
            .send(Registered(address))
            .await
            .map_err(|_| fdo::Error::Failed("the tray stopped".to_owned()))
    }

    async fn register_status_notifier_host(
        &self,
        service: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        // Any host may register; which one does not matter.
        let _ = service;
        Self::status_notifier_host_registered(&emitter).await?;
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Where an item lives: `service` is either the item's bus name, at the standard path, or the
/// path of an item on the sender's connection, as libappindicator registers.
fn item_address(sender: &str, service: &str) -> Option<String> {
    if service.starts_with('/') {
        zbus::zvariant::ObjectPath::try_from(service).ok()?;
        Some(format!("{sender}{service}"))
    } else if zbus::names::BusName::try_from(service).is_ok() {
        Some(format!("{service}{ITEM_PATH}"))
    } else {
        None
    }
}

/// The bus name and object path of an address.
fn split_address(address: &str) -> (&str, &str) {
    address
        .find('/')
        .map_or((address, ITEM_PATH), |slash| address.split_at(slash))
}

/// What one turn of the host loop woke for.
enum Wake {
    Registered(String),
    Unregistered(String),
    OwnerGone(String),
    ItemChanged(String),
    Request(TrayRequest),
    Tick,
    Closed,
}

/// A followed item: where its signals come from.
struct Followed {
    /// The connection's unique name, which item signals carry as their sender.
    unique: String,
}

/// The streams the host loop waits on, besides the shell's requests.
struct Streams {
    registered: async_channel::Receiver<Registered>,
    owners: fdo::NameOwnerChangedStream,
    item_signals: MessageStream,
    watcher_signals: MessageStream,
}

impl Streams {
    async fn open(
        connection: &Connection,
        registered: async_channel::Receiver<Registered>,
    ) -> zbus::Result<Self> {
        let owners = fdo::DBusProxy::new(connection)
            .await?
            .receive_name_owner_changed()
            .await?;
        let item_signals = MessageStream::for_match_rule(
            MatchRule::builder()
                .msg_type(MessageType::Signal)
                .interface(ITEM_INTERFACE)?
                .build(),
            connection,
            Some(64),
        )
        .await?;
        let watcher_signals = MessageStream::for_match_rule(
            MatchRule::builder()
                .msg_type(MessageType::Signal)
                .sender(WATCHER)?
                .interface(WATCHER)?
                .build(),
            connection,
            Some(64),
        )
        .await?;
        Ok(Self {
            registered,
            owners,
            item_signals,
            watcher_signals,
        })
    }

    /// Waits for the next thing to do, or for [`STOP_POLL`] to pass.
    async fn next(&mut self, requests: &async_channel::Receiver<TrayRequest>) -> Wake {
        let registered = async {
            self.registered
                .recv()
                .await
                .map_or(Wake::Tick, |Registered(address)| Wake::Registered(address))
        };
        let owners = async {
            let Some(change) = self.owners.next().await else {
                return Wake::Closed;
            };
            change.args().ok().map_or(Wake::Tick, |args| {
                if args.new_owner().is_none() {
                    Wake::OwnerGone(args.name().to_string())
                } else {
                    Wake::Tick
                }
            })
        };
        let item_signals = async {
            match self.item_signals.next().await {
                Some(Ok(message)) => message
                    .header()
                    .sender()
                    .map_or(Wake::Tick, |sender| Wake::ItemChanged(sender.to_string())),
                Some(Err(_)) => Wake::Tick,
                None => Wake::Closed,
            }
        };
        let watcher_signals = async {
            match self.watcher_signals.next().await {
                Some(Ok(message)) => watcher_signal(&message),
                Some(Err(_)) => Wake::Tick,
                None => Wake::Closed,
            }
        };
        let request = async { requests.recv().await.map_or(Wake::Closed, Wake::Request) };
        let tick = async {
            async_io::Timer::after(STOP_POLL).await;
            Wake::Tick
        };
        future::or(
            registered,
            future::or(
                owners,
                future::or(
                    item_signals,
                    future::or(watcher_signals, future::or(request, tick)),
                ),
            ),
        )
        .await
    }
}

/// Registers as a host with the watcher another process runs, and returns the addresses of
/// the items it already knows.
async fn join_watcher(connection: &Connection, host_name: &str) -> zbus::Result<Vec<String>> {
    timed(connection.call_method(
        Some(WATCHER),
        WATCHER_PATH,
        Some(WATCHER),
        "RegisterStatusNotifierHost",
        &(host_name,),
    ))
    .await?;
    let reply = timed(connection.call_method(
        Some(WATCHER),
        WATCHER_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(WATCHER, "RegisteredStatusNotifierItems"),
    ))
    .await?;
    let value: OwnedValue = reply.body().deserialize()?;
    let Value::Array(array) = &*value else {
        return Ok(Vec::new());
    };
    // A watcher lists bus names, or bus names with their paths.
    Ok(array
        .iter()
        .filter_map(|value| match value {
            Value::Str(text) if text.contains('/') => Some(text.as_str().to_owned()),
            Value::Str(text) => Some(format!("{text}{ITEM_PATH}")),
            _ => None,
        })
        .collect())
}

async fn host(
    send: &impl Fn(TrayEvent),
    requests: &async_channel::Receiver<TrayRequest>,
    stop: &AtomicBool,
) -> zbus::Result<()> {
    let connection = Connection::session().await?;
    let items = Arc::new(Mutex::new(Vec::new()));
    let (registered_sender, registered) = async_channel::bounded(MAX_ITEMS);
    connection
        .object_server()
        .at(
            WATCHER_PATH,
            Watcher {
                items: Arc::clone(&items),
                registered: registered_sender,
            },
        )
        .await?;
    let mut streams = Streams::open(&connection, registered).await?;
    let owned = connection
        .request_name_with_flags(WATCHER, fdo::RequestNameFlags::DoNotQueue.into())
        .await;
    let host_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
    connection.request_name(host_name.as_str()).await?;
    let known = if matches!(owned, Ok(fdo::RequestNameReply::PrimaryOwner)) {
        let emitter = SignalEmitter::new(&connection, WATCHER_PATH)?;
        Watcher::status_notifier_host_registered(&emitter).await?;
        Vec::new()
    } else {
        join_watcher(&connection, &host_name).await?
    };
    let mut followed: HashMap<String, Followed> = HashMap::new();
    for address in known {
        follow(&connection, send, &mut followed, address).await;
    }
    while !stop.load(Ordering::Relaxed) {
        match streams.next(requests).await {
            Wake::Registered(address) => {
                follow(&connection, send, &mut followed, address).await;
            }
            Wake::Unregistered(service) => {
                let gone: Vec<String> = followed
                    .keys()
                    .filter(|address| **address == service || split_address(address).0 == service)
                    .cloned()
                    .collect();
                for address in gone {
                    followed.remove(&address);
                    send(TrayEvent::Removed(address));
                }
            }
            Wake::OwnerGone(name) => {
                let gone: Vec<String> = followed
                    .iter()
                    .filter(|(address, item)| {
                        item.unique == name || split_address(address).0 == name
                    })
                    .map(|(address, _)| address.clone())
                    .collect();
                for address in gone {
                    followed.remove(&address);
                    items
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .retain(|candidate| *candidate != address);
                    if let Ok(emitter) = SignalEmitter::new(&connection, WATCHER_PATH) {
                        Watcher::status_notifier_item_unregistered(&emitter, &address)
                            .await
                            .ok();
                    }
                    send(TrayEvent::Removed(address));
                }
            }
            Wake::ItemChanged(sender) => {
                let refreshed: Vec<String> = followed
                    .iter()
                    .filter(|(_, item)| item.unique == sender)
                    .map(|(address, _)| address.clone())
                    .collect();
                for address in refreshed {
                    if let Some(item) = read_item(&connection, &address).await {
                        send(TrayEvent::Item(Box::new(item)));
                    }
                }
            }
            Wake::Request(request) => serve(&connection, send, request).await,
            Wake::Tick => {}
            Wake::Closed => break,
        }
    }
    Ok(())
}

/// What a signal from an external watcher means.
fn watcher_signal(message: &zbus::Message) -> Wake {
    let header = message.header();
    let Some(member) = header.member() else {
        return Wake::Tick;
    };
    let Ok((service,)) = message.body().deserialize::<(String,)>() else {
        return Wake::Tick;
    };
    match member.as_str() {
        "StatusNotifierItemRegistered" => Wake::Registered(if service.contains('/') {
            service
        } else {
            format!("{service}{ITEM_PATH}")
        }),
        "StatusNotifierItemUnregistered" => Wake::Unregistered(service),
        _ => Wake::Tick,
    }
}

/// Starts following the item at `address` and reports it.
async fn follow(
    connection: &Connection,
    send: &impl Fn(TrayEvent),
    followed: &mut HashMap<String, Followed>,
    address: String,
) {
    if followed.contains_key(&address) || followed.len() >= MAX_ITEMS {
        return;
    }
    let (bus, _) = split_address(&address);
    let unique = if bus.starts_with(':') {
        bus.to_owned()
    } else {
        let Ok(reply) = timed(connection.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(bus,),
        ))
        .await
        else {
            return;
        };
        let Ok(owner) = reply.body().deserialize::<String>() else {
            return;
        };
        owner
    };
    let Some(item) = read_item(connection, &address).await else {
        return;
    };
    followed.insert(address, Followed { unique });
    send(TrayEvent::Item(Box::new(item)));
}

/// Runs a shell request against its item. Failures are the application's; nothing to report.
async fn serve(connection: &Connection, send: &impl Fn(TrayEvent), request: TrayRequest) {
    match request {
        TrayRequest::Activate { address, x, y } => {
            call_item(connection, &address, "Activate", &(x, y)).await;
        }
        TrayRequest::SecondaryActivate { address, x, y } => {
            call_item(connection, &address, "SecondaryActivate", &(x, y)).await;
        }
        TrayRequest::Scroll { address, delta } => {
            call_item(connection, &address, "Scroll", &(delta, "vertical")).await;
        }
        TrayRequest::Menu { address, token } => {
            let nodes = read_menu(connection, &address).await.unwrap_or_default();
            send(TrayEvent::Menu {
                address,
                token,
                nodes,
            });
        }
        TrayRequest::MenuClicked { address, id } => {
            if let Some((bus, path)) = menu_path(connection, &address).await {
                let event = (id, "clicked", Value::I32(0), 0_u32);
                timed(connection.call_method(
                    Some(bus.as_str()),
                    path.as_str(),
                    Some(MENU_INTERFACE),
                    "Event",
                    &event,
                ))
                .await
                .ok();
            }
        }
    }
}

async fn call_item<B>(connection: &Connection, address: &str, method: &str, body: &B)
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let (bus, path) = split_address(address);
    timed(connection.call_method(Some(bus), path, Some(ITEM_INTERFACE), method, body))
        .await
        .ok();
}

/// `call` with [`CALL_TIMEOUT`].
async fn timed<T>(call: impl Future<Output = zbus::Result<T>>) -> zbus::Result<T> {
    future::or(call, async {
        async_io::Timer::after(CALL_TIMEOUT).await;
        Err(zbus::Error::Failure(
            "the application did not answer".to_owned(),
        ))
    })
    .await
}

async fn properties(
    connection: &Connection,
    address: &str,
    interface: &str,
) -> Option<HashMap<String, OwnedValue>> {
    let (bus, path) = split_address(address);
    let reply = timed(connection.call_method(
        Some(bus),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &(interface,),
    ))
    .await
    .ok()?;
    reply.body().deserialize().ok()
}

/// Reads an item's properties into a [`TrayItem`].
async fn read_item(connection: &Connection, address: &str) -> Option<TrayItem> {
    let properties = properties(connection, address, ITEM_INTERFACE).await?;
    let text = |name: &str| {
        properties
            .get(name)
            .and_then(|value| string(value))
            .unwrap_or_default()
    };
    let status = match text("Status").as_str() {
        "Passive" => TrayStatus::Passive,
        "NeedsAttention" => TrayStatus::NeedsAttention,
        _ => TrayStatus::Active,
    };
    let theme_path = text("IconThemePath");
    let (name, pixmap) = if status == TrayStatus::NeedsAttention
        && (!text("AttentionIconName").is_empty() || properties.contains_key("AttentionIconPixmap"))
    {
        ("AttentionIconName", "AttentionIconPixmap")
    } else {
        ("IconName", "IconPixmap")
    };
    let icon_name = text(name);
    let icon = if icon_name.is_empty() {
        properties
            .get(pixmap)
            .and_then(|value| pixmap_image(value))
            .map_or(TrayIcon::None, TrayIcon::Pixmap)
    } else {
        TrayIcon::Named(resolve_icon(&icon_name, &theme_path))
    };
    let title = bounded(&text("Title"));
    let id = text("Id");
    let tooltip = properties
        .get("ToolTip")
        .and_then(|value| tooltip(value))
        .unwrap_or_default();
    Some(TrayItem {
        address: address.to_owned(),
        key: super::tray_key(&id, &title),
        title,
        tooltip,
        icon,
        status,
        has_menu: properties.get("Menu").is_some_and(
            |value| matches!(&**value, Value::ObjectPath(path) if path.as_str() != "/"),
        ),
        item_is_menu: properties
            .get("ItemIsMenu")
            .is_some_and(|value| matches!(&**value, Value::Bool(true))),
    })
}

fn string(value: &Value<'_>) -> Option<String> {
    match value {
        Value::Str(text) => Some(text.as_str().to_owned()),
        Value::ObjectPath(path) => Some(path.as_str().to_owned()),
        Value::Value(inner) => string(inner),
        _ => None,
    }
}

/// `text` cut to [`MAX_TEXT`] characters, without control characters or markup tags.
fn bounded(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for character in text.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if in_tag => {}
            '\n' | '\t' => out.push(' '),
            _ if character.is_control() => {}
            _ => out.push(character),
        }
        if out.chars().count() >= MAX_TEXT {
            break;
        }
    }
    out.trim().to_owned()
}

/// The title and description of a `ToolTip` property, `(sa(iiay)ss)`.
fn tooltip(value: &Value<'_>) -> Option<String> {
    let Value::Structure(structure) = value else {
        return None;
    };
    let fields = structure.fields();
    let title = fields.get(2).and_then(string).unwrap_or_default();
    let description = fields.get(3).and_then(string).unwrap_or_default();
    let text = match (title.is_empty(), description.is_empty()) {
        (false, false) => format!("{title}: {description}"),
        (false, true) => title,
        _ => description,
    };
    Some(bounded(&text))
}

/// The best of the `a(iiay)` pixmaps, scaled to [`PIXMAP_SIZE`]: the smallest one at least
/// that large, or the largest.
fn pixmap_image(value: &Value<'_>) -> Option<Arc<Image>> {
    let Value::Array(array) = value else {
        return None;
    };
    let mut best: Option<(u32, u32, Vec<u8>)> = None;
    for entry in array.iter() {
        let Value::Structure(structure) = entry else {
            continue;
        };
        let [Value::I32(width), Value::I32(height), Value::Array(bytes)] = structure.fields()
        else {
            continue;
        };
        let (Ok(width), Ok(height)) = (u32::try_from(*width), u32::try_from(*height)) else {
            continue;
        };
        if width == 0 || height == 0 || width > 1024 || height > 1024 {
            continue;
        }
        if u64::try_from(bytes.len()).ok()? != u64::from(width) * u64::from(height) * 4 {
            continue;
        }
        let side = width.max(height);
        let better = best.as_ref().is_none_or(|(best_width, best_height, _)| {
            let best_side = (*best_width).max(*best_height);
            if best_side >= PIXMAP_SIZE {
                side >= PIXMAP_SIZE && side < best_side
            } else {
                side > best_side
            }
        });
        if !better {
            continue;
        }
        let Some(bytes) = bytes
            .iter()
            .map(|byte| match byte {
                Value::U8(byte) => Some(*byte),
                _ => None,
            })
            .collect::<Option<Vec<u8>>>()
        else {
            continue;
        };
        best = Some((width, height, bytes));
    }
    let (width, height, bytes) = best?;
    // ARGB32 in network byte order: alpha, red, green, blue.
    let rgba: Vec<u8> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[alpha, red, green, blue]| [red, green, blue, alpha])
        .collect();
    let source = image::RgbaImage::from_raw(width, height, rgba)?;
    let scaled = image::imageops::resize(
        &source,
        PIXMAP_SIZE,
        PIXMAP_SIZE,
        image::imageops::FilterType::Lanczos3,
    );
    Image::from_rgba(PIXMAP_SIZE, PIXMAP_SIZE, scaled.into_raw()).map(Arc::new)
}

/// An icon name looked up in the item's own theme directory first, as a file path, or the
/// name itself for the system theme.
fn resolve_icon(name: &str, theme_path: &str) -> String {
    if name.starts_with('/') || theme_path.is_empty() || name.contains('/') {
        return name.to_owned();
    }
    let root = Path::new(theme_path);
    let mut candidates = vec![
        root.join(format!("{name}.png")),
        root.join(format!("{name}.svg")),
        root.join("hicolor/scalable/apps")
            .join(format!("{name}.svg")),
    ];
    for size in [32, 48, 64, 24, 22, 16, 128, 256] {
        candidates.push(
            root.join(format!("hicolor/{size}x{size}/apps"))
                .join(format!("{name}.png")),
        );
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .map_or_else(
            || name.to_owned(),
            |path| path.to_string_lossy().into_owned(),
        )
}

/// The bus name and object path of the item's exported menu.
async fn menu_path(connection: &Connection, address: &str) -> Option<(String, String)> {
    let (bus, path) = split_address(address);
    let reply = timed(connection.call_method(
        Some(bus),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(ITEM_INTERFACE, "Menu"),
    ))
    .await
    .ok()?;
    let value: OwnedValue = reply.body().deserialize().ok()?;
    let menu = string(&value)?;
    (menu.starts_with('/') && menu != "/").then(|| (bus.to_owned(), menu))
}

/// One `(ia{sv}av)` entry of a `GetLayout` reply: id, properties and children.
type LayoutEntry = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

/// The item's menu as `com.canonical.dbusmenu` exports it, with invisible rows left out.
async fn read_menu(connection: &Connection, address: &str) -> Option<Vec<MenuNode>> {
    let (bus, path) = menu_path(connection, address).await?;
    // Applications fill some menus only when they are about to show.
    timed(connection.call_method(
        Some(bus.as_str()),
        path.as_str(),
        Some(MENU_INTERFACE),
        "AboutToShow",
        &(0_i32,),
    ))
    .await
    .ok();
    let reply = timed(connection.call_method(
        Some(bus.as_str()),
        path.as_str(),
        Some(MENU_INTERFACE),
        "GetLayout",
        &(0_i32, -1_i32, Vec::<String>::new()),
    ))
    .await
    .ok()?;
    let (_revision, (_id, _properties, children)): (u32, LayoutEntry) =
        reply.body().deserialize().ok()?;
    let mut budget = MAX_MENU_ROWS;
    Some(
        children
            .iter()
            .filter_map(|child| menu_node(child, 1, &mut budget))
            .collect(),
    )
}

/// One `(ia{sv}av)` layout entry.
fn menu_node(value: &Value<'_>, depth: usize, budget: &mut usize) -> Option<MenuNode> {
    let value = match value {
        Value::Value(inner) => inner,
        other => other,
    };
    let Value::Structure(structure) = value else {
        return None;
    };
    let [Value::I32(id), Value::Dict(properties), children] = structure.fields() else {
        return None;
    };
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    let mut label = String::new();
    let mut enabled = true;
    let mut visible = true;
    let mut separator = false;
    let mut toggle_type = String::new();
    let mut toggle_state = 0;
    for (key, value) in properties.iter() {
        let Some(key) = string(key) else {
            continue;
        };
        let value = match value {
            Value::Value(inner) => &**inner,
            other => other,
        };
        match (key.as_str(), value) {
            ("label", _) => label = mnemonic_free(&string(value).unwrap_or_default()),
            ("enabled", Value::Bool(on)) => enabled = *on,
            ("visible", Value::Bool(on)) => visible = *on,
            ("type", _) => separator = string(value).as_deref() == Some("separator"),
            ("toggle-type", _) => toggle_type = string(value).unwrap_or_default(),
            ("toggle-state", Value::I32(state)) => toggle_state = *state,
            _ => {}
        }
    }
    if !visible {
        return None;
    }
    let children = match children {
        Value::Array(array) if depth < MAX_MENU_DEPTH => array
            .iter()
            .filter_map(|child| menu_node(child, depth + 1, budget))
            .collect(),
        _ => Vec::new(),
    };
    Some(MenuNode {
        id: *id,
        label: bounded(&label),
        enabled,
        toggle: matches!(toggle_type.as_str(), "checkmark" | "radio").then_some(toggle_state == 1),
        radio: toggle_type == "radio",
        separator,
        children,
    })
}

/// A label without its mnemonic markers: `_` marks the next letter and `__` is a literal one.
fn mnemonic_free(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut characters = label.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '_' {
            if characters.peek() == Some(&'_') {
                characters.next();
                out.push('_');
            }
        } else {
            out.push(character);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Array, Dict, Signature, StructureBuilder};

    #[test]
    fn addresses_come_from_a_bus_name_or_a_path_on_the_sender() {
        assert_eq!(
            item_address(":1.42", "/org/ayatana/NotificationItem/steam").as_deref(),
            Some(":1.42/org/ayatana/NotificationItem/steam")
        );
        assert_eq!(
            item_address(":1.42", "org.kde.StatusNotifierItem-12-1").as_deref(),
            Some("org.kde.StatusNotifierItem-12-1/StatusNotifierItem")
        );
        assert_eq!(item_address(":1.42", "not a name"), None);
        assert_eq!(
            split_address(":1.42/org/ayatana/NotificationItem/steam"),
            (":1.42", "/org/ayatana/NotificationItem/steam")
        );
    }

    #[test]
    fn mnemonics_and_markup_leave_labels() {
        assert_eq!(mnemonic_free("_Quit"), "Quit");
        assert_eq!(mnemonic_free("snake__case"), "snake_case");
        assert_eq!(bounded("<b>Steam</b>\n- online"), "Steam - online");
    }

    #[test]
    fn pixmaps_pick_the_smallest_large_enough_and_turn_argb_into_rgba() {
        let pixmap = |side: i32, argb: [u8; 4]| {
            let count = usize::try_from(side * side).unwrap();
            StructureBuilder::new()
                .add_field(side)
                .add_field(side)
                .add_field(argb.repeat(count))
                .build()
                .unwrap()
        };
        let mut array = Array::new(&Signature::try_from("(iiay)").unwrap());
        for (side, argb) in [
            (16, [255, 0, 0, 255]),
            (64, [255, 255, 0, 0]),
            (48, [255, 0, 255, 0]),
        ] {
            array.append(Value::Structure(pixmap(side, argb))).unwrap();
        }
        let image = pixmap_image(&Value::Array(array)).expect("a pixmap");
        assert_eq!((image.width(), image.height()), (PIXMAP_SIZE, PIXMAP_SIZE));
        assert_eq!(
            &image.pixels()[..4],
            &[0, 255, 0, 255],
            "the 48 px green one"
        );
    }

    #[test]
    fn menus_keep_visible_rows_with_their_toggles_and_submenus() {
        let row = |id: i32,
                   entries: Vec<(&'static str, Value<'static>)>,
                   children: Vec<Value<'static>>|
         -> Value<'static> {
            let mut dict = Dict::new(
                &Signature::try_from("s").unwrap(),
                &Signature::try_from("v").unwrap(),
            );
            for (key, value) in entries {
                dict.append(Value::from(key), Value::Value(Box::new(value)))
                    .unwrap();
            }
            let mut array = Array::new(&Signature::try_from("v").unwrap());
            for child in children {
                array.append(Value::Value(Box::new(child))).unwrap();
            }
            Value::Structure(
                StructureBuilder::new()
                    .add_field(id)
                    .append_field(Value::Dict(dict))
                    .append_field(Value::Array(array))
                    .build()
                    .unwrap(),
            )
        };
        let nested = row(4, vec![("label", Value::from("Inner"))], Vec::new());
        let parent = row(
            1,
            vec![
                ("label", Value::from("_Sub")),
                ("children-display", Value::from("submenu")),
            ],
            vec![nested],
        );
        let hidden = row(2, vec![("visible", Value::Bool(false))], Vec::new());
        let check = row(
            3,
            vec![
                ("label", Value::from("Check")),
                ("toggle-type", Value::from("checkmark")),
                ("toggle-state", Value::I32(1)),
            ],
            Vec::new(),
        );
        let separator = row(5, vec![("type", Value::from("separator"))], Vec::new());
        let mut budget = MAX_MENU_ROWS;
        let nodes: Vec<MenuNode> = [parent, hidden, check, separator]
            .iter()
            .filter_map(|value| menu_node(value, 1, &mut budget))
            .collect();
        assert_eq!(nodes.len(), 3, "the invisible row is gone");
        assert_eq!(nodes[0].label, "Sub");
        assert_eq!(nodes[0].children[0].label, "Inner");
        assert_eq!(nodes[1].toggle, Some(true));
        assert!(nodes[2].separator);
    }
}
