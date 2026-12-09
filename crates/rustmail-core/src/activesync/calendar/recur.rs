//! `Recurrence` of an ActiveSync calendar item and the RRULE the Calendar
//! view expands. Only the subset that the expander (`caldav::rrule`) can show
//! is mapped, the same subset as the Microsoft 365 mapping:
//!
//! | EAS type | meaning | RRULE |
//! |---|---|---|
//! | 0 | daily | `FREQ=DAILY` |
//! | 1 | weekly, `DayOfWeek` bit mask | `FREQ=WEEKLY;BYDAY=..` |
//! | 2 | monthly on `DayOfMonth` | `FREQ=MONTHLY` (the start's day) |
//! | 3 | monthly on the n-th weekday (`WeekOfMonth`, `DayOfWeek`) | `FREQ=MONTHLY;BYDAY=nXX` |
//! | 5 | yearly on `DayOfMonth` of `MonthOfYear` | `FREQ=YEARLY` (the start's date) |
//! | 6 | yearly on the n-th weekday | not mapped |
//!
//! The day mask is Sunday 1, Monday 2, Tuesday 4, ... Saturday 64.

use super::super::wbxml::Node;
use chrono::{Datelike, NaiveDate};

/// A parsed `Recurrence` element.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Recurrence {
    pub kind: u8,
    pub interval: u32,
    pub until_ms: Option<i64>,
    pub occurrences: Option<u32>,
    pub day_of_week: Option<u8>,
    pub day_of_month: Option<u8>,
    pub week_of_month: Option<u8>,
    pub month_of_year: Option<u8>,
}

const DAYS: [(&str, u8); 7] = [
    ("SU", 1),
    ("MO", 2),
    ("TU", 4),
    ("WE", 8),
    ("TH", 16),
    ("FR", 32),
    ("SA", 64),
];

fn number<T: std::str::FromStr>(node: &Node, name: &str) -> Option<T> {
    node.child_text("Calendar", name)?.trim().parse().ok()
}

/// Read a `Calendar:Recurrence` element; `None` when it has no valid type.
pub(crate) fn parse(node: &Node) -> Option<Recurrence> {
    let kind: u8 = number(node, "Type")?;
    if kind > 6 {
        return None;
    }
    Some(Recurrence {
        kind,
        interval: number::<u32>(node, "Interval")
            .filter(|n| (1..=999).contains(n))
            .unwrap_or(1),
        until_ms: node
            .child_text("Calendar", "Until")
            .and_then(super::map::parse_eas_time),
        occurrences: number::<u32>(node, "Occurrences").filter(|n| *n >= 1),
        day_of_week: number(node, "DayOfWeek"),
        day_of_month: number(node, "DayOfMonth"),
        week_of_month: number(node, "WeekOfMonth"),
        month_of_year: number(node, "MonthOfYear"),
    })
}

/// The element for a recurrence.
pub(crate) fn to_node(recurrence: &Recurrence) -> Node {
    let mut node = Node::el("Calendar", "Recurrence");
    node.push(Node::text("Calendar", "Type", recurrence.kind.to_string()));
    if let Some(until) = recurrence.until_ms {
        node.push(Node::text(
            "Calendar",
            "Until",
            super::map::format_eas_time(until),
        ));
    }
    if let Some(count) = recurrence.occurrences {
        node.push(Node::text("Calendar", "Occurrences", count.to_string()));
    }
    node.push(Node::text(
        "Calendar",
        "Interval",
        recurrence.interval.max(1).to_string(),
    ));
    if let Some(week) = recurrence.week_of_month {
        node.push(Node::text("Calendar", "WeekOfMonth", week.to_string()));
    }
    if let Some(days) = recurrence.day_of_week {
        node.push(Node::text("Calendar", "DayOfWeek", days.to_string()));
    }
    if let Some(month) = recurrence.month_of_year {
        node.push(Node::text("Calendar", "MonthOfYear", month.to_string()));
    }
    if let Some(day) = recurrence.day_of_month {
        node.push(Node::text("Calendar", "DayOfMonth", day.to_string()));
    }
    node
}

fn weekday_mask(date: NaiveDate) -> u8 {
    1 << date.weekday().num_days_from_sunday()
}

fn day_codes(mask: u8) -> Vec<&'static str> {
    DAYS.iter()
        .filter(|(_, bit)| mask & bit != 0)
        .map(|(code, _)| *code)
        .collect()
}

/// The RRULE of a recurrence, given the date of the first occurrence in the
/// event's own zone. `None` when the pattern is outside the subset above.
pub(crate) fn to_rrule(recurrence: &Recurrence, start: NaiveDate) -> Option<String> {
    let interval = recurrence.interval.max(1);
    let mut rule = match recurrence.kind {
        0 => format!("FREQ=DAILY;INTERVAL={interval}"),
        1 => {
            let mask = recurrence
                .day_of_week
                .filter(|mask| *mask & 0x7f != 0)
                .unwrap_or_else(|| weekday_mask(start))
                & 0x7f;
            format!(
                "FREQ=WEEKLY;INTERVAL={interval};BYDAY={}",
                day_codes(mask).join(",")
            )
        }
        2 => {
            // The expander repeats the start's day of the month.
            if recurrence.day_of_month? != start.day() as u8 {
                return None;
            }
            format!("FREQ=MONTHLY;INTERVAL={interval}")
        }
        3 => {
            let mask = recurrence.day_of_week? & 0x7f;
            let codes = day_codes(mask);
            let [only] = codes.as_slice() else {
                return None;
            };
            let week = recurrence.week_of_month?;
            let ordinal = match week {
                1..=4 => i32::from(week),
                5 => -1,
                _ => return None,
            };
            format!("FREQ=MONTHLY;INTERVAL={interval};BYDAY={ordinal}{only}")
        }
        5 => {
            if recurrence.day_of_month? != start.day() as u8
                || recurrence.month_of_year? != start.month() as u8
            {
                return None;
            }
            format!("FREQ=YEARLY;INTERVAL={interval}")
        }
        _ => return None,
    };
    if let Some(count) = recurrence.occurrences {
        rule.push_str(&format!(";COUNT={count}"));
    } else if let Some(until) = recurrence.until_ms {
        // A far-future "until" is how servers say "never".
        let date = chrono::DateTime::from_timestamp_millis(until)?;
        if date.year() < 4000 {
            rule.push_str(&format!(";UNTIL={}", date.format("%Y%m%dT%H%M%SZ")));
        }
    }
    Some(rule)
}

/// The recurrence of an RRULE (the same subset), given the date of the first
/// occurrence. `None` when the rule is outside it; the caller then refuses to
/// send the series rather than send a different rule.
pub(crate) fn from_rrule(rrule: &str, start: NaiveDate) -> Option<Recurrence> {
    let mut freq = None;
    let mut interval = 1u32;
    let mut count = None;
    let mut until = None;
    let mut by_day: Vec<(i32, u8)> = Vec::new();
    for part in rrule.split(';') {
        let (key, value) = part.split_once('=')?;
        match key.trim().to_ascii_uppercase().as_str() {
            "FREQ" => freq = Some(value.trim().to_ascii_uppercase()),
            "INTERVAL" => {
                interval = value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|n| (1..=999).contains(n))?
            }
            "COUNT" => count = Some(value.trim().parse::<u32>().ok().filter(|n| *n >= 1)?),
            "UNTIL" => until = Some(parse_until(value.trim())?),
            "BYDAY" => {
                for token in value.split(',') {
                    let token = token.trim().to_ascii_uppercase();
                    if token.len() < 2 {
                        return None;
                    }
                    let (ordinal, code) = token.split_at(token.len() - 2);
                    let bit = DAYS.iter().find(|(c, _)| *c == code)?.1;
                    let ordinal = if ordinal.is_empty() {
                        0
                    } else {
                        ordinal.parse::<i32>().ok()?
                    };
                    by_day.push((ordinal, bit));
                }
            }
            "WKST" => {}
            _ => return None,
        }
    }
    let mut recurrence = Recurrence {
        interval,
        occurrences: count,
        until_ms: if count.is_some() { None } else { until },
        ..Recurrence::default()
    };
    match freq?.as_str() {
        "DAILY" if by_day.is_empty() => recurrence.kind = 0,
        "WEEKLY" => {
            if by_day.iter().any(|(ordinal, _)| *ordinal != 0) {
                return None;
            }
            recurrence.kind = 1;
            let mask = by_day.iter().fold(0u8, |mask, (_, bit)| mask | bit);
            recurrence.day_of_week = Some(if mask == 0 { weekday_mask(start) } else { mask });
        }
        "MONTHLY" => match by_day.as_slice() {
            [] => {
                recurrence.kind = 2;
                recurrence.day_of_month = Some(start.day() as u8);
            }
            [(ordinal, bit)] if (1..=4).contains(ordinal) => {
                recurrence.kind = 3;
                recurrence.week_of_month = Some(*ordinal as u8);
                recurrence.day_of_week = Some(*bit);
            }
            [(-1, bit)] => {
                recurrence.kind = 3;
                recurrence.week_of_month = Some(5);
                recurrence.day_of_week = Some(*bit);
            }
            _ => return None,
        },
        "YEARLY" if by_day.is_empty() => {
            recurrence.kind = 5;
            recurrence.day_of_month = Some(start.day() as u8);
            recurrence.month_of_year = Some(start.month() as u8);
        }
        _ => return None,
    }
    Some(recurrence)
}

fn parse_until(value: &str) -> Option<i64> {
    let compact = value.trim_end_matches('Z');
    if compact.len() == 8 {
        let date = NaiveDate::parse_from_str(compact, "%Y%m%d").ok()?;
        return Some(date.and_hms_opt(23, 59, 59)?.and_utc().timestamp_millis());
    }
    let moment = chrono::NaiveDateTime::parse_from_str(compact, "%Y%m%dT%H%M%S").ok()?;
    Some(moment.and_utc().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn element(children: &[(&str, &str)]) -> Node {
        let mut node = Node::el("Calendar", "Recurrence");
        for (name, value) in children {
            node.push(Node::text("Calendar", name, *value));
        }
        node
    }

    #[test]
    fn every_second_week_on_two_days_round_trips() {
        let node = element(&[
            ("Type", "1"),
            ("Interval", "2"),
            ("DayOfWeek", "10"), // Monday + Wednesday
            ("Occurrences", "6"),
        ]);
        let recurrence = parse(&node).unwrap();
        let rule = to_rrule(&recurrence, date(2026, 12, 7)).unwrap();
        assert_eq!(rule, "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;COUNT=6");
        let back = from_rrule(&rule, date(2026, 12, 7)).unwrap();
        assert_eq!(back, recurrence);
    }

    #[test]
    fn a_daily_series_with_an_end_date_keeps_its_until() {
        let node = element(&[
            ("Type", "0"),
            ("Interval", "1"),
            ("Until", "20261231T235959Z"),
        ]);
        let recurrence = parse(&node).unwrap();
        let rule = to_rrule(&recurrence, date(2026, 12, 1)).unwrap();
        assert_eq!(rule, "FREQ=DAILY;INTERVAL=1;UNTIL=20261231T235959Z");
        assert_eq!(from_rrule(&rule, date(2026, 12, 1)).unwrap(), recurrence);
    }

    #[test]
    fn a_far_future_until_means_no_end() {
        let node = element(&[("Type", "0"), ("Until", "45001231T235959Z")]);
        let recurrence = parse(&node).unwrap();
        assert_eq!(
            to_rrule(&recurrence, date(2026, 12, 1)).unwrap(),
            "FREQ=DAILY;INTERVAL=1"
        );
    }

    #[test]
    fn monthly_on_the_second_tuesday_and_on_the_last_friday() {
        let second = parse(&element(&[
            ("Type", "3"),
            ("WeekOfMonth", "2"),
            ("DayOfWeek", "4"),
        ]))
        .unwrap();
        let rule = to_rrule(&second, date(2026, 12, 8)).unwrap();
        assert_eq!(rule, "FREQ=MONTHLY;INTERVAL=1;BYDAY=2TU");
        assert_eq!(from_rrule(&rule, date(2026, 12, 8)).unwrap(), {
            let mut expected = second.clone();
            expected.interval = 1;
            expected
        });

        let last = parse(&element(&[
            ("Type", "3"),
            ("WeekOfMonth", "5"),
            ("DayOfWeek", "32"),
        ]))
        .unwrap();
        let rule = to_rrule(&last, date(2026, 12, 25)).unwrap();
        assert_eq!(rule, "FREQ=MONTHLY;INTERVAL=1;BYDAY=-1FR");
        assert_eq!(
            from_rrule(&rule, date(2026, 12, 25)).unwrap().week_of_month,
            Some(5)
        );
    }

    #[test]
    fn monthly_and_yearly_by_date_need_the_start_to_match() {
        let monthly = parse(&element(&[("Type", "2"), ("DayOfMonth", "15")])).unwrap();
        assert!(to_rrule(&monthly, date(2026, 12, 15)).is_some());
        assert!(to_rrule(&monthly, date(2026, 12, 14)).is_none());
        let yearly = parse(&element(&[
            ("Type", "5"),
            ("DayOfMonth", "24"),
            ("MonthOfYear", "12"),
        ]))
        .unwrap();
        assert_eq!(
            to_rrule(&yearly, date(2026, 12, 24)).unwrap(),
            "FREQ=YEARLY;INTERVAL=1"
        );
        assert!(to_rrule(&yearly, date(2026, 11, 24)).is_none());
    }

    #[test]
    fn patterns_the_calendar_cannot_show_are_not_mapped() {
        // Yearly on the n-th weekday, monthly on several weekdays.
        let yearly_nth = parse(&element(&[
            ("Type", "6"),
            ("WeekOfMonth", "2"),
            ("DayOfWeek", "4"),
            ("MonthOfYear", "12"),
        ]))
        .unwrap();
        assert!(to_rrule(&yearly_nth, date(2026, 12, 8)).is_none());
        let several = parse(&element(&[
            ("Type", "3"),
            ("WeekOfMonth", "1"),
            ("DayOfWeek", "62"),
        ]))
        .unwrap();
        assert!(to_rrule(&several, date(2026, 12, 1)).is_none());
        assert!(from_rrule("FREQ=MONTHLY;BYSETPOS=2;BYDAY=MO,TU", date(2026, 12, 1)).is_none());
        assert!(from_rrule("FREQ=WEEKLY;BYMONTH=3", date(2026, 12, 1)).is_none());
        assert!(parse(&element(&[("Type", "9")])).is_none());
        assert!(parse(&Node::el("Calendar", "Recurrence")).is_none());
    }

    #[test]
    fn the_element_carries_the_fields_the_type_needs() {
        let node = to_node(&from_rrule("FREQ=WEEKLY;BYDAY=MO,FR", date(2026, 12, 7)).unwrap());
        assert_eq!(node.child_text("Calendar", "Type"), Some("1"));
        assert_eq!(node.child_text("Calendar", "Interval"), Some("1"));
        assert_eq!(node.child_text("Calendar", "DayOfWeek"), Some("34"));
        assert!(node.child("Calendar", "DayOfMonth").is_none());
    }
}
