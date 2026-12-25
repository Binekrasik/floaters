//! The status area between the notification area and the clock: the hotspot, Bluetooth, the wired
//! network, Wi-Fi, the microphone, the volume and the battery.
//!
//! [`Status`] holds what the indicators show. Worker threads report changes as
//! [`StatusEvent`]s; [`network`] follows the connections and their internet access, [`bluetooth`]
//! the Bluetooth hardware, [`power`] `UPower`'s display device and the power profile, and
//! [`audio`] the default sound devices. The taskbar gives the area one slot, [`measure_width`]
//! wide, and draws it with [`paint`]. It hides when no indicator has anything to show. The slot
//! highlights and takes the pointer as one control.
pub(crate) mod audio;
pub(crate) mod bluetooth;
mod bus;
pub(crate) mod network;
pub(crate) mod power;

use crate::{
    model::locale::Strings,
    ui::{icons, layout::BarDensity, squish::squished},
};
use audio::{AudioEvent, Device, Level};
use bluetooth::Bluetooth;
use network::{Access, Hotspot, Medium, Network, Signal, Uplink, Wifi};
use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};
use thornyui::{
    Bounds, FontWeight, Icon, Rgba, Scene, TextSystem, Theme,
    geometry::coordinate,
    theme::{LINE_HEIGHT, TEXT_CAPTION, TEXT_CONTROL},
};

/// How long the dots of a blinking icon show, and then hide.
const BLINK: Duration = Duration::from_millis(500);

/// How opaque the icon of a connection that isn't in use is.
const UNUSED_OPACITY: f32 = 0.4;

/// What the battery reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Battery {
    /// Charge from 0 to 100.
    pub(crate) percent: u8,
    pub(crate) charge: Charge,
    pub(crate) profile: Profile,
}

impl Battery {
    /// The battery with a badge for what matters most: charging, then a power profile other than
    /// balanced.
    fn icon(self) -> Icon {
        match (self.charge, self.profile) {
            (Charge::Charging, _) => icons::BATTERY_CHARGING,
            (_, Profile::PowerSaver) => icons::BATTERY_SAVER,
            (_, Profile::Performance) => icons::BATTERY_PERFORMANCE,
            (_, Profile::Balanced) => icons::BATTERY,
        }
    }
}

/// The system's power profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    PowerSaver,
    /// The usual profile, also when the system has no profiles or names another one.
    Balanced,
    Performance,
}

/// Whether the battery fills, drains or rests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Charge {
    Charging,
    Discharging,
    /// Full and on external power.
    Full,
    /// On external power without charging, or in a state the system doesn't name.
    Idle,
}

/// A change one of the status workers saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusEvent {
    /// The battery changed, or `None` when there is none to show.
    Battery(Option<Battery>),
    /// A default sound device changed.
    Audio(AudioEvent),
    /// The network changed, or `None` when nothing manages it.
    Network(Option<Network>),
    /// Bluetooth changed, or `None` when there is no hardware for it.
    Bluetooth(Option<Bluetooth>),
}

/// What the status area shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) battery: Option<Battery>,
    /// The output's volume, or `None` without an output.
    pub(crate) volume: Option<Level>,
    /// The microphone's volume, or `None` without a microphone.
    pub(crate) microphone: Option<Level>,
    pub(crate) network: Option<Network>,
    pub(crate) bluetooth: Option<Bluetooth>,
    /// When the icons that blink began to; they blink together.
    blinking_since: Option<Instant>,
    /// The last volume request for the output and the microphone; older readings are stale.
    volume_serial: u64,
    microphone_serial: u64,
}

impl Status {
    /// Applies `event` and returns whether anything changed.
    pub(crate) fn apply(&mut self, event: StatusEvent) -> bool {
        match event {
            StatusEvent::Battery(battery) => {
                let changed = self.battery != battery;
                self.battery = battery;
                changed
            }
            StatusEvent::Audio(AudioEvent {
                device,
                level,
                serial,
                ..
            }) => {
                let (shown, expected) = self.device(device);
                // While a slider moves, readings from before its last position would pull it
                // back. A device that went away is gone either way.
                if level.is_some() && serial < *expected {
                    return false;
                }
                let changed = *shown != level;
                *shown = level;
                changed
            }
            StatusEvent::Network(network) => {
                let changed = self.network != network;
                self.network = network;
                let blinks = self.indicators().iter().any(|indicator| indicator.blinks);
                self.blinking_since =
                    blinks.then(|| self.blinking_since.unwrap_or_else(Instant::now));
                changed
            }
            StatusEvent::Bluetooth(bluetooth) => {
                let changed = self.bluetooth != bluetooth;
                self.bluetooth = bluetooth;
                changed
            }
        }
    }

    /// Whether blinking dots are hidden at `now` and when that changes, or `None` while nothing
    /// blinks.
    pub(crate) fn blink(&self, now: Instant) -> Option<Blink> {
        let since = self.blinking_since?;
        let halves = now.saturating_duration_since(since).as_millis() / BLINK.as_millis();
        let halves = u32::try_from(halves).unwrap_or(u32::MAX - 1);
        Some(Blink {
            hidden: halves % 2 == 1,
            next: since + BLINK * (halves + 1),
        })
    }

    fn device(&mut self, device: Device) -> (&mut Option<Level>, &mut u64) {
        match device {
            Device::Sink => (&mut self.volume, &mut self.volume_serial),
            Device::Source => (&mut self.microphone, &mut self.microphone_serial),
        }
    }

    /// Whether there is a device for the sound panel to control.
    pub(crate) fn has_sound(&self) -> bool {
        self.volume.is_some() || self.microphone.is_some()
    }

    /// Shows `device` at `percent` until a reading that includes request `serial` arrives.
    pub(crate) fn expect_volume(&mut self, device: Device, percent: u8, serial: u64) {
        let (shown, expected) = self.device(device);
        *expected = serial;
        if let Some(level) = shown {
            level.percent = percent.into();
            level.muted &= device == Device::Source || percent == 0;
        }
    }

    /// The tooltip, which also serves as the accessible value: "Volume 40% · Charging, 85%".
    pub(crate) fn describe(&self, strings: &Strings) -> Option<String> {
        let hotspot = self.network.and_then(|network| network.hotspot);
        let parts: Vec<String> = [
            hotspot.map(|hotspot| {
                match hotspot {
                    Hotspot::Starting => &strings.hotspot_starting,
                    Hotspot::Active => &strings.hotspot_active,
                    Hotspot::Failed => &strings.hotspot_failed,
                }
                .clone()
            }),
            self.bluetooth.map(|bluetooth| {
                match bluetooth {
                    Bluetooth::Off => &strings.bluetooth_off,
                    Bluetooth::On => &strings.bluetooth_on,
                    Bluetooth::Connected => &strings.bluetooth_connected,
                }
                .clone()
            }),
            self.network
                .map(|network| describe_connection(strings, network.connection)),
            self.microphone.map(|level| {
                describe_level(
                    strings,
                    level,
                    &strings.microphone_level,
                    &strings.microphone_muted,
                )
            }),
            self.volume.map(|level| {
                describe_level(strings, level, &strings.volume_level, &strings.volume_muted)
            }),
            self.describe_battery(strings),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn describe_battery(&self, strings: &Strings) -> Option<String> {
        let battery = self.battery?;
        let percent = percent(strings, battery.percent.into());
        let template = match battery.charge {
            Charge::Charging => &strings.battery_charging,
            Charge::Discharging => &strings.battery_discharging,
            Charge::Full => &strings.battery_full,
            Charge::Idle => &strings.battery_plugged,
        };
        let charge = Strings::fill(template, &[("percent", &percent)]);
        let profile = match battery.profile {
            Profile::PowerSaver => &strings.power_saver,
            Profile::Balanced => return Some(charge),
            Profile::Performance => &strings.power_performance,
        };
        Some(format!("{charge} · {profile}"))
    }

    /// The icons before the battery in reading order.
    fn indicators(&self) -> Vec<Indicator> {
        let hotspot = self.network.and_then(|network| network.hotspot);
        let wired = self
            .network
            .map(|network| wired_indicator(network.connection));
        let wifi = self
            .network
            .and_then(|network| Some(wifi_indicator(network.wifi?, network.connection)));
        hotspot
            .map(hotspot_indicator)
            .into_iter()
            .chain(self.bluetooth.map(bluetooth_indicator))
            .chain(wired)
            .chain(wifi)
            .chain(self.microphone.map(|level| Indicator {
                device: Some(Device::Source),
                ..Indicator::new(microphone_icon(level))
            }))
            .chain(self.volume.map(|level| Indicator {
                device: Some(Device::Sink),
                ..Indicator::new(volume_icon(level))
            }))
            .collect()
    }
}

/// Where a blink is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Blink {
    /// Whether the dots are hidden.
    hidden: bool,
    /// When that changes.
    pub(crate) next: Instant,
}

/// One icon of the status area.
#[derive(Clone, Copy)]
struct Indicator {
    icon: Icon,
    /// The sound device it stands for, if any.
    device: Option<Device>,
    /// Whether it is greyed out, as a connection that isn't in use.
    unused: bool,
    /// Whether its dots blink.
    blinks: bool,
}

impl Indicator {
    fn new(icon: Icon) -> Self {
        Self {
            icon,
            device: None,
            unused: false,
            blinks: false,
        }
    }
}

fn hotspot_indicator(hotspot: Hotspot) -> Indicator {
    Indicator {
        blinks: hotspot == Hotspot::Starting,
        ..Indicator::new(match hotspot {
            Hotspot::Starting | Hotspot::Active => icons::HOTSPOT,
            Hotspot::Failed => icons::HOTSPOT_ALERT,
        })
    }
}

fn bluetooth_indicator(bluetooth: Bluetooth) -> Indicator {
    Indicator::new(match bluetooth {
        Bluetooth::Off => icons::BLUETOOTH_OFF,
        Bluetooth::On => icons::BLUETOOTH,
        Bluetooth::Connected => icons::BLUETOOTH_CONNECTED,
    })
}

/// The wired network's icon, which also tells when there is no connection at all.
fn wired_indicator(connection: Option<Uplink>) -> Indicator {
    match connection {
        None => Indicator::new(icons::NETWORK_NONE),
        Some(Uplink {
            medium: Medium::Wifi,
            ..
        }) => Indicator {
            unused: true,
            ..Indicator::new(icons::ETHERNET)
        },
        Some(Uplink {
            medium: Medium::Wired,
            access,
        }) => Indicator {
            blinks: access == Access::Checking,
            ..Indicator::new(match access {
                Access::Checking | Access::Online => icons::ETHERNET,
                Access::Offline => icons::ETHERNET_ALERT,
                Access::Portal => icons::ETHERNET_QUESTION,
            })
        },
    }
}

fn wifi_indicator(wifi: Wifi, connection: Option<Uplink>) -> Indicator {
    let Some(Uplink {
        medium: Medium::Wifi,
        access,
    }) = connection
    else {
        return Indicator {
            unused: true,
            ..Indicator::new(match wifi.signal {
                Some(Signal::Weak) => icons::WIFI_1,
                Some(Signal::Fair) => icons::WIFI_2,
                // Without a network there is no signal to show, only the hardware.
                Some(Signal::Good) | None => icons::WIFI_3,
            })
        };
    };
    let (plain, alert, question) = match wifi.signal {
        // While connecting, the signal isn't known yet.
        Some(Signal::Weak) | None => (icons::WIFI_1, icons::WIFI_1_ALERT, icons::WIFI_1_QUESTION),
        Some(Signal::Fair) => (icons::WIFI_2, icons::WIFI_2_ALERT, icons::WIFI_2_QUESTION),
        Some(Signal::Good) => (icons::WIFI_3, icons::WIFI_3_ALERT, icons::WIFI_3_QUESTION),
    };
    Indicator {
        blinks: access == Access::Checking,
        ..Indicator::new(match access {
            Access::Checking | Access::Online => plain,
            Access::Offline => alert,
            Access::Portal => question,
        })
    }
}

/// The connection in use and its internet access: "Wi-Fi connected".
fn describe_connection(strings: &Strings, connection: Option<Uplink>) -> String {
    let Some(Uplink { medium, access }) = connection else {
        return strings.network_none.clone();
    };
    let network = match medium {
        Medium::Wired => &strings.network_wired,
        Medium::Wifi => &strings.network_wifi,
    };
    let template = match access {
        Access::Checking => &strings.network_checking,
        Access::Online => &strings.network_online,
        Access::Offline => &strings.network_offline,
        Access::Portal => &strings.network_portal,
    };
    Strings::fill(template, &[("network", network)])
}

/// `level` filled into `template`, or `muted` as it is.
fn describe_level(strings: &Strings, level: Level, template: &str, muted: &str) -> String {
    if level.muted {
        return muted.to_owned();
    }
    let percent = percent(strings, level.percent);
    Strings::fill(template, &[("percent", &percent)])
}

/// The speaker for an output at `level`, with more waves the louder it is.
pub(crate) fn volume_icon(level: Level) -> Icon {
    match level.percent {
        _ if level.muted => icons::VOLUME_OFF,
        0 => icons::VOLUME_OFF,
        1..=35 => icons::VOLUME_LOW,
        36..=75 => icons::VOLUME_MEDIUM,
        _ => icons::VOLUME_HIGH,
    }
}

/// The microphone at `level`, struck through when it records nothing.
pub(crate) fn microphone_icon(level: Level) -> Icon {
    if level.muted || level.percent == 0 {
        icons::MICROPHONE_MUTED
    } else {
        icons::MICROPHONE
    }
}

/// `value` as a percentage in the shell's language: "85%" or "85 %".
pub(crate) fn percent(strings: &Strings, value: u16) -> String {
    Strings::fill(&strings.percent, &[("value", &value.to_string())])
}

/// Sizes of the indicators at one taskbar density, in logical pixels.
struct Metrics {
    /// The battery's width and height.
    mark: (f32, f32),
    /// Space between the mark and the percentage.
    spacing: f32,
    /// Side of the icons before the battery.
    icon: f32,
    /// Space between neighbouring indicators.
    gap: f32,
    /// Space between the slot's edges and its content.
    padding: f32,
    /// Text size of the percentage.
    text: fn(&Theme) -> f32,
}

impl Metrics {
    fn of(density: BarDensity) -> Self {
        let battery = |height: f32| {
            let (natural_w, natural_h) = crate::ui::symbol::BATTERY;
            ((natural_w * height / natural_h).round(), height)
        };
        match density {
            BarDensity::Regular => Self {
                mark: battery(9.0),
                spacing: 6.0,
                icon: 16.0,
                gap: 8.0,
                padding: 8.0,
                text: |theme| theme.text(TEXT_CONTROL),
            },
            BarDensity::Compact => Self {
                mark: battery(8.0),
                spacing: 5.0,
                icon: 15.0,
                gap: 6.0,
                padding: 6.0,
                text: |theme| {
                    let fits = (density_height(BarDensity::Compact) - 2.0) / LINE_HEIGHT;
                    theme.text(TEXT_CAPTION).min(fits).max(8.0)
                },
            },
        }
    }
}

fn density_height(density: BarDensity) -> f32 {
    #[expect(clippy::cast_precision_loss, reason = "bar heights are at most 44 px")]
    let height = density.height() as f32;
    height
}

/// The width, in physical pixels, of the taskbar's icon strokes at `density` and `scale`: as heavy
/// as the status area's text.
pub(crate) fn stroke_width(theme: &Theme, density: BarDensity, scale: f32) -> u32 {
    crate::ui::stroke::width((Metrics::of(density).text)(theme), scale)
}

/// The width the status area needs at `density`, or zero when it shows nothing.
pub(crate) fn measure_width(
    theme: &Theme,
    strings: &Strings,
    status: &Status,
    density: BarDensity,
    text: &mut TextSystem,
) -> u32 {
    let metrics = Metrics::of(density);
    let battery = status.battery.map(|battery| {
        let label = text.measure(
            &percent(strings, battery.percent.into()),
            (metrics.text)(theme),
            FontWeight::MEDIUM,
        );
        metrics.mark.0 + metrics.spacing + label
    });
    let icons = status.indicators().into_iter().map(|_| metrics.icon);
    let widths = icons.chain(battery);
    // Every indicator but the first has a gap before it.
    let Some(content) = widths.reduce(|total, width| total + metrics.gap + width) else {
        return 0;
    };
    let width = metrics.padding * 2.0 + content;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the area is a few dozen pixels wide"
    )]
    let width = width.ceil() as u32;
    width
}

/// The middle of `device`'s icon in the status area at `slot`, or of the slot when it doesn't show
/// the device.
pub(crate) fn icon_centre(
    status: &Status,
    device: Device,
    density: BarDensity,
    slot: thornyui::Rect,
    rtl: bool,
) -> u32 {
    let indicators = status.indicators();
    let Some(index) = indicators
        .iter()
        .position(|indicator| indicator.device == Some(device))
    else {
        return slot.x + slot.width / 2;
    };
    let metrics = Metrics::of(density);
    #[expect(clippy::cast_precision_loss, reason = "there are a handful of icons")]
    let before = (metrics.icon + metrics.gap) * index as f32;
    let offset = crate::ui::layout::whole_pixels(metrics.padding + before + metrics.icon / 2.0);
    if rtl {
        slot.right().saturating_sub(offset)
    } else {
        slot.x + offset
    }
}

/// The device whose icon is at `x` in the status area at `slot`. Each icon's area reaches half way
/// to its neighbours and to the slot's edges; the other indicators belong to neither device.
pub(crate) fn device_at(
    status: &Status,
    density: BarDensity,
    slot: thornyui::Rect,
    rtl: bool,
    x: f32,
) -> Option<Device> {
    let metrics = Metrics::of(density);
    let from_start = if rtl {
        coordinate(slot.right()) - x
    } else {
        x - coordinate(slot.x)
    };
    let indicators = status.indicators();
    let mut end = metrics.padding - metrics.gap / 2.0;
    for indicator in &indicators {
        end += metrics.icon + metrics.gap;
        if from_start < end {
            return indicator.device;
        }
    }
    indicators
        .last()
        .filter(|_| status.battery.is_none())
        .and_then(|indicator| indicator.device)
}

/// Draws the indicators centred in `bounds`: the icons, then a white battery filled to its charge,
/// badged with its state, and its percentage. A press leaves each symbol `press_scale` of its size
/// about its own centre. Blinking icons go without their dots while `blink` hides them.
#[expect(
    clippy::too_many_arguments,
    reason = "the indicators' content, where they go and how far they are pressed"
)]
pub(crate) fn paint(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    strings: &Strings,
    status: &Status,
    density: BarDensity,
    bounds: Bounds,
    press_scale: f32,
    blink: Option<Blink>,
) {
    let metrics = Metrics::of(density);
    let size = (metrics.text)(theme);
    let battery = status.battery.map(|battery| {
        let label = text.shape(
            &percent(strings, battery.percent.into()),
            size,
            FontWeight::MEDIUM,
            scene.scale(),
        );
        (battery, label)
    });
    let indicators = status.indicators();
    let battery_width = battery
        .as_ref()
        .map(|(_, label)| metrics.mark.0 + metrics.spacing + label.width());
    let Some(content) = indicators
        .iter()
        .map(|_| metrics.icon)
        .chain(battery_width)
        .reduce(|total, width| total + metrics.gap + width)
    else {
        return;
    };
    let rtl = theme.is_rtl();
    let left = bounds.x + (bounds.width - content) / 2.0;
    // Where an indicator `width` wide goes when `before` already sits between it and the start.
    let place = |before: f32, width: f32| {
        if rtl {
            left + content - before - width
        } else {
            left + before
        }
    };
    let centre = bounds.y + bounds.height / 2.0;
    let scale = scene.scale();
    let label_y = centre - size * LINE_HEIGHT / 2.0;
    let (digit_top, digit_bottom) = digit_bounds(text, size, scale);
    // All indicators share the digits' visual vertical centre.
    let visual_centre_px = (label_y * scale).round() + f32::midpoint(digit_top, digit_bottom);
    let visual_centre = visual_centre_px / scale;
    let icon_pixels = crate::ui::stroke::physical_side(metrics.icon, scale);
    let mut before = 0.0;
    for indicator in indicators {
        let mask = if indicator.blinks && blink.is_some_and(|blink| blink.hidden) {
            crate::ui::symbol::icon_without_dots(indicator.icon, icon_pixels)
        } else {
            crate::ui::symbol::icon(indicator.icon, icon_pixels)
        };
        if let Some(mask) = mask {
            let middle = place(before, metrics.icon) + metrics.icon / 2.0;
            let mask = squished(&mask, press_scale);
            let color = Rgba {
                alpha: if indicator.unused {
                    UNUSED_OPACITY
                } else {
                    1.0
                },
                ..WHITE
            };
            crate::ui::stroke::draw(scene, &mask, middle, visual_centre, color);
        }
        before += metrics.icon + metrics.gap;
    }
    let Some((battery, label)) = battery else {
        return;
    };
    let mark_x = place(before, metrics.mark.0);
    let label_x = place(before + metrics.mark.0 + metrics.spacing, label.width());
    if let Some(mask) =
        crate::ui::symbol::battery(battery.icon(), battery.percent, metrics.mark.1, scale, rtl)
    {
        let (width, height) = (coordinate(mask.width()), coordinate(mask.height()));
        // The body starts at the mask's outer edge.
        let left = if rtl {
            ((mark_x + metrics.mark.0) * scale).round() - width
        } else {
            (mark_x * scale).round()
        };
        let top = (visual_centre_px - height / 2.0).round();
        scene.mask(
            Bounds::new(left / scale, top / scale, width / scale, height / scale),
            &squished(&mask, press_scale),
            WHITE,
        );
    }
    scene.text(&label, label_x, label_y, WHITE);
}

const WHITE: Rgba = Rgba {
    red: 1.0,
    green: 1.0,
    blue: 1.0,
    alpha: 1.0,
};

/// Where the digits' ink begins and ends below the origin of `size` text at `scale`, in physical
/// pixels: the first row and just past the last row a digit mostly covers. Rendered once per size
/// and scale, because glyphs sit on the baseline to a fraction of a pixel and the font metrics
/// alone miss that by a row.
fn digit_bounds(text: &mut TextSystem, size: f32, scale: f32) -> (f32, f32) {
    let key = (size.to_bits(), scale.to_bits());
    if let Some(bounds) = DIGIT_BOUNDS.with(|cache| cache.borrow().get(&key).copied()) {
        return bounds;
    }
    let line = text.shape("0", size, FontWeight::MEDIUM, scale);
    let mut scene = Scene::new(scale);
    scene.text(&line, 0.0, 0.0, WHITE);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a digit is a few dozen pixels"
    )]
    let (width, height) = (
        (line.width() * scale).ceil() as u32 + 2,
        (line.height() * scale).ceil() as u32 + 2,
    );
    let bounds = thornyui::software::render(&scene, width, height, Rgba::TRANSPARENT)
        .and_then(|image| {
            let covered =
                |y| (0..width).any(|x| image.pixel(x, y).is_some_and(|pixel| pixel[3] >= 128));
            let top = (0..height).find(|&y| covered(y))?;
            let bottom = (0..height).rev().find(|&y| covered(y))?;
            Some((coordinate(top), coordinate(bottom) + 1.0))
        })
        .unwrap_or((0.0, (size * scale).round()));
    DIGIT_BOUNDS.with(|cache| cache.borrow_mut().insert(key, bounds));
    bounds
}

thread_local! {
    /// [`digit_bounds`] by text size and scale.
    static DIGIT_BOUNDS: RefCell<HashMap<(u32, u32), (f32, f32)>> = RefCell::new(HashMap::new());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::locale::Locale;

    fn strings() -> std::sync::Arc<Strings> {
        Locale::resolve("en").strings
    }

    #[test]
    fn events_report_changes_once() {
        let mut status = Status::default();
        let battery = Battery {
            percent: 85,
            charge: Charge::Discharging,
            profile: Profile::Balanced,
        };
        assert!(status.apply(StatusEvent::Battery(Some(battery))));
        assert!(!status.apply(StatusEvent::Battery(Some(battery))));
        assert!(status.apply(StatusEvent::Battery(None)));
        assert_eq!(status, Status::default());
    }

    #[test]
    fn the_battery_shows_charging_before_the_power_profile() {
        let icon = |charge, profile| {
            Battery {
                percent: 50,
                charge,
                profile,
            }
            .icon()
            .name()
        };
        for profile in [Profile::PowerSaver, Profile::Balanced, Profile::Performance] {
            assert_eq!(
                icon(Charge::Charging, profile),
                icons::BATTERY_CHARGING.name()
            );
        }
        for charge in [Charge::Discharging, Charge::Full, Charge::Idle] {
            assert_eq!(
                icon(charge, Profile::PowerSaver),
                icons::BATTERY_SAVER.name()
            );
            assert_eq!(icon(charge, Profile::Balanced), icons::BATTERY.name());
            assert_eq!(
                icon(charge, Profile::Performance),
                icons::BATTERY_PERFORMANCE.name()
            );
        }
    }

    #[test]
    fn descriptions_name_the_power_profile_unless_balanced() {
        let status = |profile| Status {
            battery: Some(Battery {
                percent: 42,
                charge: Charge::Charging,
                profile,
            }),
            ..Status::default()
        };
        let strings = strings();
        assert_eq!(
            status(Profile::PowerSaver).describe(&strings).as_deref(),
            Some("Charging, 42% · Power saver")
        );
        assert_eq!(
            status(Profile::Performance).describe(&strings).as_deref(),
            Some("Charging, 42% · Performance mode")
        );
    }

    #[test]
    fn descriptions_name_the_charge() {
        let strings = strings();
        let describe = |charge| {
            Status {
                battery: Some(Battery {
                    percent: 42,
                    charge,
                    profile: Profile::Balanced,
                }),
                ..Status::default()
            }
            .describe(&strings)
        };
        assert_eq!(
            describe(Charge::Discharging).as_deref(),
            Some("42% remaining")
        );
        assert_eq!(describe(Charge::Charging).as_deref(), Some("Charging, 42%"));
        assert_eq!(describe(Charge::Idle).as_deref(), Some("Plugged in, 42%"));
        assert_eq!(describe(Charge::Full).as_deref(), Some("Fully charged"));
        assert_eq!(Status::default().describe(&strings), None);
        let czech = Locale::resolve("cs").strings;
        assert_eq!(percent(&czech, 7), "7\u{a0}%");
    }
    fn level(percent: u16) -> Level {
        Level {
            percent,
            muted: false,
        }
    }

    #[test]
    fn the_volume_icon_has_four_steps_and_the_microphone_two() {
        for (percent, icon) in [
            (0, icons::VOLUME_OFF),
            (1, icons::VOLUME_LOW),
            (35, icons::VOLUME_LOW),
            (36, icons::VOLUME_MEDIUM),
            (75, icons::VOLUME_MEDIUM),
            (76, icons::VOLUME_HIGH),
            (100, icons::VOLUME_HIGH),
            (150, icons::VOLUME_HIGH),
        ] {
            assert_eq!(volume_icon(level(percent)).name(), icon.name(), "{percent}");
        }
        let muted = Level {
            percent: 80,
            muted: true,
        };
        assert_eq!(volume_icon(muted).name(), icons::VOLUME_OFF.name());
        assert_eq!(microphone_icon(level(1)).name(), icons::MICROPHONE.name());
        for silent in [level(0), muted] {
            assert_eq!(
                microphone_icon(silent).name(),
                icons::MICROPHONE_MUTED.name()
            );
        }
    }

    #[test]
    fn a_moving_slider_ignores_readings_from_before_it_moved() {
        let reading = |percent, serial| {
            StatusEvent::Audio(AudioEvent {
                device: Device::Sink,
                level: Some(level(percent)),
                serial,
                adjusted: true,
            })
        };
        let mut status = Status::default();
        assert!(status.apply(reading(40, 0)));
        status.expect_volume(Device::Sink, 55, 3);
        assert!(!status.apply(reading(45, 2)));
        assert_eq!(status.volume, Some(level(55)));
        assert!(!status.apply(reading(55, 3)));
        assert!(status.apply(reading(20, 3)));
        status.expect_volume(Device::Sink, 30, 4);
        let gone = AudioEvent {
            device: Device::Sink,
            level: None,
            serial: 3,
            adjusted: false,
        };
        assert!(status.apply(StatusEvent::Audio(gone)));
    }

    #[test]
    fn popups_rise_from_their_devices_icon_in_either_direction() {
        let slot = thornyui::Rect::new(1000, 0, 120, 44);
        let mut status = Status {
            volume: Some(level(40)),
            ..Status::default()
        };
        let centre_of = |status: &Status, device, rtl| {
            icon_centre(status, device, BarDensity::Regular, slot, rtl)
        };
        let centre = |status: &Status, rtl| centre_of(status, Device::Sink, rtl);
        assert_eq!(centre(&status, false), 1000 + 8 + 8);
        assert_eq!(centre(&status, true), 1120 - 8 - 8);
        status.microphone = Some(level(70));
        assert_eq!(centre(&status, false), 1000 + 8 + 16 + 8 + 8);
        assert_eq!(centre_of(&status, Device::Source, false), 1000 + 8 + 8);
        assert_eq!(centre_of(&status, Device::Source, true), 1120 - 8 - 8);
    }

    #[test]
    fn each_sound_icon_owns_the_space_around_it() {
        let slot = thornyui::Rect::new(1000, 0, 120, 44);
        let mut status = Status {
            volume: Some(level(40)),
            microphone: Some(level(70)),
            ..Status::default()
        };
        let at = |status: &Status, rtl, x| device_at(status, BarDensity::Regular, slot, rtl, x);
        assert_eq!(at(&status, false, 1000.0), Some(Device::Source));
        assert_eq!(at(&status, false, 1027.0), Some(Device::Source));
        assert_eq!(at(&status, false, 1029.0), Some(Device::Sink));
        assert_eq!(at(&status, false, 1119.0), Some(Device::Sink));
        assert_eq!(at(&status, true, 1119.0), Some(Device::Source));
        assert_eq!(at(&status, true, 1080.0), Some(Device::Sink));
        status.battery = Some(Battery {
            percent: 85,
            charge: Charge::Charging,
            profile: Profile::Balanced,
        });
        assert_eq!(at(&status, false, 1051.0), Some(Device::Sink));
        assert_eq!(at(&status, false, 1053.0), None);
        status.microphone = None;
        assert_eq!(at(&status, false, 1001.0), Some(Device::Sink));
        status.volume = None;
        assert_eq!(at(&status, false, 1001.0), None);
    }

    #[test]
    fn the_slot_holds_every_indicator_and_the_tooltip_names_them() {
        let strings = strings();
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let mut width = |status: &Status| {
            measure_width(&theme, &strings, status, BarDensity::Regular, &mut text)
        };
        let mut status = Status::default();
        assert_eq!(width(&status), 0);
        status.volume = Some(level(40));
        assert_eq!(width(&status), 16 + 16);
        status.microphone = Some(Level {
            percent: 70,
            muted: true,
        });
        assert_eq!(width(&status), 16 + 16 + 8 + 16);
        status.battery = Some(Battery {
            percent: 85,
            charge: Charge::Charging,
            profile: Profile::Balanced,
        });
        assert!(width(&status) > 16 + 16 + 8 + 16 + 8 + 18);
        assert_eq!(
            status.describe(&strings).as_deref(),
            Some("Microphone muted · Volume 40% · Charging, 85%")
        );
    }

    fn network(connection: Option<(Medium, Access)>, wifi: Option<Wifi>) -> Network {
        Network {
            connection: connection.map(|(medium, access)| Uplink { medium, access }),
            wifi,
            hotspot: None,
        }
    }

    fn wifi(signal: Option<Signal>) -> Wifi {
        Wifi { signal }
    }

    /// The names of the icons shown, with whether they are greyed out and whether they blink.
    fn shown(status: &Status) -> Vec<(&'static str, bool, bool)> {
        status
            .indicators()
            .iter()
            .map(|indicator| (indicator.icon.name(), indicator.unused, indicator.blinks))
            .collect()
    }

    #[test]
    fn the_wired_icon_follows_the_internet_access() {
        for (access, icon, blinks) in [
            (Access::Checking, "ethernet", true),
            (Access::Online, "ethernet", false),
            (Access::Offline, "ethernet-alert", false),
            (Access::Portal, "ethernet-question", false),
        ] {
            let status = Status {
                network: Some(network(Some((Medium::Wired, access)), None)),
                ..Status::default()
            };
            assert_eq!(shown(&status), [(icon, false, blinks)]);
        }
        let nothing = Status {
            network: Some(network(None, None)),
            ..Status::default()
        };
        assert_eq!(shown(&nothing), [("network-none", false, false)]);
    }

    #[test]
    fn wifi_follows_the_signal_and_access_and_greys_out_the_wired_icon() {
        for (signal, bars) in [(Signal::Weak, 1), (Signal::Fair, 2), (Signal::Good, 3)] {
            for (access, sign, blinks) in [
                (Access::Checking, "", true),
                (Access::Online, "", false),
                (Access::Offline, "-alert", false),
                (Access::Portal, "-question", false),
            ] {
                let status = Status {
                    network: Some(network(
                        Some((Medium::Wifi, access)),
                        Some(wifi(Some(signal))),
                    )),
                    ..Status::default()
                };
                let icon = format!("wifi-{bars}{sign}");
                assert_eq!(
                    shown(&status),
                    [("ethernet", true, false), (icon.as_str(), false, blinks)]
                );
            }
        }
    }

    #[test]
    fn wifi_that_is_not_in_use_is_grey_and_never_blinks() {
        let shown = |connection, signal| {
            let status = Status {
                network: Some(network(connection, Some(wifi(signal)))),
                ..Status::default()
            };
            shown(&status)
        };
        let wired = Some((Medium::Wired, Access::Checking));
        assert_eq!(
            shown(wired, Some(Signal::Fair)),
            [("ethernet", false, true), ("wifi-2", true, false)]
        );
        assert_eq!(
            shown(None, None),
            [("network-none", false, false), ("wifi-3", true, false)]
        );
    }

    #[test]
    fn hotspot_and_bluetooth_come_first_and_only_when_there_is_something_to_show() {
        let mut status = Status {
            volume: Some(level(80)),
            ..Status::default()
        };
        for (bluetooth, icon) in [
            (Bluetooth::Off, "bluetooth-off"),
            (Bluetooth::On, "bluetooth"),
            (Bluetooth::Connected, "bluetooth-connected"),
        ] {
            assert!(status.apply(StatusEvent::Bluetooth(Some(bluetooth))));
            assert_eq!(shown(&status)[0], (icon, false, false));
        }
        for (hotspot, icon, blinks) in [
            (Hotspot::Starting, "hotspot", true),
            (Hotspot::Active, "hotspot", false),
            (Hotspot::Failed, "hotspot-alert", false),
        ] {
            // Without internet access it is the plain icon all the same.
            let network = Network {
                hotspot: Some(hotspot),
                ..network(None, None)
            };
            status.apply(StatusEvent::Network(Some(network)));
            assert_eq!(
                shown(&status),
                [
                    (icon, false, blinks),
                    ("bluetooth-connected", false, false),
                    ("network-none", false, false),
                    ("volume-high", false, false),
                ]
            );
        }
        status.apply(StatusEvent::Network(None));
        status.apply(StatusEvent::Bluetooth(None));
        assert_eq!(shown(&status), [("volume-high", false, false)]);
    }

    #[test]
    fn dots_show_for_half_a_second_and_hide_for_another() {
        let mut status = Status::default();
        let checking = network(Some((Medium::Wired, Access::Checking)), None);
        assert_eq!(status.blink(Instant::now()), None);
        status.apply(StatusEvent::Network(Some(checking)));
        let start = status.blinking_since.expect("it blinks");
        let at = |status: &Status, milliseconds| {
            let blink = status
                .blink(start + Duration::from_millis(milliseconds))
                .expect("it blinks");
            (blink.hidden, (blink.next - start).as_millis())
        };
        assert_eq!(at(&status, 0), (false, 500));
        assert_eq!(at(&status, 499), (false, 500));
        assert_eq!(at(&status, 500), (true, 1000));
        assert_eq!(at(&status, 999), (true, 1000));
        assert_eq!(at(&status, 1000), (false, 1500));
        // Another icon that starts to blink keeps the rhythm.
        status.apply(StatusEvent::Network(Some(Network {
            hotspot: Some(Hotspot::Starting),
            ..checking
        })));
        assert_eq!(status.blinking_since, Some(start));
        let online = network(Some((Medium::Wired, Access::Online)), None);
        status.apply(StatusEvent::Network(Some(online)));
        assert_eq!(status.blink(start), None);
    }

    #[test]
    fn network_icons_push_the_sound_icons_along_and_take_no_scrolling() {
        let slot = thornyui::Rect::new(1000, 0, 200, 44);
        let status = Status {
            volume: Some(level(40)),
            network: Some(network(None, Some(wifi(None)))),
            ..Status::default()
        };
        let at = |x| device_at(&status, BarDensity::Regular, slot, false, x);
        assert_eq!(at(1001.0), None);
        assert_eq!(at(1000.0 + 8.0 + 24.0 + 10.0), None);
        assert_eq!(at(1000.0 + 8.0 + 48.0 + 8.0), Some(Device::Sink));
        assert_eq!(
            icon_centre(&status, Device::Sink, BarDensity::Regular, slot, false),
            1000 + 8 + 48 + 8
        );
    }

    #[test]
    fn descriptions_name_the_connection_in_use() {
        let strings = strings();
        let describe = |status: &Status| status.describe(&strings).expect("a description");
        let mut status = Status {
            network: Some(network(None, Some(wifi(None)))),
            ..Status::default()
        };
        assert_eq!(describe(&status), "No network connection");
        for (access, text) in [
            (Access::Checking, "Wi-Fi: checking internet access"),
            (Access::Online, "Wi-Fi connected"),
            (Access::Offline, "Wi-Fi: no internet access"),
            (Access::Portal, "Wi-Fi: sign-in required"),
        ] {
            status.network = Some(network(
                Some((Medium::Wifi, access)),
                Some(wifi(Some(Signal::Good))),
            ));
            assert_eq!(describe(&status), text);
        }
        status.bluetooth = Some(Bluetooth::On);
        status.network = Some(Network {
            hotspot: Some(Hotspot::Active),
            ..network(Some((Medium::Wired, Access::Online)), None)
        });
        assert_eq!(
            describe(&status),
            "Hotspot on · Bluetooth on · Ethernet connected"
        );
    }
}
