//! The status area between the notification area and the clock, in two sections: the microphone
//! and the volume, then the hotspot, Bluetooth, the network connections and the battery.
//!
//! [`Status`] holds what the indicators show. Worker threads report changes as
//! [`StatusEvent`]s; [`network`] follows the connections and their internet access, [`bluetooth`]
//! the Bluetooth hardware, [`power`] `UPower`'s display device and the power profile, and
//! [`audio`] the default sound devices. [`arrange`] lines up a [`Section`]'s marks, the taskbar gives it
//! a slot as wide as that and draws each mark with [`paint_mark`]. A section hides when it has
//! nothing to show, and highlights and takes the pointer as one control.
pub(crate) mod audio;
pub(crate) mod bluetooth;
mod bus;
pub(crate) mod network;
pub(crate) mod power;

use crate::{
    model::locale::Strings,
    ui::{icons, layout::BarDensity, squish::squished},
};
use audio::{AppStream, AudioEvent, Device, Level, StreamsEvent};
use bluetooth::Bluetooth;
use network::{Access, Hotspot, Medium, Network, Signal, Uplink};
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

/// One of the two controls the status area consists of, in reading order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    /// The microphone and the volume.
    Sound,
    /// The hotspot, Bluetooth, the network connections and the battery.
    System,
}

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
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StatusEvent {
    /// The battery changed, or `None` when there is none to show.
    Battery(Option<Battery>),
    /// A default sound device changed.
    Audio(AudioEvent),
    /// The applications' streams on a default sound device changed.
    Streams(StreamsEvent),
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
    /// What applications play on the output and record from the microphone.
    playing: Streams,
    recording: Streams,
}

/// The applications' streams on one device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Streams {
    shown: Vec<AppStream>,
    /// The last request that changes them; older readings are stale.
    serial: u64,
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
            StatusEvent::Streams(event) => {
                let streams = self.streams_mut(event.device);
                if event.serial < streams.serial {
                    return false;
                }
                let changed = streams.shown != event.streams;
                streams.shown = event.streams;
                changed
            }
            StatusEvent::Network(network) => {
                let changed = self.network != network;
                self.network = network;
                let blinks = self
                    .indicators(Section::System)
                    .iter()
                    .any(|indicator| indicator.blinks);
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

    /// How loud `device` is, as shown.
    pub(crate) const fn level(&self, device: Device) -> Option<Level> {
        match device {
            Device::Sink => self.volume,
            Device::Source => self.microphone,
        }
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

    const fn streams_mut(&mut self, device: Device) -> &mut Streams {
        match device {
            Device::Sink => &mut self.playing,
            Device::Source => &mut self.recording,
        }
    }

    /// The applications' streams on `device`, as shown.
    pub(crate) fn streams(&self, device: Device) -> &[AppStream] {
        match device {
            Device::Sink => &self.playing.shown,
            Device::Source => &self.recording.shown,
        }
    }

    /// Shows the streams numbered `indices` on `device` at `percent` until a reading that includes
    /// request `serial` arrives.
    pub(crate) fn expect_app_volume(
        &mut self,
        device: Device,
        indices: &[u32],
        percent: u8,
        serial: u64,
    ) {
        self.expect_streams(device, indices, serial, |level| {
            level.percent = percent.into();
            level.muted &= device == Device::Source || percent == 0;
        });
    }

    /// [`Self::expect_app_volume`] for muting.
    pub(crate) fn expect_app_muted(
        &mut self,
        device: Device,
        indices: &[u32],
        muted: bool,
        serial: u64,
    ) {
        self.expect_streams(device, indices, serial, |level| level.muted = muted);
    }

    fn expect_streams(
        &mut self,
        device: Device,
        indices: &[u32],
        serial: u64,
        change: impl Fn(&mut Level),
    ) {
        let streams = self.streams_mut(device);
        streams.serial = serial;
        for stream in &mut streams.shown {
            if indices.contains(&stream.index) {
                change(&mut stream.level);
            }
        }
    }

    /// The tooltip of `section`, which also serves as its accessible value:
    /// "Microphone muted · Volume 40%".
    pub(crate) fn describe(&self, section: Section, strings: &Strings) -> Option<String> {
        let parts = match section {
            Section::Sound => vec![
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
            ],
            Section::System => vec![
                self.network
                    .and_then(|network| network.hotspot)
                    .map(|hotspot| {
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
                self.describe_battery(strings),
            ],
        };
        let parts: Vec<String> = parts.into_iter().flatten().collect();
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

    /// The icons of `section` in reading order; the battery comes after them.
    fn indicators(&self, section: Section) -> Vec<Indicator> {
        match section {
            Section::Sound => self
                .sound_devices()
                .into_iter()
                .map(|(device, level)| match device {
                    Device::Source => Indicator::new(MarkKey::Microphone, microphone_icon(level)),
                    Device::Sink => Indicator::new(MarkKey::Volume, volume_icon(level)),
                })
                .collect(),
            Section::System => self
                .network
                .and_then(|network| network.hotspot)
                .map(hotspot_indicator)
                .into_iter()
                .chain(self.bluetooth.map(bluetooth_indicator))
                .chain(self.network.into_iter().flat_map(network_indicators))
                .collect(),
        }
    }

    /// The sound devices there are, in reading order.
    fn sound_devices(&self) -> Vec<(Device, Level)> {
        [
            (Device::Source, self.microphone),
            (Device::Sink, self.volume),
        ]
        .into_iter()
        .filter_map(|(device, level)| Some((device, level?)))
        .collect()
    }

    /// The battery, if `section` shows it.
    fn battery_in(&self, section: Section) -> Option<Battery> {
        self.battery.filter(|_| section == Section::System)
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

/// What a mark of the status area stands for. It keeps its key while its look changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkKey {
    Microphone,
    Volume,
    Hotspot,
    Bluetooth,
    Wired,
    /// Wi-Fi, or the crossed out globe that takes its place without any connection.
    Wireless,
    Battery,
}

/// What a mark of the status area looks like.
#[derive(Clone, Copy)]
pub(crate) enum Mark {
    Icon(Indicator),
    /// The battery and its percentage.
    Battery(Battery),
}

/// One icon of the status area.
#[derive(Clone, Copy)]
pub(crate) struct Indicator {
    key: MarkKey,
    icon: Icon,
    /// Whether it is greyed out, as a connection that isn't the one in use.
    unused: bool,
    /// Whether its dots blink.
    blinks: bool,
}

impl Indicator {
    fn new(key: MarkKey, icon: Icon) -> Self {
        Self {
            key,
            icon,
            unused: false,
            blinks: false,
        }
    }
}

fn hotspot_indicator(hotspot: Hotspot) -> Indicator {
    Indicator {
        blinks: hotspot == Hotspot::Starting,
        ..Indicator::new(
            MarkKey::Hotspot,
            match hotspot {
                Hotspot::Starting | Hotspot::Active => icons::HOTSPOT,
                Hotspot::Failed => icons::HOTSPOT_ALERT,
            },
        )
    }
}

fn bluetooth_indicator(bluetooth: Bluetooth) -> Indicator {
    Indicator::new(
        MarkKey::Bluetooth,
        match bluetooth {
            Bluetooth::Off => icons::BLUETOOTH_OFF,
            Bluetooth::On => icons::BLUETOOTH,
            Bluetooth::Connected => icons::BLUETOOTH_CONNECTED,
        },
    )
}

/// The wired network and Wi-Fi, each while connected, or the crossed out globe without either.
fn network_indicators(network: Network) -> Vec<Indicator> {
    let Some(Uplink { medium, access }) = network.connection else {
        return vec![Indicator::new(MarkKey::Wireless, icons::NETWORK_NONE)];
    };
    let mut indicators = Vec::new();
    for shown in [Medium::Wired, Medium::Wifi] {
        let (plain, alert, question) = match (shown, network.signal) {
            (Medium::Wired, _) => (
                icons::ETHERNET,
                icons::ETHERNET_ALERT,
                icons::ETHERNET_QUESTION,
            ),
            // While connecting, the signal isn't known yet.
            (Medium::Wifi, Some(Signal::Weak) | None) => {
                (icons::WIFI_1, icons::WIFI_1_ALERT, icons::WIFI_1_QUESTION)
            }
            (Medium::Wifi, Some(Signal::Fair)) => {
                (icons::WIFI_2, icons::WIFI_2_ALERT, icons::WIFI_2_QUESTION)
            }
            (Medium::Wifi, Some(Signal::Good)) => {
                (icons::WIFI_3, icons::WIFI_3_ALERT, icons::WIFI_3_QUESTION)
            }
        };
        let key = match shown {
            Medium::Wired => MarkKey::Wired,
            Medium::Wifi => MarkKey::Wireless,
        };
        if shown == medium {
            let icon = match access {
                Access::Checking | Access::Online => plain,
                Access::Offline => alert,
                Access::Portal => question,
            };
            indicators.push(Indicator {
                blinks: access == Access::Checking,
                ..Indicator::new(key, icon)
            });
        } else if network.idle == Some(shown) {
            indicators.push(Indicator {
                unused: true,
                ..Indicator::new(key, plain)
            });
        }
    }
    indicators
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

/// A section's marks side by side.
#[derive(Default)]
pub(crate) struct Arrangement {
    /// The width of the section's slot, or zero when it shows nothing.
    pub(crate) width: u32,
    pub(crate) marks: Vec<ArrangedMark>,
}

/// One mark's place in its section.
#[derive(Clone, Copy)]
pub(crate) struct ArrangedMark {
    pub(crate) key: MarkKey,
    pub(crate) mark: Mark,
    /// How far the mark begins from the slot's inline-start edge.
    pub(crate) start: f32,
    pub(crate) width: f32,
}

/// The digit that takes the most room in `size` text.
fn widest_digit(text: &mut TextSystem, size: f32) -> char {
    let mut width = |digit: char| text.measure(&digit.to_string(), size, FontWeight::MEDIUM);
    ('0'..='9')
        .map(|digit| (digit, width(digit)))
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or('0', |(digit, _)| digit)
}

/// The room for a battery at `value` percent: the same for all values with as many digits.
fn percentage_width(strings: &Strings, value: u8, size: f32, text: &mut TextSystem) -> f32 {
    let widest = match value {
        // The only value with three digits takes just what it needs.
        100.. => value.to_string(),
        10..100 => widest_digit(text, size).to_string().repeat(2),
        0..10 => widest_digit(text, size).to_string(),
    };
    let label = Strings::fill(&strings.percent, &[("value", &widest)]);
    text.measure(&label, size, FontWeight::MEDIUM)
}

/// Lines up what `section` shows at `density`. The widths depend on which marks there are and how
/// many digits the battery's charge has, not on anything else they read.
pub(crate) fn arrange(
    theme: &Theme,
    strings: &Strings,
    status: &Status,
    section: Section,
    density: BarDensity,
    text: &mut TextSystem,
) -> Arrangement {
    let metrics = Metrics::of(density);
    let mut marks = Vec::new();
    let mut end = metrics.padding;
    let mut push = |key, mark, width| {
        // Every mark but the first has a gap before it.
        let start = if marks.is_empty() {
            end
        } else {
            end + metrics.gap
        };
        end = start + width;
        marks.push(ArrangedMark {
            key,
            mark,
            start,
            width,
        });
    };
    for indicator in status.indicators(section) {
        push(indicator.key, Mark::Icon(indicator), metrics.icon);
    }
    if let Some(battery) = status.battery_in(section) {
        let label = percentage_width(strings, battery.percent, (metrics.text)(theme), text);
        let width = metrics.mark.0 + metrics.spacing + label;
        push(MarkKey::Battery, Mark::Battery(battery), width);
    }
    if marks.is_empty() {
        return Arrangement::default();
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the area is a few dozen pixels wide"
    )]
    let width = (end + metrics.padding).ceil() as u32;
    Arrangement { width, marks }
}

/// The middle of `device`'s icon in the sound section at `slot`, or of the slot when it doesn't
/// show the device.
pub(crate) fn icon_centre(
    status: &Status,
    device: Device,
    density: BarDensity,
    slot: thornyui::Rect,
    rtl: bool,
) -> u32 {
    let Some(index) = status
        .sound_devices()
        .iter()
        .position(|(shown, _)| *shown == device)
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

/// The device whose icon is at `x` in the sound section at `slot`. Each icon's area reaches half way
/// to its neighbour and to the slot's edge.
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
    let devices = status.sound_devices();
    let mut end = metrics.padding - metrics.gap / 2.0;
    for (device, _) in &devices {
        end += metrics.icon + metrics.gap;
        if from_start < end {
            return Some(*device);
        }
    }
    devices.last().map(|(device, _)| *device)
}

/// Where and how a mark is drawn.
#[derive(Clone, Copy)]
pub(crate) struct MarkPose {
    /// The mark's left edge and width.
    pub(crate) x: f32,
    pub(crate) width: f32,
    pub(crate) centre_y: f32,
    /// How much of its size a press leaves each symbol, about its own centre.
    pub(crate) press_scale: f32,
    pub(crate) opacity: f32,
    /// Blinking icons go without their dots while this hides them.
    pub(crate) blink: Option<Blink>,
}

/// Draws `mark`: an icon, or a white battery filled to its charge and badged with its state,
/// followed by its percentage.
pub(crate) fn paint_mark(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    strings: &Strings,
    mark: Mark,
    density: BarDensity,
    pose: MarkPose,
) {
    let metrics = Metrics::of(density);
    let size = (metrics.text)(theme);
    let scale = scene.scale();
    let label_y = pose.centre_y - size * LINE_HEIGHT / 2.0;
    let (digit_top, digit_bottom) = digit_bounds(text, size, scale);
    // All marks share the digits' visual vertical centre.
    let visual_centre_px = (label_y * scale).round() + f32::midpoint(digit_top, digit_bottom);
    let color = |opacity: f32| Rgba {
        alpha: opacity * pose.opacity,
        ..WHITE
    };
    let battery = match mark {
        Mark::Battery(battery) => battery,
        Mark::Icon(indicator) => {
            let icon_pixels = crate::ui::stroke::physical_side(metrics.icon, scale);
            let shape = if indicator.blinks && pose.blink.is_some_and(|blink| blink.hidden) {
                crate::ui::symbol::icon_without_dots(indicator.icon, icon_pixels)
            } else {
                crate::ui::symbol::icon(indicator.icon, icon_pixels)
            };
            if let Some(shape) = shape {
                let shape = squished(&shape, pose.press_scale);
                let opacity = if indicator.unused {
                    UNUSED_OPACITY
                } else {
                    1.0
                };
                crate::ui::stroke::draw(
                    scene,
                    &shape,
                    pose.x + pose.width / 2.0,
                    visual_centre_px / scale,
                    color(opacity),
                );
            }
            return;
        }
    };
    let rtl = theme.is_rtl();
    let label = text.shape(
        &percent(strings, battery.percent.into()),
        size,
        FontWeight::MEDIUM,
        scale,
    );
    // Where a part `width` wide goes, `before` from the mark's inline-start edge.
    let place = |before: f32, width: f32| {
        if rtl {
            pose.x + pose.width - before - width
        } else {
            pose.x + before
        }
    };
    let mark_x = place(0.0, metrics.mark.0);
    let label_x = place(metrics.mark.0 + metrics.spacing, label.width());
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
            &squished(&mask, pose.press_scale),
            color(1.0),
        );
    }
    scene.text(&label, label_x, label_y, color(1.0));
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
            status(Profile::PowerSaver)
                .describe(Section::System, &strings)
                .as_deref(),
            Some("Charging, 42% · Power saver")
        );
        assert_eq!(
            status(Profile::Performance)
                .describe(Section::System, &strings)
                .as_deref(),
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
            .describe(Section::System, &strings)
        };
        assert_eq!(
            describe(Charge::Discharging).as_deref(),
            Some("42% remaining")
        );
        assert_eq!(describe(Charge::Charging).as_deref(), Some("Charging, 42%"));
        assert_eq!(describe(Charge::Idle).as_deref(), Some("Plugged in, 42%"));
        assert_eq!(describe(Charge::Full).as_deref(), Some("Fully charged"));
        for section in [Section::Sound, Section::System] {
            assert_eq!(Status::default().describe(section, &strings), None);
        }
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
    fn an_applications_moving_slider_ignores_readings_from_before_it_moved() {
        let reading = |levels: &[(u16, bool)], serial| {
            let streams = (1..)
                .zip(levels)
                .map(|(index, &(percent, muted))| AppStream {
                    index,
                    level: Level { percent, muted },
                    origin: audio::Origin::default(),
                });
            StatusEvent::Streams(StreamsEvent {
                device: Device::Sink,
                streams: streams.collect(),
                serial,
            })
        };
        let mut status = Status::default();
        let levels = |status: &Status| -> Vec<(u16, bool)> {
            let streams = status.streams(Device::Sink).iter();
            streams
                .map(|stream| (stream.level.percent, stream.level.muted))
                .collect()
        };
        assert!(status.apply(reading(&[(40, true), (50, true)], 0)));
        status.expect_app_volume(Device::Sink, &[1], 130, 2);
        assert_eq!(levels(&status), [(130, false), (50, true)], "it unmutes");
        assert!(!status.apply(reading(&[(90, false), (50, true)], 1)));
        assert!(!status.apply(reading(&[(130, false), (50, true)], 2)));
        status.expect_app_muted(Device::Sink, &[1, 2], true, 3);
        assert_eq!(levels(&status), [(130, true), (50, true)]);
        assert!(status.apply(reading(&[], 3)), "both ended");
        assert_eq!(status.streams(Device::Source), []);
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
        status.microphone = None;
        assert_eq!(at(&status, false, 1001.0), Some(Device::Sink));
        status.volume = None;
        assert_eq!(at(&status, false, 1001.0), None);
    }

    #[test]
    fn each_section_holds_and_names_its_own_indicators() {
        let strings = strings();
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let mut widths = |status: &Status| {
            [Section::Sound, Section::System].map(|section| {
                arrange(
                    &theme,
                    &strings,
                    status,
                    section,
                    BarDensity::Regular,
                    &mut text,
                )
                .width
            })
        };
        let mut status = Status::default();
        assert_eq!(widths(&status), [0, 0]);
        status.volume = Some(level(40));
        assert_eq!(widths(&status), [16 + 16, 0]);
        status.microphone = Some(Level {
            percent: 70,
            muted: true,
        });
        let sound = 16 + 16 + 8 + 16;
        assert_eq!(widths(&status), [sound, 0]);
        status.network = Some(network(None, None));
        assert_eq!(widths(&status), [sound, 16 + 16]);
        status.battery = Some(Battery {
            percent: 85,
            charge: Charge::Charging,
            profile: Profile::Balanced,
        });
        let [unchanged, system] = widths(&status);
        assert_eq!(unchanged, sound);
        assert!(system > 16 + 16 + 8 + 18, "{system}");
        assert_eq!(
            status.describe(Section::Sound, &strings).as_deref(),
            Some("Microphone muted · Volume 40%")
        );
        assert_eq!(
            status.describe(Section::System, &strings).as_deref(),
            Some("No network connection · Charging, 85%")
        );
    }

    #[test]
    fn only_the_number_of_digits_changes_a_width() {
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        for language in ["en", "cs", "ar"] {
            let strings = Locale::resolve(language).strings;
            for density in [BarDensity::Regular, BarDensity::Compact] {
                let mut widths = |percent: u8, signal| {
                    let status = Status {
                        battery: Some(Battery {
                            percent,
                            charge: Charge::Discharging,
                            profile: Profile::Balanced,
                        }),
                        network: Some(network(Some((Medium::Wifi, Access::Online)), Some(signal))),
                        volume: Some(level(percent.into())),
                        ..Status::default()
                    };
                    [Section::Sound, Section::System].map(|section| {
                        arrange(&theme, &strings, &status, section, density, &mut text).width
                    })
                };
                let half = widths(50, Signal::Good);
                for percent in 10..100 {
                    assert_eq!(widths(percent, Signal::Weak), half, "{language} {percent}%");
                }
                assert!(widths(9, Signal::Good)[1] < half[1]);
                assert!(widths(100, Signal::Good)[1] > half[1]);
            }
        }
    }

    #[test]
    fn the_globe_takes_the_place_of_wifi() {
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let mut keys = |network| {
            let status = Status {
                network: Some(network),
                ..Status::default()
            };
            arrange(
                &theme,
                &strings(),
                &status,
                Section::System,
                BarDensity::Regular,
                &mut text,
            )
            .marks
            .iter()
            .map(|mark| mark.key)
            .collect::<Vec<_>>()
        };
        assert_eq!(keys(network(None, None)), [MarkKey::Wireless]);
        let wifi = network(Some((Medium::Wifi, Access::Online)), Some(Signal::Good));
        assert_eq!(keys(wifi), [MarkKey::Wireless]);
        let both = Network {
            idle: Some(Medium::Wifi),
            ..network(Some((Medium::Wired, Access::Online)), Some(Signal::Good))
        };
        assert_eq!(keys(both), [MarkKey::Wired, MarkKey::Wireless]);
    }

    fn network(connection: Option<(Medium, Access)>, signal: Option<Signal>) -> Network {
        Network {
            connection: connection.map(|(medium, access)| Uplink { medium, access }),
            idle: None,
            signal,
            hotspot: None,
        }
    }

    /// The names of the system section's icons, with whether they are greyed out and whether they blink.
    fn shown(status: &Status) -> Vec<(&'static str, bool, bool)> {
        status
            .indicators(Section::System)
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
    fn wifi_follows_the_signal_and_access_and_hides_the_wired_icon() {
        for (signal, bars) in [(Signal::Weak, 1), (Signal::Fair, 2), (Signal::Good, 3)] {
            for (access, sign, blinks) in [
                (Access::Checking, "", true),
                (Access::Online, "", false),
                (Access::Offline, "-alert", false),
                (Access::Portal, "-question", false),
            ] {
                let status = Status {
                    network: Some(network(Some((Medium::Wifi, access)), Some(signal))),
                    ..Status::default()
                };
                let icon = format!("wifi-{bars}{sign}");
                assert_eq!(shown(&status), [(icon.as_str(), false, blinks)]);
            }
        }
    }

    #[test]
    fn a_second_connection_is_grey_without_a_sign_and_never_blinks() {
        for access in [Access::Checking, Access::Offline, Access::Portal] {
            let both = |medium, idle| {
                let status = Status {
                    network: Some(Network {
                        idle: Some(idle),
                        ..network(Some((medium, access)), Some(Signal::Fair))
                    }),
                    ..Status::default()
                };
                shown(&status)
            };
            let wired = both(Medium::Wired, Medium::Wifi);
            assert_eq!((wired.len(), wired[1]), (2, ("wifi-2", true, false)));
            let wifi = both(Medium::Wifi, Medium::Wired);
            assert_eq!((wifi.len(), wifi[0]), (2, ("ethernet", true, false)));
        }
    }

    #[test]
    fn hotspot_and_bluetooth_come_first_and_only_when_there_is_something_to_show() {
        let mut status = Status::default();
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
                ]
            );
        }
        status.apply(StatusEvent::Network(None));
        status.apply(StatusEvent::Bluetooth(None));
        assert_eq!(shown(&status), []);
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
    fn descriptions_name_the_connection_in_use() {
        let strings = strings();
        let describe = |status: &Status| {
            status
                .describe(Section::System, &strings)
                .expect("a description")
        };
        let mut status = Status {
            network: Some(network(None, None)),
            ..Status::default()
        };
        assert_eq!(describe(&status), "No network connection");
        for (access, text) in [
            (Access::Checking, "Wi-Fi: checking internet access"),
            (Access::Online, "Wi-Fi connected"),
            (Access::Offline, "Wi-Fi: no internet access"),
            (Access::Portal, "Wi-Fi: sign-in required"),
        ] {
            status.network = Some(network(Some((Medium::Wifi, access)), Some(Signal::Good)));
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
