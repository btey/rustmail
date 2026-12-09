//! The `Timezone` element of an ActiveSync calendar item: a base64 string
//! holding a Windows `TIME_ZONE_INFORMATION` structure (172 bytes).
//!
//! ```text
//! offset  size  field
//!      0     4  Bias            minutes: UTC = local + Bias
//!      4    64  StandardName    UTF-16, zero padded
//!     68    16  StandardDate    SYSTEMTIME: when standard time begins
//!     84     4  StandardBias    added to Bias in standard time (normally 0)
//!     88    64  DaylightName
//!    152    16  DaylightDate    SYSTEMTIME: when daylight time begins
//!    168     4  DaylightBias    added to Bias in daylight time (normally -60)
//! ```
//!
//! A `SYSTEMTIME` with a month of 0 means "no transition". Otherwise the
//! transition falls on the `wDayOfWeek` (0 is Sunday) of week `wDay` (1 to 5,
//! 5 is the last) of `wMonth`, at `wHour:wMinute` local time just before the
//! change. A transition with a year (an absolute date) is not used by Exchange
//! for the zones people pick, and is read as "no daylight-saving time".
//!
//! Instants are converted with the structure's own rules, so a zone that the
//! built-in table (`exchange::zones`) does not know still gives the right
//! hour. The table is used for the zone's *name*, which a repeating series
//! needs to keep its wall-clock time across a change of season.

use crate::exchange::zones;
use base64::Engine;
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};

const SIZE: usize = 172;

/// One transition of the structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Change {
    pub month: u16,
    /// 0 is Sunday.
    pub weekday: u16,
    /// 1 to 5, 5 is the last such weekday of the month.
    pub week: u16,
    pub hour: u16,
    pub minute: u16,
}

/// A decoded time zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EasZone {
    pub bias: i32,
    pub standard_bias: i32,
    pub daylight_bias: i32,
    /// When standard time begins (daylight time ends), local daylight time.
    pub standard: Option<Change>,
    /// When daylight time begins, local standard time.
    pub daylight: Option<Change>,
}

fn le_i32(bytes: &[u8]) -> i32 {
    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn le_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_change(bytes: &[u8]) -> Option<Change> {
    // wYear, wMonth, wDayOfWeek, wDay, wHour, wMinute, wSecond, wMilliseconds
    let year = le_u16(&bytes[0..]);
    let month = le_u16(&bytes[2..]);
    let weekday = le_u16(&bytes[4..]);
    let week = le_u16(&bytes[6..]);
    let hour = le_u16(&bytes[8..]);
    let minute = le_u16(&bytes[10..]);
    if year != 0 || !(1..=12).contains(&month) || weekday > 6 || !(1..=5).contains(&week) {
        return None;
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(Change {
        month,
        weekday,
        week,
        hour,
        minute,
    })
}

fn write_change(out: &mut Vec<u8>, change: Option<Change>) {
    let values: [u16; 8] = match change {
        Some(c) => [0, c.month, c.weekday, c.week, c.hour, c.minute, 0, 0],
        None => [0; 8],
    };
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

fn write_name(out: &mut Vec<u8>, name: &str) {
    let mut written = 0;
    for unit in name.encode_utf16().take(31) {
        out.extend_from_slice(&unit.to_le_bytes());
        written += 2;
    }
    out.resize(out.len() + (64 - written), 0);
}

impl EasZone {
    /// UTC with no daylight-saving time.
    pub fn utc() -> Self {
        Self {
            bias: 0,
            standard_bias: 0,
            daylight_bias: 0,
            standard: None,
            daylight: None,
        }
    }

    /// Decode the base64 text of a `Timezone` element. `None` when it is not
    /// a 172-byte structure.
    pub fn decode(text: &str) -> Option<Self> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text.trim())
            .ok()?;
        if bytes.len() != SIZE {
            return None;
        }
        let bias = le_i32(&bytes[0..]);
        let standard_bias = le_i32(&bytes[84..]);
        let daylight_bias = le_i32(&bytes[168..]);
        // Both transitions or none: half a rule cannot be applied.
        let standard = read_change(&bytes[68..84]);
        let daylight = read_change(&bytes[152..168]);
        let (standard, daylight) = match (standard, daylight) {
            (Some(s), Some(d)) => (Some(s), Some(d)),
            _ => (None, None),
        };
        // Offsets beyond a day mean a damaged structure.
        if bias.abs() > 24 * 60 || standard_bias.abs() > 24 * 60 || daylight_bias.abs() > 24 * 60 {
            return None;
        }
        Some(Self {
            bias,
            standard_bias,
            daylight_bias,
            standard,
            daylight,
        })
    }

    /// The structure as base64, with the given display names.
    pub fn encode(&self, standard_name: &str, daylight_name: &str) -> String {
        let mut out = Vec::with_capacity(SIZE);
        out.extend_from_slice(&self.bias.to_le_bytes());
        write_name(&mut out, standard_name);
        write_change(&mut out, self.standard);
        out.extend_from_slice(&self.standard_bias.to_le_bytes());
        write_name(&mut out, daylight_name);
        write_change(&mut out, self.daylight);
        out.extend_from_slice(&self.daylight_bias.to_le_bytes());
        base64::engine::general_purpose::STANDARD.encode(out)
    }

    /// The structure of a zone the built-in table knows (a Windows or IANA
    /// name). `None` for a name it does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        let (offset, dst) = zones::rules_of(name)?;
        let change = |t: zones::Transition| Change {
            month: u16::from(t.month),
            weekday: 0,
            week: u16::from(t.week),
            hour: u16::from(t.hour),
            minute: 0,
        };
        Some(Self {
            bias: -offset,
            standard_bias: 0,
            daylight_bias: if dst.is_some() { -60 } else { 0 },
            daylight: dst.map(|(start, _)| change(start)),
            standard: dst.map(|(_, end)| change(end)),
        })
    }

    /// The Windows name of the built-in zone with the same standard offset and
    /// the same two transitions, when there is one. A repeating series stores
    /// this name; without it the series repeats in the computer's own zone.
    pub fn known_name(&self) -> Option<&'static str> {
        let standard_offset = -(self.bias + self.standard_bias);
        let rules = match (self.daylight, self.standard) {
            (Some(start), Some(end)) => Some((
                (start.month as u8, start.week as u8),
                (end.month as u8, end.week as u8),
            )),
            _ => None,
        };
        zones::name_for_rules(standard_offset, rules)
    }

    fn standard_offset(&self) -> i64 {
        -i64::from(self.bias + self.standard_bias)
    }

    fn daylight_offset(&self) -> i64 {
        -i64::from(self.bias + self.daylight_bias)
    }

    /// Whether daylight-saving time is in force at a UTC instant.
    fn is_dst(&self, utc: NaiveDateTime) -> bool {
        let (Some(start), Some(end)) = (self.daylight, self.standard) else {
            return false;
        };
        let year = utc.year();
        let Some(begins) =
            change_date(year, start).map(|d| d - Duration::minutes(self.standard_offset()))
        else {
            return false;
        };
        let Some(ends) =
            change_date(year, end).map(|d| d - Duration::minutes(self.daylight_offset()))
        else {
            return false;
        };
        if begins < ends {
            utc >= begins && utc < ends
        } else {
            // Southern hemisphere: daylight time spans the new year.
            utc >= begins || utc < ends
        }
    }

    /// The UTC instant (milliseconds) of a wall-clock time in this zone.
    pub fn local_to_utc_ms(&self, local: NaiveDateTime) -> i64 {
        let as_standard = local - Duration::minutes(self.standard_offset());
        let utc = if self.is_dst(as_standard) {
            local - Duration::minutes(self.daylight_offset())
        } else {
            let as_daylight = local - Duration::minutes(self.daylight_offset());
            if self.daylight.is_some() && self.is_dst(as_daylight) {
                as_daylight
            } else {
                as_standard
            }
        };
        utc.and_utc().timestamp_millis()
    }

    /// The wall-clock time in this zone at a UTC instant (milliseconds).
    pub fn utc_ms_to_local(&self, utc_ms: i64) -> Option<NaiveDateTime> {
        let utc = chrono::DateTime::from_timestamp_millis(utc_ms)?.naive_utc();
        let offset = if self.is_dst(utc) {
            self.daylight_offset()
        } else {
            self.standard_offset()
        };
        Some(utc + Duration::minutes(offset))
    }
}

/// The local date and time of a transition in a year.
fn change_date(year: i32, change: Change) -> Option<NaiveDateTime> {
    let weekday = match change.weekday {
        0 => Weekday::Sun,
        1 => Weekday::Mon,
        2 => Weekday::Tue,
        3 => Weekday::Wed,
        4 => Weekday::Thu,
        5 => Weekday::Fri,
        _ => Weekday::Sat,
    };
    let first = NaiveDate::from_ymd_opt(year, u32::from(change.month), 1)?;
    let ahead = (7 + weekday.num_days_from_monday() as i64
        - first.weekday().num_days_from_monday() as i64)
        % 7;
    let mut day = first + Duration::days(ahead + 7 * (i64::from(change.week) - 1));
    // Week 5 means the last one: step back when it ran into the next month.
    while day.month() != u32::from(change.month) {
        day -= Duration::days(7);
    }
    day.and_hms_opt(u32::from(change.hour), u32::from(change.minute), 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").unwrap()
    }

    fn utc(text: &str) -> i64 {
        local(text).and_utc().timestamp_millis()
    }

    #[test]
    fn a_zone_survives_encoding_and_decoding() {
        let zone = EasZone::from_name("W. Europe Standard Time").unwrap();
        let text = zone.encode("W. Europe Standard Time", "W. Europe Daylight Time");
        assert_eq!(EasZone::decode(&text), Some(zone));
    }

    #[test]
    fn the_structure_is_172_bytes_and_other_sizes_are_refused() {
        let zone = EasZone::utc();
        let text = zone.encode("UTC", "UTC");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&text)
            .unwrap();
        assert_eq!(bytes.len(), 172);
        assert!(EasZone::decode("AAAA").is_none());
        assert!(EasZone::decode("not base64 !").is_none());
        assert!(EasZone::decode("").is_none());
    }

    #[test]
    fn a_central_european_zone_follows_summer_and_winter_time() {
        let zone = EasZone::from_name("W. Europe Standard Time").unwrap();
        // Winter 2026-01-15 12:00 is 11:00 UTC; summer 2026-07-01 is 10:00 UTC.
        assert_eq!(
            zone.local_to_utc_ms(local("2026-01-15T12:00:00")),
            utc("2026-01-15T11:00:00")
        );
        assert_eq!(
            zone.local_to_utc_ms(local("2026-07-01T12:00:00")),
            utc("2026-07-01T10:00:00")
        );
        // The change was on Sunday 2026-03-29 at 02:00 local (01:00 UTC).
        assert_eq!(
            zone.local_to_utc_ms(local("2026-03-28T12:00:00")),
            utc("2026-03-28T11:00:00")
        );
        assert_eq!(
            zone.local_to_utc_ms(local("2026-03-29T12:00:00")),
            utc("2026-03-29T10:00:00")
        );
        // And back on Sunday 2026-10-25 at 03:00 local daylight time.
        assert_eq!(
            zone.local_to_utc_ms(local("2026-10-24T12:00:00")),
            utc("2026-10-24T10:00:00")
        );
        assert_eq!(
            zone.local_to_utc_ms(local("2026-10-25T12:00:00")),
            utc("2026-10-25T11:00:00")
        );
        let back = zone.utc_ms_to_local(utc("2026-07-01T10:00:00")).unwrap();
        assert_eq!(back, local("2026-07-01T12:00:00"));
    }

    #[test]
    fn a_zone_without_daylight_saving_time_is_a_fixed_offset() {
        let zone = EasZone::from_name("India Standard Time").unwrap();
        assert_eq!(
            zone.local_to_utc_ms(local("2026-07-01T12:00:00")),
            utc("2026-07-01T06:30:00")
        );
        assert_eq!(zone.known_name(), Some("India Standard Time"));
    }

    #[test]
    fn a_southern_zone_has_daylight_time_over_the_new_year() {
        let zone = EasZone::from_name("AUS Eastern Standard Time").unwrap();
        // January is summer in Sydney: UTC+11.
        assert_eq!(
            zone.local_to_utc_ms(local("2026-01-15T12:00:00")),
            utc("2026-01-15T01:00:00")
        );
        // July is winter: UTC+10.
        assert_eq!(
            zone.local_to_utc_ms(local("2026-07-15T12:00:00")),
            utc("2026-07-15T02:00:00")
        );
    }

    #[test]
    fn a_structure_from_a_server_maps_to_the_table_by_its_rules() {
        // Pacific time as Exchange sends it: bias 480, DST 2nd Sunday of
        // March 02:00 to 1st Sunday of November 02:00.
        let zone = EasZone {
            bias: 480,
            standard_bias: 0,
            daylight_bias: -60,
            standard: Some(Change {
                month: 11,
                weekday: 0,
                week: 1,
                hour: 2,
                minute: 0,
            }),
            daylight: Some(Change {
                month: 3,
                weekday: 0,
                week: 2,
                hour: 2,
                minute: 0,
            }),
        };
        assert_eq!(zone.known_name(), Some("Pacific Standard Time"));
        assert_eq!(
            zone.local_to_utc_ms(local("2026-07-01T09:00:00")),
            utc("2026-07-01T16:00:00")
        );
        assert_eq!(
            zone.local_to_utc_ms(local("2026-12-01T09:00:00")),
            utc("2026-12-01T17:00:00")
        );
    }

    #[test]
    fn rules_of_a_zone_the_table_does_not_know_still_convert() {
        // A made-up zone: UTC+3:45 with daylight time from the 1st Sunday of
        // June to the 1st Sunday of September.
        let zone = EasZone {
            bias: -225,
            standard_bias: 0,
            daylight_bias: -60,
            standard: Some(Change {
                month: 9,
                weekday: 0,
                week: 1,
                hour: 3,
                minute: 0,
            }),
            daylight: Some(Change {
                month: 6,
                weekday: 0,
                week: 1,
                hour: 2,
                minute: 0,
            }),
        };
        assert_eq!(zone.known_name(), None);
        assert_eq!(
            zone.local_to_utc_ms(local("2026-07-01T12:00:00")),
            utc("2026-07-01T07:15:00")
        );
        assert_eq!(
            zone.local_to_utc_ms(local("2026-01-01T12:00:00")),
            utc("2026-01-01T08:15:00")
        );
    }

    #[test]
    fn a_half_described_rule_is_read_as_no_daylight_time() {
        let mut bytes = vec![0u8; SIZE];
        // A daylight date only (month 3, Sunday, week 2, hour 2).
        bytes[152 + 2] = 3;
        bytes[152 + 6] = 2;
        bytes[152 + 8] = 2;
        let text = base64::engine::general_purpose::STANDARD.encode(bytes);
        let zone = EasZone::decode(&text).unwrap();
        assert_eq!(zone.daylight, None);
        assert_eq!(zone.standard, None);
    }
}
