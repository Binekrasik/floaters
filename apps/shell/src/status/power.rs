//! The battery, from `UPower`'s display device on the system bus, and the power profile, on their
//! own thread.
//!
//! `UPower` merges every battery into one display device. The thread reads its properties, reads
//! them again on each `PropertiesChanged` signal from it and whenever `UPower` starts or stops, and
//! reports the battery, or `None` while there is none: on a desktop, or without `UPower`. With a
//! battery it also follows the active profile of power-profiles-daemon, or of `TuneD` through
//! tuned-ppd, which serve the same interface; without either the profile is balanced. Only
//! changes are reported. A lost bus connection is retried every [`RETRY`]; the thread ends when
//! the service stops.
use super::{Battery, Charge, Profile, StatusEvent};
use futures_lite::{StreamExt as _, future, stream};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use zbus::{
    Connection, MatchRule, MessageStream, fdo,
    message::Type as MessageType,
    zvariant::{OwnedValue, Value},
};

const UPOWER: &str = "org.freedesktop.UPower";
const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const DEVICE: &str = "org.freedesktop.UPower.Device";
/// The power profile service's name and interface.
const PROFILES: &str = "org.freedesktop.UPower.PowerProfiles";
const PROFILES_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// How long a service gets to answer one call.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the thread looks for the service stopping.
const STOP_POLL: Duration = Duration::from_millis(250);
/// How long the thread waits before connecting to the system bus again.
const RETRY: Duration = Duration::from_secs(10);
/// `Type` of a battery.
const TYPE_BATTERY: u32 = 2;

/// Follows the battery until `stop` is set, calling `send` with each change.
pub(crate) fn run(send: impl Fn(StatusEvent), stop: &AtomicBool) {
    let mut last: Option<Option<Battery>> = None;
    let mut report = |battery: Option<Battery>| {
        if last != Some(battery) {
            last = Some(battery);
            send(StatusEvent::Battery(battery));
        }
    };
    zbus::block_on(async {
        let mut warned = false;
        while !stop.load(Ordering::Relaxed) {
            match follow(&mut report, stop).await {
                Ok(()) => return,
                Err(error) => {
                    if !warned {
                        eprintln!("floaters-shell: battery status unavailable: {error}");
                        warned = true;
                    }
                    report(None);
                }
            }
            let mut waited = Duration::ZERO;
            while waited < RETRY && !stop.load(Ordering::Relaxed) {
                async_io::Timer::after(STOP_POLL).await;
                waited += STOP_POLL;
            }
        }
    });
}

/// What woke the loop in [`follow`].
enum Wake {
    /// Read the device again.
    Read,
    /// Look at the stop flag.
    Tick,
    /// A stream ended with the connection.
    Closed,
}

/// Reports the battery until `stop` is set, or returns the error that lost the connection.
async fn follow(report: &mut impl FnMut(Option<Battery>), stop: &AtomicBool) -> zbus::Result<()> {
    let connection = Connection::system().await?;
    let bus = fdo::DBusProxy::new(&connection).await?;
    let mut owners = stream::or(
        bus.receive_name_owner_changed_with_args(&[(0, UPOWER)])
            .await?,
        bus.receive_name_owner_changed_with_args(&[(0, PROFILES)])
            .await?,
    );
    let mut changes = stream::or(
        property_changes(&connection, UPOWER, DISPLAY_DEVICE).await?,
        property_changes(&connection, PROFILES, PROFILES_PATH).await?,
    );
    report(read(&connection).await);
    while !stop.load(Ordering::Relaxed) {
        let signalled = async {
            match changes.next().await {
                Some(_) => Wake::Read,
                None => Wake::Closed,
            }
        };
        let owner = async {
            match owners.next().await {
                Some(_) => Wake::Read,
                None => Wake::Closed,
            }
        };
        let tick = async {
            async_io::Timer::after(STOP_POLL).await;
            Wake::Tick
        };
        match future::or(signalled, future::or(owner, tick)).await {
            Wake::Read => report(read(&connection).await),
            Wake::Tick => {}
            Wake::Closed => {
                return Err(zbus::Error::Failure(
                    "the system bus connection closed".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

/// The `PropertiesChanged` signals of `service`'s object at `path`.
async fn property_changes(
    connection: &Connection,
    service: &'static str,
    path: &'static str,
) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(service)?
        .path(path)?
        .interface(PROPERTIES)?
        .member("PropertiesChanged")?
        .build();
    MessageStream::for_match_rule(rule, connection, Some(16)).await
}

/// The display device's battery with the active power profile, or `None` when `UPower` doesn't
/// answer or has no battery.
async fn read(connection: &Connection) -> Option<Battery> {
    let device = properties(connection, UPOWER, DISPLAY_DEVICE, DEVICE).await?;
    let mut battery = battery(&device)?;
    battery.profile = properties(connection, PROFILES, PROFILES_PATH, PROFILES)
        .await
        .map_or(Profile::Balanced, |properties| profile(&properties));
    Some(battery)
}

/// Every property of `interface`, or `None` when `service` doesn't answer in [`CALL_TIMEOUT`].
async fn properties(
    connection: &Connection,
    service: &str,
    path: &str,
    interface: &str,
) -> Option<HashMap<String, OwnedValue>> {
    let arguments = (interface,);
    let call = connection.call_method(Some(service), path, Some(PROPERTIES), "GetAll", &arguments);
    let reply = future::or(async { call.await.ok() }, async {
        async_io::Timer::after(CALL_TIMEOUT).await;
        None
    })
    .await?;
    reply.body().deserialize().ok()
}

/// The active profile in the power profile service's `properties`.
fn profile(properties: &HashMap<String, OwnedValue>) -> Profile {
    match properties.get("ActiveProfile").map(|value| &**value) {
        Some(Value::Str(name)) if name.as_str() == "power-saver" => Profile::PowerSaver,
        Some(Value::Str(name)) if name.as_str() == "performance" => Profile::Performance,
        _ => Profile::Balanced,
    }
}

/// The battery `UPower`'s device `properties` describe, in the balanced profile.
fn battery(properties: &HashMap<String, OwnedValue>) -> Option<Battery> {
    let get = |name: &str| properties.get(name).map(|value| &**value);
    let (Some(Value::Bool(true)), Some(Value::U32(TYPE_BATTERY))) = (get("IsPresent"), get("Type"))
    else {
        return None;
    };
    let Some(Value::F64(percentage)) = get("Percentage") else {
        return None;
    };
    if !percentage.is_finite() {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=100 first"
    )]
    let percent = percentage.round().clamp(0.0, 100.0) as u8;
    // UPower's states: 1 charging, 2 discharging, 3 empty, 4 fully charged, 5 pending charge,
    // 6 pending discharge, 0 unknown.
    let charge = match get("State") {
        Some(Value::U32(1)) => Charge::Charging,
        Some(Value::U32(2 | 3 | 6)) => Charge::Discharging,
        Some(Value::U32(4)) => Charge::Full,
        _ => Charge::Idle,
    };
    Some(Battery {
        percent,
        charge,
        profile: Profile::Balanced,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(
        present: bool,
        kind: u32,
        percentage: f64,
        state: u32,
    ) -> HashMap<String, OwnedValue> {
        [
            ("IsPresent", Value::Bool(present)),
            ("Type", Value::U32(kind)),
            ("Percentage", Value::F64(percentage)),
            ("State", Value::U32(state)),
        ]
        .into_iter()
        .map(|(name, value)| {
            (
                name.to_owned(),
                OwnedValue::try_from(value).expect("plain values own"),
            )
        })
        .collect()
    }

    #[test]
    fn display_device_properties_become_a_battery() {
        assert_eq!(
            battery(&device(true, TYPE_BATTERY, 84.6, 2)),
            Some(Battery {
                percent: 85,
                charge: Charge::Discharging,
                profile: Profile::Balanced,
            })
        );
        let charge = |state| battery(&device(true, TYPE_BATTERY, 50.0, state)).map(|b| b.charge);
        assert_eq!(charge(1), Some(Charge::Charging));
        assert_eq!(charge(4), Some(Charge::Full));
        assert_eq!(charge(5), Some(Charge::Idle));
        assert_eq!(charge(0), Some(Charge::Idle));
        assert_eq!(
            battery(&device(true, TYPE_BATTERY, 140.0, 1)).map(|b| b.percent),
            Some(100)
        );
        // A desktop's display device is not present, and a line power device is no battery.
        assert_eq!(battery(&device(false, TYPE_BATTERY, 0.0, 0)), None);
        assert_eq!(battery(&device(true, 1, 100.0, 4)), None);
        assert_eq!(battery(&device(true, TYPE_BATTERY, f64::NAN, 2)), None);
        assert_eq!(battery(&HashMap::new()), None);
    }

    #[test]
    fn the_active_profile_is_balanced_unless_named_otherwise() {
        let active = |name: &'static str| {
            let value = OwnedValue::try_from(Value::from(name)).expect("plain values own");
            profile(&HashMap::from([("ActiveProfile".to_owned(), value)]))
        };
        assert_eq!(active("power-saver"), Profile::PowerSaver);
        assert_eq!(active("performance"), Profile::Performance);
        assert_eq!(active("balanced"), Profile::Balanced);
        assert_eq!(active("something-else"), Profile::Balanced);
        assert_eq!(profile(&HashMap::new()), Profile::Balanced);
    }
}
