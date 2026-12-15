//! The battery, from `UPower`'s display device on the system bus, on its own thread.
//!
//! `UPower` merges every battery into one display device. The thread reads its properties, reads
//! them again on each `PropertiesChanged` signal from it and whenever `UPower` starts or stops, and
//! reports the battery, or `None` while there is none: on a desktop, or without `UPower`. Only
//! changes are reported. A lost bus connection is retried every [`RETRY`]; the thread ends when
//! the service stops.
use super::{Battery, Charge, StatusEvent};
use futures_lite::{StreamExt as _, future};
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
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// How long `UPower` gets to answer one call.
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
    let mut owners = fdo::DBusProxy::new(&connection)
        .await?
        .receive_name_owner_changed_with_args(&[(0, UPOWER)])
        .await?;
    let mut changes = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(UPOWER)?
            .path(DISPLAY_DEVICE)?
            .interface(PROPERTIES)?
            .member("PropertiesChanged")?
            .build(),
        &connection,
        Some(16),
    )
    .await?;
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

/// The display device's battery, or `None` when `UPower` doesn't answer or has none.
async fn read(connection: &Connection) -> Option<Battery> {
    let call = connection.call_method(
        Some(UPOWER),
        DISPLAY_DEVICE,
        Some(PROPERTIES),
        "GetAll",
        &(DEVICE,),
    );
    let reply = future::or(async { call.await.ok() }, async {
        async_io::Timer::after(CALL_TIMEOUT).await;
        None
    })
    .await?;
    let properties: HashMap<String, OwnedValue> = reply.body().deserialize().ok()?;
    battery(&properties)
}

/// The battery `UPower`'s device `properties` describe.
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
    Some(Battery { percent, charge })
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
                charge: Charge::Discharging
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
}
