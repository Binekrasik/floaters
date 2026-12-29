//! What `NetworkManager` says about the connections, read from its objects on the system bus.
use super::{Medium, Signal, hotspot::Running};
use crate::status::bus::{self, Objects, Signals};
use std::collections::HashMap;
use zbus::{
    Connection, Message,
    zvariant::{OwnedValue, Value},
};

const SERVICE: &str = "org.freedesktop.NetworkManager";
const PATH: &str = "/org/freedesktop/NetworkManager";
/// Where `NetworkManager` has its object manager.
const OBJECTS: &str = "/org/freedesktop";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";

/// `DeviceType` of the hardware the indicators stand for.
const TYPE_ETHERNET: u32 = 1;
const TYPE_WIFI: u32 = 2;
/// `State` of an active connection.
const ACTIVATING: u32 = 1;
const ACTIVATED: u32 = 2;
/// `Mode` of a Wi-Fi device that is an access point.
const MODE_ACCESS_POINT: u32 = 3;
/// `Connectivity` without internet access, behind a login page, with a network that leads nowhere,
/// and with internet access.
const NONE: u32 = 1;
const PORTAL: u32 = 2;
const LIMITED: u32 = 3;
const FULL: u32 = 4;

/// The type of a Wi-Fi connection, and its section in a connection profile.
const WIFI: &str = "802-11-wireless";

/// A signal the worker reacts to.
#[derive(Debug)]
pub(super) enum Change {
    /// Something to read again.
    Any,
    /// An access point's signal strength changed.
    Strength { access_point: String },
    /// A device changed its state.
    Device {
        device: String,
        state: u32,
        reason: u32,
    },
}

/// The connection that carries the traffic, or is about to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub(super) medium: Medium,
    /// The active connection's object path, which is new each time a connection is made.
    path: String,
    /// False while it is being made.
    pub(super) connected: bool,
}

/// What `NetworkManager`'s own check for internet access found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Connectivity {
    /// The check is off or hasn't run.
    #[default]
    Unknown,
    Limited,
    Portal,
    Full,
}

/// The state of all connections at one moment.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Reading {
    pub(super) link: Option<Link>,
    /// The other medium, when it is connected as well.
    pub(super) idle: Option<Medium>,
    /// The signal of the Wi-Fi network in [`Self::link`] or [`Self::idle`].
    pub(super) signal: Option<Signal>,
    /// The access point [`Self::signal`] is from.
    pub(super) access_point: Option<String>,
    pub(super) hotspot: Option<Running>,
    pub(super) connectivity: Connectivity,
    /// The state of each Wi-Fi device by object path.
    pub(super) wifi_devices: HashMap<String, u32>,
}

/// Subscribes to every change a [`Reading`] depends on.
///
/// # Errors
/// When the bus refuses a rule or the connection ended.
pub(super) async fn subscribe(connection: &Connection) -> zbus::Result<Signals<Change>> {
    let properties = bus::signal_rule()
        .sender(SERVICE)?
        .path_namespace(PATH)?
        .interface(bus::PROPERTIES)?
        .member("PropertiesChanged")?
        .build();
    let states = bus::signal_rule()
        .sender(SERVICE)?
        .interface(DEVICE)?
        .member("StateChanged")?
        .build();
    Signals::subscribe(connection, SERVICE, [properties, states], change).await
}

/// What `message` changes, or `None` for the statistics, scan results and other properties that no
/// indicator shows.
fn change(message: &Message) -> Option<Change> {
    let header = message.header();
    let path = || Some(header.path()?.to_string());
    match header.member()?.as_str() {
        "NameOwnerChanged" => Some(Change::Any),
        "StateChanged" => {
            let (state, _, reason): (u32, u32, u32) = message.body().deserialize().ok()?;
            let device = path()?;
            Some(Change::Device {
                device,
                state,
                reason,
            })
        }
        "PropertiesChanged" => {
            let (interface, names) = bus::changed_properties(message)?;
            let relevant: &[&str] = match interface.as_str() {
                SERVICE => &[
                    "ActiveConnections",
                    "Connectivity",
                    "ConnectivityCheckEnabled",
                    "Devices",
                    "PrimaryConnection",
                ],
                DEVICE => &["ActiveConnection", "State"],
                WIRELESS => &["ActiveAccessPoint", "Mode"],
                ACTIVE => &["State"],
                ACCESS_POINT if names.iter().any(|name| name == "Strength") => {
                    let access_point = path()?;
                    return Some(Change::Strength { access_point });
                }
                _ => &[],
            };
            names
                .iter()
                .any(|name| relevant.contains(&name.as_str()))
                .then_some(Change::Any)
        }
        _ => None,
    }
}

/// Reads connections, remembering which of them are hotspots.
#[derive(Default)]
pub(super) struct Reader {
    /// Whether a Wi-Fi connection is a hotspot, by the active connection's path.
    hotspots: HashMap<String, bool>,
}

impl Reader {
    /// The current state, or `None` when `NetworkManager` doesn't run or answer.
    pub(super) async fn read(&mut self, connection: &Connection) -> Option<Reading> {
        let objects = bus::objects(connection, SERVICE, OBJECTS).await?;
        let connections = connections(&objects);
        self.hotspots.retain(|path, _| {
            connections
                .iter()
                .any(|candidate| candidate.path == path.as_str())
        });
        for wifi in connections.iter().filter(|active| active.kind == WIFI) {
            if !self.hotspots.contains_key(wifi.path) {
                let hotspot = is_hotspot(connection, wifi.profile).await;
                self.hotspots.insert(wifi.path.to_owned(), hotspot);
            }
        }
        Some(reading(&objects, &connections, |path| {
            self.hotspots.get(path).copied().unwrap_or(false)
        }))
    }
}

/// Whether the connection profile at `path` makes an access point.
async fn is_hotspot(connection: &Connection, path: &str) -> bool {
    let settings: Option<bus::Interfaces> =
        bus::call(connection, (SERVICE, path, PROFILE), "GetSettings", &()).await;
    settings.is_some_and(|settings| {
        matches!(
            settings.get(WIFI).and_then(|wifi| wifi.get("mode")).map(|mode| &**mode),
            Some(Value::Str(mode)) if mode.as_str() == "ap"
        )
    })
}

/// Has `NetworkManager` look for a login page now. `None` without an answer in time.
pub(super) async fn check_connectivity(connection: &Connection) -> Option<Connectivity> {
    let manager = (SERVICE, PATH, SERVICE);
    let state: u32 = bus::call(connection, manager, "CheckConnectivity", &()).await?;
    Some(connectivity(state))
}

fn connectivity(state: u32) -> Connectivity {
    match state {
        NONE | LIMITED => Connectivity::Limited,
        PORTAL => Connectivity::Portal,
        FULL => Connectivity::Full,
        _ => Connectivity::Unknown,
    }
}

/// The properties of one interface of an object.
type Properties = HashMap<String, OwnedValue>;

fn number(properties: &Properties, name: &str) -> Option<u32> {
    match &**properties.get(name)? {
        Value::U32(value) => Some(*value),
        Value::U8(value) => Some(u32::from(*value)),
        _ => None,
    }
}

fn text<'a>(properties: &'a Properties, name: &str) -> Option<&'a str> {
    match &**properties.get(name)? {
        Value::Str(value) => Some(value.as_str()),
        _ => None,
    }
}

/// The object path in property `name`, or `None` for the path `/` that stands for no object.
fn object<'a>(properties: &'a Properties, name: &str) -> Option<&'a str> {
    match &**properties.get(name)? {
        Value::ObjectPath(path) if path.as_str() != "/" => Some(path.as_str()),
        _ => None,
    }
}

/// The objects with `interface`: their paths and that interface's properties.
fn with_interface<'a>(
    objects: &'a Objects,
    interface: &'static str,
) -> impl Iterator<Item = (&'a str, &'a Properties)> {
    objects
        .iter()
        .filter_map(move |(path, interfaces)| Some((path.as_str(), interfaces.get(interface)?)))
}

/// A connection that is made or being made.
struct ActiveConnection<'a> {
    path: &'a str,
    /// The connection type of its profile.
    kind: &'a str,
    /// The profile's object path.
    profile: &'a str,
    connected: bool,
    /// The device it uses, with its properties and all its interfaces.
    device: Option<(&'a str, &'a Properties, &'a bus::Interfaces)>,
}

impl<'a> ActiveConnection<'a> {
    /// The Wi-Fi properties of its device.
    fn wireless(&self) -> Option<&'a Properties> {
        self.device?.2.get(WIRELESS)
    }

    /// Whether its device is a network card, not a bridge, a tunnel or the like.
    fn is_hardware(&self) -> bool {
        self.device.is_some_and(|(_, device, _)| {
            matches!(
                number(device, "DeviceType"),
                Some(TYPE_ETHERNET | TYPE_WIFI)
            )
        })
    }
}

/// The connections `objects` has, in the order they were made.
fn connections(objects: &Objects) -> Vec<ActiveConnection<'_>> {
    let mut connections: Vec<ActiveConnection<'_>> = with_interface(objects, ACTIVE)
        .filter_map(|(path, active)| {
            let state = number(active, "State")?;
            if !matches!(state, ACTIVATING | ACTIVATED) {
                return None;
            }
            let device = objects.iter().find_map(|(device, interfaces)| {
                let properties = interfaces.get(DEVICE)?;
                (object(properties, "ActiveConnection") == Some(path)).then_some((
                    device.as_str(),
                    properties,
                    interfaces,
                ))
            });
            Some(ActiveConnection {
                path,
                kind: text(active, "Type")?,
                profile: object(active, "Connection")?,
                connected: state == ACTIVATED,
                device,
            })
        })
        .collect();
    // Paths end in a counter.
    connections.sort_by_key(|connection| (connection.path.len(), connection.path));
    connections
}

/// The medium of a connection of type `kind`, or `None` for tunnels, mobile broadband and the like.
fn medium(kind: &str) -> Option<Medium> {
    match kind {
        WIFI => Some(Medium::Wifi),
        "802-3-ethernet" | "adsl" | "bond" | "bridge" | "infiniband" | "macvlan" | "pppoe"
        | "team" | "vlan" => Some(Medium::Wired),
        _ => None,
    }
}

/// Puts a reading together from `objects` and its `connections`; `is_hotspot` tells by its path
/// whether a Wi-Fi connection is one.
fn reading(
    objects: &Objects,
    connections: &[ActiveConnection<'_>],
    is_hotspot: impl Fn(&str) -> bool,
) -> Reading {
    let wifi_devices: HashMap<String, u32> = with_interface(objects, DEVICE)
        .filter(|(_, device)| number(device, "DeviceType") == Some(TYPE_WIFI))
        .map(|(path, device)| (path.to_owned(), number(device, "State").unwrap_or(0)))
        .collect();
    let (hotspots, links): (Vec<_>, Vec<_>) = connections.iter().partition(|connection| {
        connection.kind == WIFI
            && (is_hotspot(connection.path)
                || connection
                    .wireless()
                    .is_some_and(|device| number(device, "Mode") == Some(MODE_ACCESS_POINT)))
    });
    let manager = objects
        .iter()
        .find(|(path, _)| path.as_str() == PATH)
        .and_then(|(_, interfaces)| interfaces.get(SERVICE));
    let primary = manager.and_then(|manager| object(manager, "PrimaryConnection"));
    let link = link(&links, primary);
    let in_use = |connection: &ActiveConnection<'_>| {
        link.as_ref()
            .is_some_and(|link| link.path == connection.path)
    };
    let idle = link.as_ref().and_then(|link| {
        links
            .iter()
            .filter(|connection| connection.connected && connection.is_hardware())
            .filter_map(|connection| medium(connection.kind))
            .find(|medium| *medium != link.medium)
    });
    let access_point = links
        .iter()
        .filter(|connection| {
            connection.kind == WIFI && (connection.connected || in_use(connection))
        })
        // With several Wi-Fi devices, the one in use counts.
        .max_by_key(|connection| in_use(connection))
        .and_then(|connection| object(connection.wireless()?, "ActiveAccessPoint"));
    let signal = access_point.and_then(|access_point| {
        let (_, properties) =
            with_interface(objects, ACCESS_POINT).find(|&(path, _)| path == access_point)?;
        number(properties, "Strength").map(Signal::from_strength)
    });
    let checked = manager
        .and_then(|manager| manager.get("ConnectivityCheckEnabled"))
        .is_some_and(|enabled| matches!(&**enabled, Value::Bool(true)));
    Reading {
        link,
        idle,
        signal,
        access_point: access_point.map(str::to_owned),
        hotspot: hotspots.first().and_then(|hotspot| {
            Some(Running {
                connection: hotspot.path.to_owned(),
                device: hotspot.device?.0.to_owned(),
                active: hotspot.connected,
            })
        }),
        connectivity: manager
            .filter(|_| checked)
            .and_then(|manager| number(manager, "Connectivity"))
            .map_or(Connectivity::Unknown, connectivity),
        wifi_devices,
    }
}

/// The one of `links` in use: the `primary` connection, which has the default route, or else a
/// connection of real hardware. A tunnel as the primary connection counts as the hardware below it.
fn link(links: &[&ActiveConnection<'_>], primary: Option<&str>) -> Option<Link> {
    let primary = links
        .iter()
        .find(|connection| Some(connection.path) == primary);
    let chosen = primary
        .filter(|connection| medium(connection.kind).is_some())
        .or_else(|| {
            links
                .iter()
                .filter(|connection| connection.is_hardware())
                .min_by_key(|connection| (!connection.connected, connection.kind == WIFI))
        })
        .or(primary)?;
    Some(Link {
        // What is neither wired nor Wi-Fi, such as mobile broadband, has no icon but this one.
        medium: medium(chosen.kind).unwrap_or(Medium::Wired),
        path: chosen.path.to_owned(),
        connected: chosen.connected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{ObjectPath, OwnedObjectPath};

    fn properties<'a>(values: impl IntoIterator<Item = (&'a str, Value<'a>)>) -> Properties {
        values
            .into_iter()
            .map(|(name, value)| {
                let value = OwnedValue::try_from(value).expect("plain values own");
                (name.to_owned(), value)
            })
            .collect()
    }

    fn at(path: &str) -> Value<'_> {
        Value::from(ObjectPath::try_from(path).expect("a path"))
    }

    /// `NetworkManager`'s objects, built up device by device.
    struct Fake(Objects);

    impl Fake {
        fn new(primary: &str) -> Self {
            let mut fake = Self(Objects::new());
            fake.add(
                PATH,
                SERVICE,
                [
                    ("PrimaryConnection", at(primary)),
                    ("Connectivity", Value::from(PORTAL)),
                    ("ConnectivityCheckEnabled", Value::from(true)),
                ],
            );
            fake
        }

        fn add<'a>(
            &mut self,
            path: &'a str,
            interface: &str,
            values: impl IntoIterator<Item = (&'a str, Value<'a>)>,
        ) {
            let path = OwnedObjectPath::try_from(path).expect("a path");
            self.0
                .entry(path)
                .or_default()
                .insert(interface.to_owned(), properties(values));
        }

        /// A device of `kind`, with the connection `active` in `state`.
        fn device(&mut self, path: &str, kind: u32, active: Option<(&str, &str, u32)>) {
            let (connection, _, _) = active.unwrap_or(("/", "", 0));
            self.add(
                path,
                DEVICE,
                [
                    ("DeviceType", Value::from(kind)),
                    ("State", Value::from(30_u32)),
                    ("ActiveConnection", at(connection)),
                ],
            );
            if let Some((connection, kind, state)) = active {
                self.add(
                    connection,
                    ACTIVE,
                    [
                        ("Type", Value::from(kind)),
                        ("State", Value::from(state)),
                        ("Connection", at("/profile")),
                    ],
                );
            }
        }

        fn wireless(&mut self, device: &str, access_point: &str, strength: u8, mode: u32) {
            self.add(
                device,
                WIRELESS,
                [
                    ("ActiveAccessPoint", at(access_point)),
                    ("Mode", Value::from(mode)),
                ],
            );
            self.add(
                access_point,
                ACCESS_POINT,
                [("Strength", Value::from(strength))],
            );
        }

        fn read(&self) -> Reading {
            reading(&self.0, &connections(&self.0), |path| path == "/hotspot")
        }
    }

    const ETHERNET: &str = "802-3-ethernet";

    #[test]
    fn hardware_without_a_connection_shows_nothing() {
        let mut fake = Fake::new("/");
        fake.device("/eth", TYPE_ETHERNET, None);
        let read = fake.read();
        assert_eq!((read.link, read.idle, read.hotspot), (None, None, None));
        fake.device("/wlan", TYPE_WIFI, None);
        // The container bridge that is always there is no connection to anything.
        fake.device("/docker", 13, Some(("/9", "bridge", ACTIVATED)));
        let read = fake.read();
        assert_eq!((read.link, read.idle, read.signal), (None, None, None));
    }

    #[test]
    fn the_primary_connection_is_the_one_in_use() {
        for (primary, medium, other) in [
            ("/1", Medium::Wired, Medium::Wifi),
            ("/2", Medium::Wifi, Medium::Wired),
        ] {
            let mut fake = Fake::new(primary);
            fake.device("/eth", TYPE_ETHERNET, Some(("/1", ETHERNET, ACTIVATED)));
            fake.device("/wlan", TYPE_WIFI, Some(("/2", WIFI, ACTIVATED)));
            fake.wireless("/wlan", "/ap", 45, 2);
            let read = fake.read();
            let link = read.link.expect("a connection");
            assert_eq!((link.medium, link.connected), (medium, true));
            assert_eq!(link.path, primary);
            assert_eq!(read.access_point.as_deref(), Some("/ap"));
            assert_eq!((read.idle, read.signal), (Some(other), Some(Signal::Fair)));
            assert_eq!(read.connectivity, Connectivity::Portal);
        }
    }

    #[test]
    fn connections_without_a_default_route_and_tunnels_fall_back_to_the_hardware() {
        // No default route: a wired network that leads nowhere, before Wi-Fi still connecting.
        let mut fake = Fake::new("/");
        fake.device("/wlan", TYPE_WIFI, Some(("/1", WIFI, ACTIVATING)));
        fake.device("/eth", TYPE_ETHERNET, Some(("/2", ETHERNET, ACTIVATED)));
        fake.wireless("/wlan", "/ap", 45, 2);
        let read = fake.read();
        let link = read.link.expect("a connection");
        assert_eq!((link.medium, link.connected), (Medium::Wired, true));
        assert_eq!((read.idle, read.signal), (None, None), "not connected yet");
        // A tunnel over Wi-Fi has the default route.
        let mut fake = Fake::new("/5");
        fake.device("/wg", 29, Some(("/5", "wireguard", ACTIVATED)));
        fake.device("/wlan", TYPE_WIFI, Some(("/1", WIFI, ACTIVATED)));
        assert_eq!(fake.read().link.expect("Wi-Fi").medium, Medium::Wifi);
        // Mobile broadband alone.
        let mut fake = Fake::new("/5");
        fake.device("/modem", 8, Some(("/5", "gsm", ACTIVATED)));
        assert_eq!(fake.read().link.expect("a modem").medium, Medium::Wired);
    }

    #[test]
    fn a_connection_being_made_counts_until_another_is_ready() {
        let mut fake = Fake::new("/");
        fake.device("/wlan", TYPE_WIFI, Some(("/1", WIFI, ACTIVATING)));
        let link = fake.read().link.expect("a connection");
        assert_eq!((link.medium, link.connected), (Medium::Wifi, false));
    }

    #[test]
    fn hotspots_are_not_connections() {
        // Known by its profile while starting, and by the device's mode once it runs.
        for (path, mode, state) in [("/hotspot", 2, ACTIVATING), ("/7", 3, ACTIVATED)] {
            let mut fake = Fake::new("/1");
            fake.device("/eth", TYPE_ETHERNET, Some(("/1", ETHERNET, ACTIVATED)));
            fake.device("/wlan", TYPE_WIFI, Some((path, WIFI, state)));
            fake.wireless("/wlan", "/own", 100, mode);
            let read = fake.read();
            assert_eq!(read.link.expect("wired").medium, Medium::Wired);
            assert_eq!((read.idle, read.signal), (None, None));
            let hotspot = read.hotspot.expect("a hotspot");
            assert_eq!(hotspot.device, "/wlan");
            assert_eq!(hotspot.active, state == ACTIVATED);
        }
    }

    #[test]
    fn a_check_that_is_off_or_strange_values_say_nothing() {
        let mut fake = Fake::new("/");
        fake.add(
            PATH,
            SERVICE,
            [
                ("Connectivity", Value::from(PORTAL)),
                ("ConnectivityCheckEnabled", Value::from(false)),
                ("PrimaryConnection", Value::from("not a path")),
            ],
        );
        fake.add("/odd", DEVICE, [("DeviceType", Value::from("wifi"))]);
        assert_eq!(fake.read(), Reading::default());
        assert_eq!(reading(&Objects::new(), &[], |_| false), Reading::default());
    }
}
