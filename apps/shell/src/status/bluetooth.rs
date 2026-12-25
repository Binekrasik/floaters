//! Bluetooth, from `BlueZ` on the system bus, on its own thread.
//!
//! The thread reads every adapter and device, again whenever one comes, goes, is switched or
//! connects, and reports the whole as one [`Bluetooth`], or `None` without an adapter or `BlueZ`.
//! A lost bus connection is retried; the thread ends when the service stops.
use super::{
    StatusEvent,
    bus::{self, Objects, STOP_POLL, Signals},
};
use futures_lite::future;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use zbus::{
    Connection, Message,
    zvariant::{OwnedObjectPath, Value},
};

const SERVICE: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
/// The least time between two readings, as a search for devices reports many at once.
const READ_SPACING: Duration = Duration::from_millis(100);

/// The state of Bluetooth hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bluetooth {
    Off,
    /// On, without a connected device.
    On,
    /// At least one device is connected.
    Connected,
}

/// Follows Bluetooth until `stop` is set, calling `send` with each change.
pub(crate) fn run(send: impl Fn(StatusEvent), stop: &AtomicBool) {
    let mut last = None;
    let mut report = |bluetooth: Option<Bluetooth>| {
        if last != Some(bluetooth) {
            last = Some(bluetooth);
            send(StatusEvent::Bluetooth(bluetooth));
        }
    };
    zbus::block_on(bus::stay_connected("Bluetooth", stop, async || {
        let result = follow(&mut report, stop).await;
        if result.is_err() {
            report(None);
        }
        result
    }));
}

/// Something to read again.
struct Changed;

/// Reports Bluetooth until `stop` is set, or returns the error that lost the connection.
async fn follow(report: &mut impl FnMut(Option<Bluetooth>), stop: &AtomicBool) -> zbus::Result<()> {
    let connection = Connection::system().await?;
    let properties = bus::signal_rule()
        .sender(SERVICE)?
        .path_namespace("/org/bluez")?
        .interface(bus::PROPERTIES)?
        .member("PropertiesChanged")?
        .build();
    let objects = bus::signal_rule()
        .sender(SERVICE)?
        .path("/")?
        .interface(bus::OBJECT_MANAGER)?
        .build();
    let mut signals =
        Signals::subscribe(&connection, SERVICE, [properties, objects], change).await?;
    while !stop.load(Ordering::Relaxed) {
        let objects = signals
            .during(bus::objects(&connection, SERVICE, "/"))
            .await;
        report(objects.as_ref().and_then(bluetooth));
        loop {
            let signalled = async { Some(signals.next().await) };
            let tick = async {
                async_io::Timer::after(STOP_POLL).await;
                None
            };
            match future::or(signalled, tick).await {
                Some(Some(Changed)) => break,
                Some(None) => return Err(bus::closed()),
                None if stop.load(Ordering::Relaxed) => return Ok(()),
                None => {}
            }
        }
        signals.during(async_io::Timer::after(READ_SPACING)).await;
        // The next reading covers them all.
        signals.take_waiting();
    }
    Ok(())
}

/// Whether `message` can change the [`Bluetooth`] shown.
fn change(message: &Message) -> Option<Changed> {
    let body = message.body();
    let relevant = match message.header().member()?.as_str() {
        "NameOwnerChanged" => true,
        "PropertiesChanged" => {
            let (_, names) = bus::changed_properties(message)?;
            names
                .iter()
                .any(|name| matches!(name.as_str(), "Powered" | "Connected"))
        }
        "InterfacesAdded" => {
            let (_, interfaces): (OwnedObjectPath, bus::Interfaces) = body.deserialize().ok()?;
            interfaces.contains_key(ADAPTER) || interfaces.contains_key(DEVICE)
        }
        "InterfacesRemoved" => {
            let (_, interfaces): (OwnedObjectPath, Vec<String>) = body.deserialize().ok()?;
            interfaces
                .iter()
                .any(|name| name == ADAPTER || name == DEVICE)
        }
        _ => false,
    };
    relevant.then_some(Changed)
}

/// What `BlueZ`'s `objects` amount to, or `None` without an adapter.
fn bluetooth(objects: &Objects) -> Option<Bluetooth> {
    let on = |interface: &str, property: &str| {
        objects
            .values()
            .filter_map(|interfaces| interfaces.get(interface))
            .map(|properties| {
                properties
                    .get(property)
                    .is_some_and(|value| matches!(&**value, Value::Bool(true)))
            })
            .reduce(|any, one| any || one)
    };
    Some(match on(ADAPTER, "Powered")? {
        false => Bluetooth::Off,
        true if on(DEVICE, "Connected") == Some(true) => Bluetooth::Connected,
        true => Bluetooth::On,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use zbus::zvariant::OwnedValue;

    fn objects(objects: &[(&str, &str, &str, bool)]) -> Objects {
        objects
            .iter()
            .map(|&(path, interface, property, value)| {
                let properties = HashMap::from([(property.to_owned(), OwnedValue::from(value))]);
                (
                    OwnedObjectPath::try_from(path).expect("a path"),
                    HashMap::from([(interface.to_owned(), properties)]),
                )
            })
            .collect()
    }

    #[test]
    fn any_adapter_that_is_on_and_any_connected_device_count() {
        let hci = |path, powered| (path, ADAPTER, "Powered", powered);
        let device = |path, connected| (path, DEVICE, "Connected", connected);
        assert_eq!(bluetooth(&objects(&[])), None);
        assert_eq!(bluetooth(&objects(&[device("/d", true)])), None);
        assert_eq!(
            bluetooth(&objects(&[hci("/a", false), device("/d", false)])),
            Some(Bluetooth::Off)
        );
        assert_eq!(
            bluetooth(&objects(&[hci("/a", false), hci("/b", true)])),
            Some(Bluetooth::On)
        );
        let connected = [hci("/a", true), device("/d", false), device("/e", true)];
        assert_eq!(bluetooth(&objects(&connected)), Some(Bluetooth::Connected));
        // An adapter that was switched off can still list a device for a moment.
        let off = [hci("/a", false), device("/d", true)];
        assert_eq!(bluetooth(&objects(&off)), Some(Bluetooth::Off));
    }
}
