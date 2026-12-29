//! The taskbar's clock: how much room its labels need, and drawing them.
use super::anim::Placement;
use crate::{
    model::clock,
    ui::{layout, layout::BarDensity},
};
use thornyui::{
    Bounds, FontWeight, Rgba, Scene, TextSystem, Theme,
    geometry::coordinate,
    theme::{LINE_HEIGHT, TEXT_CAPTION, TEXT_CONTROL},
};

/// Space left free beside the labels, both sides together.
const PADDING: u32 = 16;
/// How far, in logical pixels, the labels can outgrow or undercut the clock's width before it
/// follows them. About a digit: the digits differ in width, so the labels change by a few pixels
/// all the time. At half the padding, longer labels still stay off the clock's edges.
const SLACK: u32 = PADDING / 2;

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

/// The width of the clock, which holds still while its labels change only a little.
#[derive(Default)]
pub(crate) struct ClockWidth {
    held: Option<(Lines, u32)>,
}

impl ClockWidth {
    /// The width for the labels of `clock`.
    pub(crate) fn follow(
        &mut self,
        theme: &Theme,
        clock: &clock::Display,
        density: BarDensity,
        text: &mut TextSystem,
    ) -> u32 {
        let lines = Lines::of(theme, density);
        let needed = measure(clock, lines, text);
        if let Some((held_lines, held)) = self.held
            && held_lines == lines
            && held.abs_diff(needed) <= SLACK
        {
            return held;
        }
        self.held = Some((lines, needed));
        needed
    }
}

/// The width of the labels of `clock` and the space beside them.
fn measure(clock: &clock::Display, lines: Lines, text: &mut TextSystem) -> u32 {
    let mut width = |label: &str, size| text.measure(label, size, FontWeight::MEDIUM);
    let widest = match lines {
        Lines::Inline { size } => width(&clock.inline, size),
        Lines::Stacked { time, date } => {
            let date = date.map_or(0.0, |size| width(&clock.date, size));
            width(&clock.time, time).max(date)
        }
    };
    layout::whole_pixels(widest).saturating_add(PADDING)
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

    fn labels(date: &str, time: &str) -> clock::Display {
        clock::Display {
            time: time.to_owned(),
            date: date.to_owned(),
            inline: format!("{date}, {time}"),
        }
    }

    #[test]
    fn the_width_follows_the_labels_only_when_they_change_a_lot() {
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let mut clock = ClockWidth::default();
        let mut follow =
            |labels: &clock::Display| clock.follow(&theme, labels, BarDensity::Compact, &mut text);
        let evening = follow(&labels("9.12.2026", "20:08"));
        assert_eq!(follow(&labels("9.12.2026", "20:11")), evening);
        assert_eq!(follow(&labels("9.12.2026", "20:08")), evening);
        let seconds = follow(&labels("9.12.2026", "20:08:40"));
        assert!(seconds > evening + SLACK, "{seconds} after {evening}");
        assert_eq!(
            follow(&labels("9.12.2026", "20:08")),
            evening,
            "it shrinks back"
        );
    }

    #[test]
    fn small_changes_never_add_up_beyond_the_slack() {
        let theme = Theme::new(thornyui::ThemeOptions::default());
        let mut text = TextSystem::bundled_only();
        let mut clock = ClockWidth::default();
        let lines = Lines::of(&theme, BarDensity::Compact);
        for minute in 0..24 * 60 {
            let time = format!("{:02}:{:02}", minute / 60, minute % 60);
            let labels = labels("29.12.2026", &time);
            let width = clock.follow(&theme, &labels, BarDensity::Compact, &mut text);
            let needed = measure(&labels, lines, &mut text);
            assert!(
                width.abs_diff(needed) <= SLACK,
                "{width} for {needed} at {time}"
            );
        }
    }
}
