//! How dates and times are written in the mail list and the reader: month
//! first (`Dec 7, 2026`), day first (`7 Dec 2026`) or year first
//! (`2026-12-07`), and a 24-hour or 12-hour clock. The person picks both in
//! Settings; month names stay English.

use chrono::{DateTime, Local};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateOrder {
    MonthDay,
    DayMonth,
    Iso,
}

impl DateOrder {
    /// `"mdy"`, `"dmy"` or `"ymd"`; anything else is month first. (`"system"`
    /// is settled by [`resolve`], which knows the locale.)
    pub(crate) fn parse(text: &str) -> Self {
        match text {
            "dmy" => Self::DayMonth,
            "ymd" => Self::Iso,
            _ => Self::MonthDay,
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::MonthDay => 0,
            Self::DayMonth => 1,
            Self::Iso => 2,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::DayMonth,
            2 => Self::Iso,
            _ => Self::MonthDay,
        }
    }
}

static ORDER: AtomicU8 = AtomicU8::new(0);
static CLOCK_12: AtomicBool = AtomicBool::new(false);

/// The date order and clock a locale such as `en-US`, `de_DE.UTF-8` or `ja`
/// uses. Unknown or empty gives month first and a 24-hour clock, as before
/// the locale was read. A short list, not the whole CLDR: month first only
/// for the United States and the Philippines (and a bare `en`), year first for
/// the languages that write dates that way, day first everywhere else.
pub(crate) fn locale_style(locale: &str) -> (DateOrder, bool) {
    let locale = locale.split(['.', '@']).next().unwrap_or("");
    let mut parts = locale.split(['_', '-']);
    let language = parts.next().unwrap_or("").to_ascii_lowercase();
    let region = parts
        .find(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase)
        .unwrap_or_default();
    if language.is_empty() || language == "c" || language == "posix" {
        return (DateOrder::MonthDay, false);
    }
    let order = match (language.as_str(), region.as_str()) {
        ("en", "" | "US" | "PH") => DateOrder::MonthDay,
        ("en", "CA") => DateOrder::Iso,
        ("ja" | "zh" | "ko" | "hu" | "lt" | "sv" | "mn", _) => DateOrder::Iso,
        _ => DateOrder::DayMonth,
    };
    let clock_12 = matches!(
        (language.as_str(), region.as_str()),
        ("en", "" | "US" | "CA" | "AU" | "NZ" | "IN" | "PH")
            | ("es", "MX" | "CO" | "US")
            | ("ko" | "hi" | "ar" | "ur" | "bn", _)
    );
    (order, clock_12)
}

/// What the preferences mean here: `order` is `"system"`, `"mdy"`, `"dmy"` or
/// `"ymd"`; `clock_format` is `"system"`, `"24h"` or `"12h"`, and
/// `legacy_12h` is the older yes/no choice, which counts while the format is
/// `"system"` so that a 12-hour clock chosen before it existed stays.
pub(crate) fn resolve(
    order: &str,
    clock_format: &str,
    legacy_12h: bool,
    locale: &str,
) -> (DateOrder, bool) {
    let (locale_order, locale_12) = locale_style(locale);
    let order = if order == "system" {
        locale_order
    } else {
        DateOrder::parse(order)
    };
    let clock_12 = match clock_format {
        "12h" => true,
        "24h" => false,
        _ => legacy_12h || locale_12,
    };
    (order, clock_12)
}

/// Apply the saved preference (see [`resolve`]) with the system's locale.
pub(crate) fn set(order: &str, clock_format: &str, legacy_12h: bool) {
    let locale = sys_locale::get_locale().unwrap_or_default();
    let (order, clock_12) = resolve(order, clock_format, legacy_12h, &locale);
    ORDER.store(order.code(), Ordering::Relaxed);
    CLOCK_12.store(clock_12, Ordering::Relaxed);
}

fn current() -> (DateOrder, bool) {
    (
        DateOrder::from_code(ORDER.load(Ordering::Relaxed)),
        CLOCK_12.load(Ordering::Relaxed),
    )
}

pub(crate) fn time_with(clock_12: bool, date: &DateTime<Local>) -> String {
    if clock_12 {
        date.format("%-I:%M %p").to_string()
    } else {
        date.format("%H:%M").to_string()
    }
}

/// Without the year (a date in the current year).
pub(crate) fn short_date_with(order: DateOrder, date: &DateTime<Local>) -> String {
    match order {
        DateOrder::MonthDay => date.format("%b %-d"),
        DateOrder::DayMonth => date.format("%-d %b"),
        DateOrder::Iso => date.format("%m-%d"),
    }
    .to_string()
}

pub(crate) fn full_date_with(order: DateOrder, date: &DateTime<Local>) -> String {
    match order {
        DateOrder::MonthDay => date.format("%b %-d, %Y"),
        DateOrder::DayMonth => date.format("%-d %b %Y"),
        DateOrder::Iso => date.format("%Y-%m-%d"),
    }
    .to_string()
}

pub(crate) fn time(date: &DateTime<Local>) -> String {
    time_with(current().1, date)
}

pub(crate) fn short_date(date: &DateTime<Local>) -> String {
    short_date_with(current().0, date)
}

pub(crate) fn full_date(date: &DateTime<Local>) -> String {
    full_date_with(current().0, date)
}

/// Date and time for the detail views.
pub(crate) fn detail(date: &DateTime<Local>) -> String {
    let (order, clock_12) = current();
    format!("{}, {}", full_date_with(order, date), time_with(clock_12, date))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, 7, 15, 5, 0).unwrap()
    }

    #[test]
    fn every_order_and_clock_is_written() {
        let date = at();
        assert_eq!(time_with(false, &date), "15:05");
        assert_eq!(time_with(true, &date), "3:05 PM");
        assert_eq!(short_date_with(DateOrder::MonthDay, &date), "Dec 7");
        assert_eq!(short_date_with(DateOrder::DayMonth, &date), "7 Dec");
        assert_eq!(short_date_with(DateOrder::Iso, &date), "12-07");
        assert_eq!(full_date_with(DateOrder::MonthDay, &date), "Dec 7, 2026");
        assert_eq!(full_date_with(DateOrder::DayMonth, &date), "7 Dec 2026");
        assert_eq!(full_date_with(DateOrder::Iso, &date), "2026-12-07");
    }

    #[test]
    fn unknown_orders_are_month_first() {
        assert_eq!(DateOrder::parse("dmy"), DateOrder::DayMonth);
        assert_eq!(DateOrder::parse("ymd"), DateOrder::Iso);
        for text in ["mdy", "", "DMY", "x"] {
            assert_eq!(DateOrder::parse(text), DateOrder::MonthDay, "{text:?}");
        }
        for order in [DateOrder::MonthDay, DateOrder::DayMonth, DateOrder::Iso] {
            assert_eq!(DateOrder::from_code(order.code()), order);
        }
    }

    #[test]
    fn a_locale_gives_its_date_order_and_clock() {
        use DateOrder::{DayMonth, Iso, MonthDay};
        let style = |locale: &str| locale_style(locale);
        assert_eq!(style("en-US"), (MonthDay, true));
        assert_eq!(style("en_US.UTF-8"), (MonthDay, true));
        assert_eq!(style("en"), (MonthDay, true));
        assert_eq!(style("en-GB"), (DayMonth, false));
        assert_eq!(style("en_AU"), (DayMonth, true));
        assert_eq!(style("en-CA"), (Iso, true));
        assert_eq!(style("de_DE.UTF-8"), (DayMonth, false));
        assert_eq!(style("fr-FR"), (DayMonth, false));
        assert_eq!(style("tr_TR"), (DayMonth, false));
        assert_eq!(style("sv-SE"), (Iso, false));
        assert_eq!(style("ja-JP"), (Iso, false));
        assert_eq!(style("ko_KR.UTF-8"), (Iso, true));
        assert_eq!(style("es-MX"), (DayMonth, true));
        assert_eq!(style("es-ES"), (DayMonth, false));
        // Nothing to go by: as before the locale was read.
        for unknown in ["", "C", "POSIX", "C.UTF-8"] {
            assert_eq!(style(unknown), (MonthDay, false), "{unknown:?}");
        }
    }

    #[test]
    fn the_system_choice_follows_the_locale_and_an_explicit_choice_does_not() {
        use DateOrder::{DayMonth, Iso, MonthDay};
        // System: whatever the locale says.
        assert_eq!(resolve("system", "system", false, "de-DE"), (DayMonth, false));
        assert_eq!(resolve("system", "system", false, "en-US"), (MonthDay, true));
        // Explicit choices win over the locale.
        assert_eq!(resolve("ymd", "24h", false, "en-US"), (Iso, false));
        assert_eq!(resolve("mdy", "12h", false, "de-DE"), (MonthDay, true));
        // A 12-hour clock chosen before there was a clock format stays.
        assert_eq!(resolve("dmy", "system", true, "de-DE"), (DayMonth, true));
        // An unknown order is month first, as it always was.
        assert_eq!(resolve("x", "system", false, "de-DE"), (MonthDay, false));
    }
}
