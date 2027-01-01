//! How dates and times are written in the mail list and the reader: month
//! first (`Dec 7, 2026`), day first (`7 Dec 2026`) or year first
//! (`2026-12-07`), and a 24-hour or 12-hour clock. The person picks both in
//! Settings; month names stay English.

use chrono::{DateTime, Datelike, Local};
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
static LANGUAGE: AtomicU8 = AtomicU8::new(0);

/// The interface language whose month names are used: `es`, `tr`, `de` or
/// `fr`; anything else keeps the English names.
pub(crate) fn set_language(code: &str) {
    LANGUAGE.store(language_number(code), Ordering::Relaxed);
}

fn language_number(code: &str) -> u8 {
    match code {
        "es" => 1,
        "tr" => 2,
        "de" => 3,
        "fr" => 4,
        _ => 0,
    }
}

/// Abbreviated month name (`month` is 1 to 12) in the interface language.
/// The English names are the ones chrono's `%b` writes.
fn month_name(language: u8, month: u32) -> &'static str {
    const EN: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const ES: [&str; 12] = [
        "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
    ];
    const TR: [&str; 12] = [
        "Oca", "Şub", "Mar", "Nis", "May", "Haz", "Tem", "Ağu", "Eyl", "Eki", "Kas", "Ara",
    ];
    const DE: [&str; 12] = [
        "Jan", "Feb", "Mär", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov", "Dez",
    ];
    const FR: [&str; 12] = [
        "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
        "nov.", "déc.",
    ];
    let table = match language {
        1 => &ES,
        2 => &TR,
        3 => &DE,
        4 => &FR,
        _ => &EN,
    };
    table[(month.clamp(1, 12) - 1) as usize]
}
/// "July 2026" in the interface language.
pub(crate) fn month_title(date: &impl chrono::Datelike) -> String {
    let language = LANGUAGE.load(Ordering::Relaxed);
    format!("{} {}", full_month(language, date.month()), date.year())
}

fn full_month(language: u8, month: u32) -> &'static str {
    const NAMES: [[&str; 12]; 5] = [
        [
            "January", "February", "March", "April", "May", "June", "July", "August",
            "September", "October", "November", "December",
        ],
        [
            "enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto",
            "septiembre", "octubre", "noviembre", "diciembre",
        ],
        [
            "Ocak", "Şubat", "Mart", "Nisan", "Mayıs", "Haziran", "Temmuz", "Ağustos", "Eylül",
            "Ekim", "Kasım", "Aralık",
        ],
        [
            "Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August",
            "September", "Oktober", "November", "Dezember",
        ],
        [
            "janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août",
            "septembre", "octobre", "novembre", "décembre",
        ],
    ];
    NAMES[usize::from(language).min(4)][(month.clamp(1, 12) - 1) as usize]
}

/// "Thu, Jan 1" in the interface language.
pub(crate) fn weekday_day(date: &impl chrono::Datelike) -> String {
    day_label(LANGUAGE.load(Ordering::Relaxed), date)
}

fn day_label(language: u8, date: &impl chrono::Datelike) -> String {
    const DAYS: [[&str; 7]; 5] = [
        ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"],
        ["lun", "mar", "mié", "jue", "vie", "sáb", "dom"],
        ["Pzt", "Sal", "Çar", "Per", "Cum", "Cmt", "Paz"],
        ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"],
        ["lun.", "mar.", "mer.", "jeu.", "ven.", "sam.", "dim."],
    ];
    let day = DAYS[usize::from(language).min(4)][date.weekday().num_days_from_monday() as usize];
    let (month, number) = (month_name(language, date.month()), date.day());
    match language {
        1 => format!("{day}, {number} {month}"),
        2 => format!("{number} {month} {day}"),
        3 => format!("{day}, {number}. {month}"),
        4 => format!("{day} {number} {month}"),
        _ => format!("{day}, {month} {number}"),
    }
}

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
fn short_date_in(order: DateOrder, language: u8, date: &DateTime<Local>) -> String {
    let month = month_name(language, date.month());
    match order {
        DateOrder::MonthDay => format!("{month} {}", date.day()),
        DateOrder::DayMonth => format!("{} {month}", date.day()),
        DateOrder::Iso => date.format("%m-%d").to_string(),
    }
}

/// With the year.
fn full_date_in(order: DateOrder, language: u8, date: &DateTime<Local>) -> String {
    let month = month_name(language, date.month());
    match order {
        DateOrder::MonthDay => format!("{month} {}, {}", date.day(), date.year()),
        DateOrder::DayMonth => format!("{} {month} {}", date.day(), date.year()),
        DateOrder::Iso => date.format("%Y-%m-%d").to_string(),
    }
}

/// The date and time in the line that heads a quoted reply ("On <this>, Ann
/// wrote:"). The sentence is English whatever the interface language is, so the
/// month is the English one; the order (month first, day first, year first)
/// and the 12 or 24 hour clock follow the person's choice.
pub(crate) fn quote_date(date: &DateTime<Local>) -> String {
    let (order, clock_12) = current();
    quote_date_with(order, clock_12, date)
}

fn quote_date_with(order: DateOrder, clock_12: bool, date: &DateTime<Local>) -> String {
    format!(
        "{} at {}",
        full_date_in(order, 0, date),
        time_with(clock_12, date)
    )
}

/// A time of day without a date (a calendar event's start), in the chosen clock.
pub(crate) fn clock(time: chrono::NaiveTime) -> String {
    clock_with(current().1, time)
}

fn clock_with(clock_12: bool, time: chrono::NaiveTime) -> String {
    if clock_12 {
        time.format("%-I:%M %p").to_string()
    } else {
        time.format("%H:%M").to_string()
    }
}

pub(crate) fn time(date: &DateTime<Local>) -> String {
    time_with(current().1, date)
}

pub(crate) fn short_date(date: &DateTime<Local>) -> String {
    short_date_in(current().0, LANGUAGE.load(Ordering::Relaxed), date)
}

pub(crate) fn full_date(date: &DateTime<Local>) -> String {
    full_date_in(current().0, LANGUAGE.load(Ordering::Relaxed), date)
}

/// Date and time for the detail views.
pub(crate) fn detail(date: &DateTime<Local>) -> String {
    let (order, clock_12) = current();
    format!(
        "{}, {}",
        full_date_in(order, LANGUAGE.load(Ordering::Relaxed), date),
        time_with(clock_12, date)
    )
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
        // The reply header: English month names, the chosen order and clock.
        assert_eq!(quote_date_with(DateOrder::MonthDay, true, &date), "Dec 7, 2026 at 3:05 PM");
        assert_eq!(quote_date_with(DateOrder::DayMonth, false, &date), "7 Dec 2026 at 15:05");
        assert_eq!(quote_date_with(DateOrder::Iso, false, &date), "2026-12-07 at 15:05");
        let afternoon = chrono::NaiveTime::from_hms_opt(15, 5, 0).unwrap();
        assert_eq!(clock_with(false, afternoon), "15:05");
        assert_eq!(clock_with(true, afternoon), "3:05 PM");
        assert_eq!(short_date_in(DateOrder::MonthDay, 0, &date), "Dec 7");
        assert_eq!(short_date_in(DateOrder::DayMonth, 0, &date), "7 Dec");
        assert_eq!(short_date_in(DateOrder::Iso, 0, &date), "12-07");
        assert_eq!(full_date_in(DateOrder::MonthDay, 0, &date), "Dec 7, 2026");
        assert_eq!(full_date_in(DateOrder::DayMonth, 0, &date), "7 Dec 2026");
        assert_eq!(full_date_in(DateOrder::Iso, 0, &date), "2026-12-07");
    }

    #[test]
    fn month_names_follow_the_interface_language() {
        let date = at();
        assert_eq!(full_date_in(DateOrder::DayMonth, 0, &date), "7 Dec 2026");
        assert_eq!(full_date_in(DateOrder::DayMonth, 1, &date), "7 dic 2026");
        assert_eq!(full_date_in(DateOrder::DayMonth, 2, &date), "7 Ara 2026");
        assert_eq!(full_date_in(DateOrder::DayMonth, 3, &date), "7 Dez 2026");
        assert_eq!(short_date_in(DateOrder::MonthDay, 4, &date), "déc. 7");
        // The year-first order has no month name.
        assert_eq!(short_date_in(DateOrder::Iso, 2, &date), "12-07");
        for language in 0..=4 {
            for month in 1..=12 {
                assert!(!month_name(language, month).is_empty());
            }
        }
        assert_eq!(language_number("tr"), 2);
        assert_eq!(language_number("en"), 0);
        assert_eq!(language_number("xx"), 0);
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

    #[test]
    fn task_dates_are_written_in_each_language() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        assert_eq!(day_label(0, &date), "Thu, Jan 1");
        assert_eq!(day_label(1, &date), "jue, 1 ene");
        assert_eq!(day_label(3, &date), "Do, 1. Jan");
        assert_eq!(full_month(4, 8), "août");
    }

}
