//! The status area between the notification area and the clock: system indicators, starting
//! with the battery.
//!
//! [`Status`] holds what the indicators show. Worker threads report changes as
//! [`StatusEvent`]s; [`power`] follows `UPower`'s display device. The taskbar gives the area one
//! slot, [`measure_width`] wide, and draws it with [`paint`]. It hides when no indicator has
//! anything to show, as on a desktop without a battery. The slot highlights and takes the
//! pointer as one control, so quick settings can open from it later.
pub(crate) mod power;

use crate::{layout::BarDensity, locale::Strings};
use thornyui::{
    Bounds, Corners, FontWeight, Quad, Rgba, Scene, TextSystem, Theme,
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
}

/// What the status area shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) battery: Option<Battery>,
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
        }
    }

    /// The tooltip, which also serves as the accessible value: "Charging, 85%".
    pub(crate) fn describe(&self, strings: &Strings) -> Option<String> {
        let battery = self.battery?;
        let percent = percent(strings, battery.percent);
        let template = match battery.charge {
            Charge::Charging => &strings.battery_charging,
            Charge::Discharging => &strings.battery_discharging,
            Charge::Full => return Some(strings.battery_full.clone()),
            Charge::Idle => &strings.battery_plugged,
        };
        Some(Strings::fill(template, &[("percent", &percent)]))
    }
}

/// `value` as a percentage in the shell's language: "85%" or "85 %".
pub(crate) fn percent(strings: &Strings, value: u8) -> String {
    Strings::fill(&strings.percent, &[("value", &value.to_string())])
}

/// Sizes of the battery mark at one taskbar density, in logical pixels.
struct Metrics {
    /// The body's outer width and height.
    body: (f32, f32),
    stroke: f32,
    radius: f32,
    /// The terminal's width and height.
    terminal: (f32, f32),
    /// Space between the outline and the charge level.
    inset: f32,
    /// Space between the mark and the percentage.
    spacing: f32,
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
                stroke: 1.0,
                radius: 2.5,
                terminal: (2.0, 4.0),
                inset: 1.0,
                spacing: 6.0,
                padding: 8.0,
                text: |theme| theme.text(TEXT_CONTROL),
            },
            BarDensity::Compact => Self {
                body: (16.0, 8.0),
                stroke: 1.0,
                radius: 2.0,
                terminal: (2.0, 4.0),
                inset: 1.0,
                spacing: 4.0,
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

/// The width the status area needs at `density`, or zero when it shows nothing.
pub(crate) fn measure_width(
    theme: &Theme,
    strings: &Strings,
    status: &Status,
    density: BarDensity,
    text: &mut TextSystem,
) -> u32 {
    let Some(battery) = status.battery else {
        return 0;
    };
    let metrics = Metrics::of(density);
    let label = text.measure(
        &percent(strings, battery.percent),
        (metrics.text)(theme),
        FontWeight::MEDIUM,
    );
    let width = metrics.padding * 2.0 + metrics.mark_width() + metrics.spacing + label;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the area is a few dozen pixels wide"
    )]
    let width = width.ceil() as u32;
    width
}

/// Draws the indicators centred in `bounds`: a white battery filled to its charge, then its
/// percentage.
pub(crate) fn paint(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    strings: &Strings,
    status: &Status,
    density: BarDensity,
    bounds: Bounds,
) {
    let Some(battery) = status.battery else {
        return;
    };
    let metrics = Metrics::of(density);
    let size = (metrics.text)(theme);
    let label = text.shape(
        &percent(strings, battery.percent),
        size,
        FontWeight::MEDIUM,
        scene.scale(),
    );
    let content = metrics.mark_width() + metrics.spacing + label.width();
    let rtl = theme.is_rtl();
    let left = bounds.x + (bounds.width - content) / 2.0;
    let (mark_x, label_x) = if rtl {
        (left + label.width() + metrics.spacing, left)
    } else {
        (left, left + metrics.mark_width() + metrics.spacing)
    };
    let centre = bounds.y + bounds.height / 2.0;
    // The mark's straight edges sit on whole physical pixels, so its outline stays sharp.
    let scale = scene.scale();
    let snap = |value: f32| (value * scale).round() / scale;
    let mark_top = snap(centre - metrics.body.1 / 2.0);
    paint_battery(
        scene,
        &metrics,
        battery,
        snap(mark_x),
        mark_top + metrics.body.1 / 2.0,
        rtl,
        WHITE,
    );
    scene.text(&label, label_x, centre - size * LINE_HEIGHT / 2.0, WHITE);
}

const WHITE: Rgba = Rgba {
    red: 1.0,
    green: 1.0,
    blue: 1.0,
    alpha: 1.0,
};

/// The battery mark with its left edge at `x` and its middle at `centre`; right to left, the
/// terminal points left and the level fills from the right.
fn paint_battery(
    scene: &mut Scene,
    metrics: &Metrics,
    battery: Battery,
    x: f32,
    centre: f32,
    rtl: bool,
    color: Rgba,
) {
    let (width, height) = metrics.body;
    let body_x = if rtl { x + metrics.terminal.0 } else { x };
    let top = centre - height / 2.0;
    scene.quad(
        Quad::filled(Bounds::new(body_x, top, width, height), Rgba::TRANSPARENT)
            .border(metrics.stroke, color)
            .rounded(metrics.radius),
    );
    let (terminal_width, terminal_height) = metrics.terminal;
    let terminal_x = if rtl { x } else { body_x + width };
    let outer = metrics.terminal.0 / 2.0;
    let corners = if rtl {
        Corners {
            top_left: outer,
            top_right: 0.0,
            bottom_right: 0.0,
            bottom_left: outer,
        }
    } else {
        Corners {
            top_left: 0.0,
            top_right: outer,
            bottom_right: outer,
            bottom_left: 0.0,
        }
    };
    scene.quad(
        Quad::filled(
            Bounds::new(
                terminal_x,
                centre - terminal_height / 2.0,
                terminal_width,
                terminal_height,
            ),
            color,
        )
        .corners(corners),
    );
    let inner = metrics.stroke + metrics.inset;
    let level_width = (width - inner * 2.0) * f32::from(battery.percent.min(100)) / 100.0;
    if level_width > 0.0 {
        let level_x = if rtl {
            body_x + width - inner - level_width
        } else {
            body_x + inner
        };
        scene.quad(
            Quad::filled(
                Bounds::new(level_x, top + inner, level_width, height - inner * 2.0),
                color,
            )
            .rounded((metrics.radius - inner).max(0.5)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
