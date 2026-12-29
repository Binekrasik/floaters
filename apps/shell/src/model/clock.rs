//! Formats the taskbar clock and computes its next tick.
//!
//! Formatting is pure over a captured local time, so callers fetch that time on a background
//! thread (reading the system time zone can touch the disk) and format on the UI thread.
use crate::model::preferences::HourCycle;
use chrono::{DateTime, Local, TimeZone, Timelike as _, Utc};
use std::{collections::BTreeSet, time::Duration};

/// How long until the display next changes after `now`, plus a small margin past the boundary.
pub(crate) fn until_next_tick(now: DateTime<Local>, seconds: bool) -> Duration {
    let nanos = u64::from(now.nanosecond());
    let into_second = Duration::from_nanos(nanos);
    let margin = Duration::from_millis(20);
    let until = if seconds {
        Duration::from_secs(1).saturating_sub(into_second)
    } else {
        Duration::from_secs(60 - u64::from(now.second())).saturating_sub(into_second)
    };
    until.max(Duration::from_millis(1)) + margin
}

/// The clock's lines: separate time and date for the regular taskbar, and a combined line for
/// the compact bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Display {
    pub(crate) time: String,
    pub(crate) date: String,
    pub(crate) inline: String,
}

/// Whether `locale`'s `LC_TIME` time format uses a 12-hour clock.
fn uses_twelve_hour(locale: chrono::Locale) -> bool {
    let format = pure_rust_locales::locale_match!(locale => LC_TIME::T_FMT);
    format.contains("%I") || format.contains("%l") || format.contains("%r")
}

/// `locale` where it names AM and PM, otherwise POSIX, so a forced 12-hour clock keeps its marker.
fn meridiem_locale(locale: chrono::Locale) -> chrono::Locale {
    let names = pure_rust_locales::locale_match!(locale => LC_TIME::AM_PM);
    if names.iter().all(|name| name.is_empty()) {
        chrono::Locale::POSIX
    } else {
        locale
    }
}

/// Everything the clock's labels depend on besides the time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Format {
    pub(crate) cycle: HourCycle,
    pub(crate) seconds: bool,
    pub(crate) locale: chrono::Locale,
}

/// The compact taskbar's label.
pub(crate) fn inline(date: &str, time: &str) -> String {
    format!("{date}, {time}")
}

/// Every label a clock shows over time, with `digit` in place of each digit.
pub(crate) struct Labels {
    pub(crate) times: BTreeSet<String>,
    pub(crate) dates: BTreeSet<String>,
}

impl Labels {
    pub(crate) fn of(format: Format, digit: char) -> Self {
        let with_digit =
            |label: String| label.replace(|c: char| c.is_ascii_digit(), &digit.to_string());
        let at = |month, day, hour| {
            let moment = Utc
                .with_ymd_and_hms(2026, month, day, hour, 0, 0)
                .single()
                .expect("days up to the 16th and whole hours exist in UTC");
            display(&moment, format)
        };
        // Any seven days in a row hold every weekday, here with one and with two digits.
        let days = || (1..=7).chain(10..=16);
        Self {
            times: (0..24)
                .map(|hour| with_digit(at(1, 1, hour).time))
                .collect(),
            dates: (1..=12)
                .flat_map(|month| days().map(move |day| (month, day)))
                .map(|(month, day)| with_digit(at(month, day, 0).date))
                .collect(),
        }
    }
}

/// The labels at `now`. The date is the locale's own `d_fmt` representation.
pub(crate) fn display<Zone: TimeZone>(now: &DateTime<Zone>, format: Format) -> Display
where
    Zone::Offset: std::fmt::Display,
{
    let Format {
        cycle,
        seconds,
        locale,
    } = format;
    let twelve = match cycle {
        HourCycle::Locale => uses_twelve_hour(locale),
        HourCycle::Twelve => true,
        HourCycle::TwentyFour => false,
    };
    let time = match (twelve, seconds) {
        (false, false) => now.format("%H:%M").to_string(),
        (false, true) => now.format("%H:%M:%S").to_string(),
        (true, false) => now
            .format_localized("%-I:%M %p", meridiem_locale(locale))
            .to_string(),
        (true, true) => now
            .format_localized("%-I:%M:%S %p", meridiem_locale(locale))
            .to_string(),
    };
    let date = now.format_localized("%x", locale).to_string();
    let inline = inline(&date, &time);
    Display { time, date, inline }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moment() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 3, 7, 14, 5, 9)
            .single()
            .expect("unambiguous local time")
    }

    fn format(
        now: DateTime<Local>,
        cycle: HourCycle,
        seconds: bool,
        locale: chrono::Locale,
    ) -> Display {
        display(
            &now,
            Format {
                cycle,
                seconds,
                locale,
            },
        )
    }

    #[test]
    fn labels_cover_every_hour_and_day() {
        use chrono::Locale::{cs_CZ, en_US, ja_JP, sq_MK};
        for locale in [cs_CZ, en_US, ja_JP, sq_MK] {
            let format = Format {
                cycle: HourCycle::Twelve,
                seconds: true,
                locale,
            };
            let labels = Labels::of(format, '0');
            let start = Utc
                .with_ymd_and_hms(2027, 1, 1, 0, 59, 48)
                .single()
                .expect("a UTC time");
            for hours in (0..24 * 365 * 3).step_by(5) {
                let shown = display(&(start + chrono::Duration::hours(hours)), format);
                let zeroed = |label: &str| label.replace(|c: char| c.is_ascii_digit(), "0");
                assert!(labels.times.contains(&zeroed(&shown.time)), "{shown:?}");
                assert!(labels.dates.contains(&zeroed(&shown.date)), "{shown:?}");
            }
        }
    }

    #[test]
    fn hour_cycle_and_seconds_follow_preferences_and_locale() {
        use chrono::Locale::{POSIX, cs_CZ, de_DE, en_US};
        let t = |cycle, seconds, locale| format(moment(), cycle, seconds, locale).time;
        assert_eq!(t(HourCycle::TwentyFour, false, en_US), "14:05");
        assert_eq!(t(HourCycle::Twelve, false, de_DE), "2:05 PM");
        assert_eq!(t(HourCycle::Locale, false, en_US), "2:05 PM");
        assert_eq!(t(HourCycle::Locale, false, de_DE), "14:05");
        assert_eq!(t(HourCycle::Locale, false, cs_CZ), "14:05");
        assert_eq!(t(HourCycle::TwentyFour, true, POSIX), "14:05:09");
    }

    #[test]
    fn date_order_and_separators_come_from_locale_data() {
        use chrono::Locale::{POSIX, de_DE, en_GB, en_US, ja_JP};
        let date = |locale| format(moment(), HourCycle::Locale, false, locale).date;
        assert_eq!(date(en_US), "03/07/2026");
        assert_eq!(date(en_GB), "07/03/26");
        assert_eq!(date(de_DE), "07.03.2026");
        assert_eq!(date(ja_JP), "2026年03月07日");
        assert_eq!(date(POSIX), "03/07/26");
    }

    #[test]
    fn inline_clock_combines_locale_date_and_time() {
        use chrono::Locale::{cs_CZ, de_DE, en_GB, en_US, fr_FR};
        let inline = |cycle, seconds, locale| format(moment(), cycle, seconds, locale).inline;
        assert_eq!(inline(HourCycle::Locale, false, cs_CZ), "7.3.2026, 14:05");
        assert_eq!(
            inline(HourCycle::Locale, false, en_US),
            "03/07/2026, 2:05 PM"
        );
        assert_eq!(inline(HourCycle::Locale, false, en_GB), "07/03/26, 14:05");
        assert_eq!(inline(HourCycle::Locale, false, de_DE), "07.03.2026, 14:05");
        assert_eq!(inline(HourCycle::Locale, false, fr_FR), "07/03/2026, 14:05");
        assert_eq!(
            inline(HourCycle::TwentyFour, true, cs_CZ),
            "7.3.2026, 14:05:09"
        );
    }

    #[test]
    fn the_next_tick_lands_on_the_next_boundary() {
        let at = moment();
        let minute = until_next_tick(at, false);
        assert!(minute >= Duration::from_secs(50) && minute <= Duration::from_secs(52));
        let second = until_next_tick(at, true);
        assert!(second >= Duration::from_millis(20) && second <= Duration::from_millis(1021));
    }
}
