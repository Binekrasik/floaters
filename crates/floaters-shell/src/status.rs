//! The status area between the notification area and the clock: the microphone, the volume and
//! the battery.
//!
//! [`Status`] holds what the indicators show. Worker threads report changes as
//! [`StatusEvent`]s; [`power`] follows `UPower`'s display device and [`audio`] the default sound
//! devices. The taskbar gives the area one slot, [`measure_width`] wide, and draws it with
//! [`paint`]. It hides when no indicator has anything to show. The slot highlights and takes the
//! pointer as one control.
pub(crate) mod audio;
pub(crate) mod power;

use crate::{icons, layout::BarDensity, locale::Strings};
use audio::{AudioEvent, Device, Level};
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use thornyui::{
    Bounds, FontWeight, Icon, Image, Quad, Rgba, Scene, TextSystem, Theme,
    theme::{LINE_HEIGHT, TEXT_CAPTION, TEXT_CONTROL},
};

/// What the battery reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Battery {
    /// Charge from 0 to 100.
    pub(crate) percent: u8,
    pub(crate) charge: Charge,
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
}

/// What the status area shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) battery: Option<Battery>,
    /// The output's volume, or `None` without an output.
    pub(crate) volume: Option<Level>,
    /// The microphone's volume, or `None` without a microphone.
    pub(crate) microphone: Option<Level>,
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
        }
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
        let parts: Vec<String> = [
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
            Charge::Full => return Some(strings.battery_full.clone()),
            Charge::Idle => &strings.battery_plugged,
        };
        Some(Strings::fill(template, &[("percent", &percent)]))
    }

    /// The sound devices' icons in reading order.
    fn icons(&self) -> impl Iterator<Item = Icon> {
        self.microphone
            .map(microphone_icon)
            .into_iter()
            .chain(self.volume.map(volume_icon))
    }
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
    /// The body's outer width and height.
    body: (f32, f32),
    radius: f32,
    /// The terminal's width and height.
    terminal: (f32, f32),
    /// Space between the outline and the charge level.
    inset: f32,
    /// Space between the mark and the percentage.
    spacing: f32,
    /// Side of the microphone and volume icons.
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
        match density {
            BarDensity::Regular => Self {
                body: (20.0, 10.0),
                radius: 4.0,
                terminal: (2.0, 4.0),
                inset: 1.0,
                spacing: 6.0,
                icon: 16.0,
                gap: 8.0,
                padding: 8.0,
                text: |theme| theme.text(TEXT_CONTROL),
            },
            BarDensity::Compact => Self {
                body: (16.0, 9.0),
                radius: 3.5,
                terminal: (2.0, 4.0),
                inset: 1.0,
                spacing: 4.0,
                icon: 16.0,
                gap: 6.0,
                padding: 6.0,
                text: |theme| {
                    let fits = (density_height(BarDensity::Compact) - 2.0) / LINE_HEIGHT;
                    theme.text(TEXT_CAPTION).min(fits).max(8.0)
                },
            },
        }
    }

    /// The mark's whole width, terminal included.
    fn mark_width(&self) -> f32 {
        self.body.0 + self.terminal.0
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
    crate::stroke::width((Metrics::of(density).text)(theme), scale)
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
        metrics.mark_width() + metrics.spacing + label
    });
    let widths = status.icons().map(|_| metrics.icon).chain(battery);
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
    let (shown, microphone_first) = match device {
        Device::Sink => (status.volume, status.microphone.is_some()),
        Device::Source => (status.microphone, false),
    };
    if shown.is_none() {
        return slot.x + slot.width / 2;
    }
    let metrics = Metrics::of(density);
    let before = if microphone_first {
        metrics.icon + metrics.gap
    } else {
        0.0
    };
    let offset = crate::layout::whole_pixels(metrics.padding + before + metrics.icon / 2.0);
    if rtl {
        slot.right().saturating_sub(offset)
    } else {
        slot.x + offset
    }
}

/// The device whose icon is at `x` in the status area at `slot`. Each icon's area reaches half way
/// to its neighbours and to the slot's edges, and the battery belongs to neither.
pub(crate) fn device_at(
    status: &Status,
    density: BarDensity,
    slot: thornyui::Rect,
    rtl: bool,
    x: f32,
) -> Option<Device> {
    use thornyui::geometry::coordinate;
    let metrics = Metrics::of(density);
    let from_start = if rtl {
        coordinate(slot.right()) - x
    } else {
        x - coordinate(slot.x)
    };
    let devices: Vec<Device> = [
        status.microphone.map(|_| Device::Source),
        status.volume.map(|_| Device::Sink),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut end = metrics.padding - metrics.gap / 2.0;
    for &device in &devices {
        end += metrics.icon + metrics.gap;
        if from_start < end {
            return Some(device);
        }
    }
    devices.last().copied().filter(|_| status.battery.is_none())
}

/// Draws the indicators centred in `bounds`: the microphone, the volume, then a white battery
/// filled to its charge and its percentage.
pub(crate) fn paint(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    strings: &Strings,
    status: &Status,
    density: BarDensity,
    bounds: Bounds,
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
    let icons: Vec<Icon> = status.icons().collect();
    let battery_width = battery
        .as_ref()
        .map(|(_, label)| metrics.mark_width() + metrics.spacing + label.width());
    let Some(content) = icons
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
    // Strokes are as heavy as the percentage's stems and cover whole physical pixels.
    let scale = scene.scale();
    let stroke = crate::stroke::width(size, scale);
    let icon_pixels = crate::stroke::physical_side(metrics.icon, scale);
    let mut before = 0.0;
    for icon in icons {
        if let Some(mask) = crate::stroke::icon(icon, icon_pixels, stroke) {
            let middle = place(before, metrics.icon) + metrics.icon / 2.0;
            crate::stroke::draw(scene, &mask, middle, centre, WHITE);
        }
        before += metrics.icon + metrics.gap;
    }
    let Some((battery, label)) = battery else {
        return;
    };
    let mark_x = place(before, metrics.mark_width());
    let label_x = place(
        before + metrics.mark_width() + metrics.spacing,
        label.width(),
    );
    let label_y = centre - size * LINE_HEIGHT / 2.0;
    // The mark ends where the digits' ink does, in physical pixels.
    let bottom = (label_y * scale).round() + digit_bottom(text, size, scale);
    paint_battery(scene, &metrics, battery, mark_x, bottom, rtl, stroke, WHITE);
    scene.text(&label, label_x, label_y, WHITE);
}

const WHITE: Rgba = Rgba {
    red: 1.0,
    green: 1.0,
    blue: 1.0,
    alpha: 1.0,
};

/// The battery mark with its left edge near `x` and its bottom edge on physical row `bottom`, outlined `stroke`
/// physical pixels wide; right to left, the terminal points left and the level fills from the
/// right. Every edge sits on a whole physical pixel.
#[expect(
    clippy::too_many_arguments,
    reason = "the paint context, the state and where it goes"
)]
fn paint_battery(
    scene: &mut Scene,
    metrics: &Metrics,
    battery: Battery,
    x: f32,
    bottom: f32,
    rtl: bool,
    stroke: u32,
    color: Rgba,
) {
    let scale = scene.scale();
    // Lengths in whole physical pixels, back in logical ones.
    let pixels = |logical: f32| (logical * scale).round().max(1.0);
    let logical = |physical: f32| physical / scale;
    let (width, height) = (pixels(metrics.body.0), pixels(metrics.body.1));
    // The terminal's height shares the body's parity, so both centre on the same pixel edge.
    let mut terminal_height = pixels(metrics.terminal.1);
    if (height - terminal_height) % 2.0 != 0.0 {
        terminal_height += 1.0;
    }
    // A third as wide as it is tall.
    let terminal_width = (terminal_height / 3.0).round().max(2.0);
    let left = (x * scale).round();
    let top = bottom - height;
    let body_x = if rtl { left + terminal_width } else { left };
    scene.quad(
        Quad::filled(
            Bounds::new(
                logical(body_x),
                logical(top),
                logical(width),
                logical(height),
            ),
            Rgba::TRANSPARENT,
        )
        .border(logical(thornyui::geometry::coordinate(stroke)), color)
        .rounded(metrics.radius),
    );
    let terminal_x = if rtl { left } else { body_x + width };
    let cap = cap_mask(terminal_width, terminal_height, rtl);
    scene.mask(
        Bounds::new(
            logical(terminal_x),
            logical(top + (height - terminal_height) / 2.0),
            logical(terminal_width),
            logical(terminal_height),
        ),
        &cap,
        color,
    );
    let inner = thornyui::geometry::coordinate(stroke) + pixels(metrics.inset);
    let full = width - inner * 2.0;
    let level_width = (full * f32::from(battery.percent.min(100)) / 100.0).round();
    if level_width > 0.0 && height > inner * 2.0 {
        let level_x = if rtl {
            body_x + width - inner - level_width
        } else {
            body_x + inner
        };
        scene.quad(
            Quad::filled(
                Bounds::new(
                    logical(level_x),
                    logical(top + inner),
                    logical(level_width),
                    logical(height - inner * 2.0),
                ),
                color,
            )
            .rounded((metrics.radius - logical(inner)).max(0.5)),
        );
    }
}

/// How far below the origin of `size` text at `scale` its digits' ink ends, in physical pixels:
/// below the last row a digit mostly covers. Rendered once per size and scale, because glyphs
/// sit on the baseline to a fraction of a pixel and the font metrics alone miss that by a row.
fn digit_bottom(text: &mut TextSystem, size: f32, scale: f32) -> f32 {
    use thornyui::geometry::coordinate;
    let key = (size.to_bits(), scale.to_bits());
    if let Some(bottom) = DIGIT_BOTTOMS.with(|cache| cache.borrow().get(&key).copied()) {
        return bottom;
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
    let bottom = thornyui::software::render(&scene, width, height, Rgba::TRANSPARENT)
        .and_then(|image| {
            (0..height).rev().find(|&y| {
                (0..width).any(|x| image.pixel(x, y).is_some_and(|pixel| pixel[3] >= 128))
            })
        })
        .map_or((size * scale).round(), |row| coordinate(row) + 1.0);
    DIGIT_BOTTOMS.with(|cache| cache.borrow_mut().insert(key, bottom));
    bottom
}

thread_local! {
    /// [`digit_bottom`] by text size and scale.
    static DIGIT_BOTTOMS: RefCell<HashMap<(u32, u32), f32>> = RefCell::new(HashMap::new());
    /// Battery cap masks by width, height and direction.
    static CAPS: RefCell<HashMap<(u32, u32, bool), Arc<Image>>> = RefCell::new(HashMap::new());
}

/// The battery's cap, `width` by `height` physical pixels: half an ellipse whose flat side meets
/// the body, on the left, or on the right when `rtl`.
fn cap_mask(width: f32, height: f32, rtl: bool) -> Arc<Image> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the cap is a few whole pixels"
    )]
    let (columns, rows) = (
        width.clamp(1.0, 64.0) as u32,
        height.clamp(1.0, 64.0) as u32,
    );
    CAPS.with(|cache| {
        Arc::clone(
            cache
                .borrow_mut()
                .entry((columns, rows, rtl))
                .or_insert_with(|| Arc::new(half_ellipse(columns, rows, rtl))),
        )
    })
}

fn half_ellipse(columns: u32, rows: u32, rtl: bool) -> Image {
    use thornyui::geometry::coordinate;
    // Coverage from an 8 by 8 grid of samples per pixel.
    const SAMPLES: u16 = 8;
    let (radius_x, radius_y) = (coordinate(columns), coordinate(rows) / 2.0);
    let mut pixels = Vec::with_capacity(usize::try_from(columns * rows * 4).unwrap_or(0));
    for row in 0..rows {
        for column in 0..columns {
            let from_flat = if rtl { columns - 1 - column } else { column };
            let mut inside = 0_u16;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let x = coordinate(from_flat) + (f32::from(sx) + 0.5) / f32::from(SAMPLES);
                    let y = coordinate(row) + (f32::from(sy) + 0.5) / f32::from(SAMPLES) - radius_y;
                    if (x / radius_x).powi(2) + (y / radius_y).powi(2) <= 1.0 {
                        inside += 1;
                    }
                }
            }
            let alpha = u8::try_from(inside * 255 / (SAMPLES * SAMPLES)).unwrap_or(u8::MAX);
            pixels.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    Image::from_rgba(columns, rows, pixels).expect("pixels match the size")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_battery_cap_is_a_half_ellipse_flat_against_the_body() {
        let alpha = |image: &Image, x: u32, y: u32| image.pixel(x, y).expect("in the cap")[3];
        let cap = half_ellipse(2, 6, false);
        // Full along the flat side's middle, fading toward the rounded end's corners.
        assert_eq!((alpha(&cap, 0, 2), alpha(&cap, 0, 3)), (255, 255));
        assert!(alpha(&cap, 1, 0) < alpha(&cap, 0, 0));
        assert!(alpha(&cap, 0, 0) < 255 && alpha(&cap, 1, 0) < 64);
        // Right to left, it is the mirror image.
        let mirrored = half_ellipse(2, 6, true);
        for y in 0..6 {
            assert_eq!(alpha(&cap, 0, y), alpha(&mirrored, 1, y));
        }
    }
    use crate::locale::Locale;

    fn strings() -> std::sync::Arc<Strings> {
        Locale::resolve("en").strings
    }

    #[test]
    fn events_report_changes_once() {
        let mut status = Status::default();
        let battery = Battery {
            percent: 85,
            charge: Charge::Discharging,
        };
        assert!(status.apply(StatusEvent::Battery(Some(battery))));
        assert!(!status.apply(StatusEvent::Battery(Some(battery))));
        assert!(status.apply(StatusEvent::Battery(None)));
        assert_eq!(status, Status::default());
    }

    #[test]
    fn descriptions_name_the_charge() {
        let strings = strings();
        let describe = |charge| {
            Status {
                battery: Some(Battery {
                    percent: 42,
                    charge,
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
        });
        assert!(width(&status) > 16 + 16 + 8 + 16 + 8 + 22);
        assert_eq!(
            status.describe(&strings).as_deref(),
            Some("Microphone muted · Volume 40% · Charging, 85%")
        );
    }
}
