//! The taskbar's clock: how much room its labels need, and drawing them.
use super::anim::Placement;
use crate::{
    model::{
        clock,
        clock::{Format, Labels},
    },
    ui::{digits::widest_digit, layout, layout::BarDensity},
};
use std::collections::BTreeSet;
use thornyui::{
    Bounds, FontWeight, Rgba, Scene, TextSystem, Theme,
    geometry::coordinate,
    theme::{LINE_HEIGHT, TEXT_CAPTION, TEXT_CONTROL},
};

/// Space left free beside the labels, both sides together.
const PADDING: u32 = 16;

/// The text sizes of the labels at one density.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lines {
    /// The date and the time on one line.
    Inline { size: f32 },
    /// The time, with the date below it where that fits.
    Stacked { time: f32, date: Option<f32> },
}

impl Lines {
    fn of(theme: &Theme, density: BarDensity) -> Self {
        match density {
            BarDensity::Compact => {
                let fits = coordinate(density.height().saturating_sub(2)) / LINE_HEIGHT;
                Self::Inline {
                    size: theme.text(TEXT_CAPTION).min(fits).max(8.0),
                }
            }
            BarDensity::Regular => Self::Stacked {
                time: theme.text(TEXT_CONTROL),
                date: theme
                    .clock_fits_two_lines(density.height())
                    .then(|| theme.text(TEXT_CAPTION)),
            },
        }
    }
}

/// The width that fits every label the clock ever shows, so that passing time moves nothing.
/// Measured again only when the labels start to look different.
#[derive(Default)]
pub(crate) struct ClockWidth {
    measured: Option<(Format, Lines, u32)>,
}

impl ClockWidth {
    pub(crate) fn get(
        &mut self,
        theme: &Theme,
        format: Format,
        density: BarDensity,
        text: &mut TextSystem,
    ) -> u32 {
        let lines = Lines::of(theme, density);
        if let Some((measured_format, measured_lines, width)) = self.measured
            && (measured_format, measured_lines) == (format, lines)
        {
            return width;
        }
        let width = measure(format, lines, text);
        self.measured = Some((format, lines, width));
        width
    }
}

fn measure(format: Format, lines: Lines, text: &mut TextSystem) -> u32 {
    let mut labels = |size| Labels::of(format, widest_digit(text, size, FontWeight::MEDIUM));
    let widest = match lines {
        Lines::Inline { size } => {
            let Labels { times, dates } = labels(size);
            let time = widest(&times, size, text).0;
            let date = widest(&dates, size, text).0;
            text.measure(&clock::inline(date, time), size, FontWeight::MEDIUM)
        }
        Lines::Stacked { time, date } => {
            let times = labels(time).times;
            let dates = date.map(|size| (labels(size).dates, size));
            let time_width = widest(&times, time, text).1;
            let date_width = dates.map_or(0.0, |(dates, size)| widest(&dates, size, text).1);
            time_width.max(date_width)
        }
    };
    layout::whole_pixels(widest.ceil()).saturating_add(PADDING)
}

/// The widest of `labels` in `size` text, and its width.
fn widest<'a>(labels: &'a BTreeSet<String>, size: f32, text: &mut TextSystem) -> (&'a str, f32) {
    labels
        .iter()
        .map(|label| {
            let width = text.measure(label, size, FontWeight::MEDIUM);
            (label.as_str(), width)
        })
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .unwrap_or_default()
}

/// Draws the labels of `clock` centred in its `place`.
pub(super) fn paint(
    scene: &mut Scene,
    text: &mut TextSystem,
    theme: &Theme,
    clock: &clock::Display,
    density: BarDensity,
    place: Placement,
) {
    let height = coordinate(density.height());
    let bounds = Bounds::new(place.span.x, 0.0, place.span.width, height);
    let mut line = |label: &str, size: f32, top: f32, color: Rgba| {
        let line = text.shape(label, size, FontWeight::MEDIUM, scene.scale());
        let color = Rgba {
            alpha: color.alpha * place.opacity,
            ..color
        };
        let x = bounds.x + (bounds.width - line.width()) / 2.0;
        scene.push_clip(bounds);
        scene.text(&line, x, top, color);
        scene.pop_clip();
    };
    match Lines::of(theme, density) {
        Lines::Inline { size } => {
            let top = (height - size * LINE_HEIGHT) / 2.0;
            line(&clock.inline, size, top, theme.text_primary);
        }
        Lines::Stacked { time, date } => {
            let time_height = time * LINE_HEIGHT;
            let date_height = date.map_or(0.0, |size| size * LINE_HEIGHT);
            let top = (height - time_height - date_height) / 2.0;
            line(&clock.time, time, top, theme.text_primary);
            if let Some(size) = date {
                line(&clock.date, size, top + time_height, theme.text_secondary);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::preferences::HourCycle;
    use chrono::{TimeZone as _, Utc};

    /// A format whose labels gain and lose digits, and one that spells out weekdays and months.
    const LOCALES: [chrono::Locale; 2] = [chrono::Locale::cs_CZ, chrono::Locale::sq_MK];

    #[test]
    fn every_label_fits_the_width_of_the_clock() {
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let start = Utc
            .with_ymd_and_hms(2026, 1, 1, 0, 11, 44)
            .single()
            .expect("a UTC time");
        for locale in LOCALES {
            for density in [BarDensity::Regular, BarDensity::Compact] {
                let format = Format {
                    cycle: HourCycle::Twelve,
                    seconds: true,
                    locale,
                };
                let width = ClockWidth::default().get(&theme, format, density, &mut text);
                for hours in (0..24 * 366).step_by(17) {
                    let now = start + chrono::Duration::hours(hours);
                    let shown = clock::display(&now, format);
                    let needed = match Lines::of(&theme, density) {
                        Lines::Inline { size } => {
                            text.measure(&shown.inline, size, FontWeight::MEDIUM)
                        }
                        Lines::Stacked { time, date } => {
                            let date = date.expect("both lines fit at the default text size");
                            text.measure(&shown.time, time, FontWeight::MEDIUM)
                                .max(text.measure(&shown.date, date, FontWeight::MEDIUM))
                        }
                    };
                    assert!(needed <= coordinate(width), "{shown:?} in {width}");
                }
            }
        }
    }
}
