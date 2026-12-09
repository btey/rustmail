//! A calendar item of an ActiveSync server (`ApplicationData` of a `Sync`
//! `Add` or `Change`) and the event the Calendar view stores.
//!
//! What the Calendar view has no column for (the busy status, sensitivity,
//! categories, the server's own `Timezone`, the cancelled and changed dates of
//! a series) rides in the event's `ical_raw` as `X-EAS-*` lines and
//! `EXDATE` / override `VEVENT`s, so an edit made here resends them instead of
//! dropping them. `ical_raw` is otherwise unused for these events.

use super::super::wbxml::Node;
use super::recur::{self, Recurrence};
use super::tz::EasZone;
use crate::calendar::{IcsAttendee, IcsEvent};
use crate::db::repo::calendar::SyncRow;
use chrono::{Duration, NaiveDate, NaiveDateTime};

const MAX_ATTENDEES: usize = 500;
const MAX_EXCEPTIONS: usize = 1000;
const MAX_TEXT: usize = 256 * 1024;

// ------------------------------------------------------------------- times

/// `20261201T090000Z` (or the extended form some servers use) to UTC
/// milliseconds.
pub(crate) fn parse_eas_time(text: &str) -> Option<i64> {
    let text = text.trim();
    let compact: String = text
        .chars()
        .filter(|c| !matches!(c, '-' | ':'))
        .collect::<String>();
    let compact = compact.trim_end_matches('Z');
    let compact = compact.split('.').next()?;
    let moment = NaiveDateTime::parse_from_str(compact, "%Y%m%dT%H%M%S").ok()?;
    Some(moment.and_utc().timestamp_millis())
}

/// UTC milliseconds as `20261201T090000Z`.
pub(crate) fn format_eas_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|date| date.format("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_default()
}

fn ics_time(ms: i64, all_day: bool) -> String {
    let Some(date) = chrono::DateTime::from_timestamp_millis(ms) else {
        return String::new();
    };
    if all_day {
        date.format("%Y%m%d").to_string()
    } else {
        date.format("%Y%m%dT%H%M%SZ").to_string()
    }
}

fn parse_ics_time(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.len() == 8 {
        let date = NaiveDate::parse_from_str(text, "%Y%m%d").ok()?;
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    parse_eas_time(text)
}

fn midnight_ms(date: NaiveDate) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .map_or(0, |moment| moment.and_utc().timestamp_millis())
}

fn day_ms(ms: i64) -> NaiveDate {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default(),
        |d| d.date_naive(),
    )
}

// ------------------------------------------------------------------ extras

/// The values of an item that the stored event has no column for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Extras {
    /// The server's `Timezone`, base64, resent as it came.
    pub timezone: Option<String>,
    pub busy: Option<String>,
    pub sensitivity: Option<String>,
    pub meeting_status: Option<String>,
    pub categories: Vec<String>,
    /// The recurrence is not one the Calendar can show: the series is listed
    /// once and cannot be edited here.
    pub unmapped_recurrence: bool,
    /// Cancelled dates of a series (UTC milliseconds of the original start).
    pub deleted: Vec<i64>,
    pub changed: Vec<Changed>,
}

/// One changed occurrence of a series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Changed {
    pub original_ms: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub subject: Option<String>,
    pub location: Option<String>,
}

fn clean(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

impl Extras {
    /// The `ical_raw` text: the calendar the Calendar view expands a series
    /// from, with the extra values as `X-EAS-*` lines.
    pub fn to_raw(&self, uid: &str, ics: &IcsEvent) -> String {
        let all_day = ics.all_day;
        let mut raw = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n");
        raw.push_str(&format!("UID:{}\r\n", clean(uid)));
        raw.push_str(&format!(
            "DTSTART:{}\r\n",
            ics_time(ics.starts_at_ms, all_day)
        ));
        if let Some(rule) = &ics.rrule {
            raw.push_str(&format!("RRULE:{rule}\r\n"));
        }
        if !self.deleted.is_empty() {
            let list: Vec<String> = self
                .deleted
                .iter()
                .map(|ms| ics_time(*ms, all_day))
                .collect();
            raw.push_str(&format!("EXDATE:{}\r\n", list.join(",")));
        }
        if let Some(zone) = &self.timezone {
            raw.push_str(&format!("X-EAS-TIMEZONE:{}\r\n", clean(zone)));
        }
        for (name, value) in [
            ("X-EAS-BUSY", &self.busy),
            ("X-EAS-SENSITIVITY", &self.sensitivity),
            ("X-EAS-MEETING", &self.meeting_status),
        ] {
            if let Some(value) = value {
                raw.push_str(&format!("{name}:{}\r\n", clean(value)));
            }
        }
        for category in &self.categories {
            raw.push_str(&format!("X-EAS-CATEGORY:{}\r\n", clean(category)));
        }
        if self.unmapped_recurrence {
            raw.push_str("X-EAS-UNMAPPED:1\r\n");
        }
        raw.push_str("END:VEVENT\r\n");
        for moved in &self.changed {
            raw.push_str("BEGIN:VEVENT\r\n");
            raw.push_str(&format!("UID:{}\r\n", clean(uid)));
            raw.push_str(&format!(
                "RECURRENCE-ID:{}\r\n",
                ics_time(moved.original_ms, all_day)
            ));
            raw.push_str(&format!(
                "DTSTART:{}\r\n",
                ics_time(moved.start_ms, all_day)
            ));
            raw.push_str(&format!("DTEND:{}\r\n", ics_time(moved.end_ms, all_day)));
            if let Some(subject) = &moved.subject {
                raw.push_str(&format!("SUMMARY:{}\r\n", clean(subject)));
            }
            if let Some(location) = &moved.location {
                raw.push_str(&format!("LOCATION:{}\r\n", clean(location)));
            }
            raw.push_str("END:VEVENT\r\n");
        }
        raw.push_str("END:VCALENDAR\r\n");
        raw
    }

    /// Read what [`Extras::to_raw`] wrote (anything else is ignored).
    pub fn from_raw(raw: &str) -> Self {
        let mut extras = Self::default();
        let mut in_master = true;
        let mut seen_master = false;
        for line in raw.lines() {
            let line = line.trim_end_matches('\r');
            if line == "BEGIN:VEVENT" {
                in_master = !seen_master;
                seen_master = true;
                continue;
            }
            if !in_master {
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key {
                "EXDATE" => {
                    extras
                        .deleted
                        .extend(value.split(',').filter_map(parse_ics_time));
                }
                "X-EAS-TIMEZONE" => extras.timezone = Some(value.to_owned()),
                "X-EAS-BUSY" => extras.busy = Some(value.to_owned()),
                "X-EAS-SENSITIVITY" => extras.sensitivity = Some(value.to_owned()),
                "X-EAS-MEETING" => extras.meeting_status = Some(value.to_owned()),
                "X-EAS-CATEGORY" => extras.categories.push(value.to_owned()),
                "X-EAS-UNMAPPED" => extras.unmapped_recurrence = true,
                _ => {}
            }
        }
        extras.changed = crate::calendar::parse_ics(raw)
            .into_iter()
            .filter_map(|event| {
                let original_ms = event.recurrence_id_ms?;
                Some(Changed {
                    original_ms,
                    start_ms: event.starts_at_ms,
                    end_ms: event.ends_at_ms.unwrap_or(event.starts_at_ms),
                    subject: event.summary,
                    location: event.location,
                })
            })
            .collect();
        extras
    }
}

// ------------------------------------------------------------------- pull

/// A server item turned into what the Calendar stores.
#[derive(Debug, Clone)]
pub(crate) struct Pulled {
    pub ics: IcsEvent,
    pub raw: String,
    /// The answer of the account's owner, for an invitation from someone else.
    pub rsvp: Option<&'static str>,
}

fn text<'a>(node: &'a Node, name: &str) -> Option<&'a str> {
    node.child_text("Calendar", name)
}

fn plain(text: &str) -> String {
    // A server that sends HTML although plain text was asked for.
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn partstat(status: Option<&str>) -> &'static str {
    match status.map(str::trim) {
        Some("3") => "ACCEPTED",
        Some("2") => "TENTATIVE",
        Some("4") => "DECLINED",
        _ => "NEEDS-ACTION",
    }
}

/// The zone of an item: its own `Timezone`, or UTC.
fn zone_of(data: &Node) -> (EasZone, Option<String>) {
    match text(data, "TimeZone") {
        Some(blob) => (
            EasZone::decode(blob).unwrap_or_else(EasZone::utc),
            Some(blob.trim().to_owned()),
        ),
        None => (EasZone::utc(), None),
    }
}

/// Convert the item. `server_id` names the event when the server sent no
/// `UID`. `None` when the item has no usable start.
pub(crate) fn from_application_data(server_id: &str, data: &Node) -> Option<Pulled> {
    let (zone, blob) = zone_of(data);
    let all_day = text(data, "AllDayEvent").is_some_and(|v| v.trim() == "1");
    let start_utc = parse_eas_time(text(data, "StartTime")?)?;
    let end_utc = text(data, "EndTime").and_then(parse_eas_time);
    let (starts_at_ms, ends_at_ms) = if all_day {
        let first = zone.utc_ms_to_local(start_utc)?.date();
        let mut last = end_utc
            .and_then(|end| zone.utc_ms_to_local(end))
            .map_or(first + Duration::days(1), |local| local.date());
        if last <= first {
            last = first + Duration::days(1);
        }
        (midnight_ms(first), midnight_ms(last))
    } else {
        (
            start_utc,
            end_utc.filter(|end| *end >= start_utc).unwrap_or(start_utc),
        )
    };
    let first_local = if all_day {
        day_ms(starts_at_ms)
    } else {
        zone.utc_ms_to_local(starts_at_ms)?.date()
    };

    let uid = text(data, "UID")
        .map(str::trim)
        .filter(|uid| !uid.is_empty() && uid.len() <= 512)
        .unwrap_or(server_id)
        .to_owned();

    let mut extras = Extras {
        timezone: blob,
        busy: text(data, "BusyStatus").map(|v| v.trim().to_owned()),
        sensitivity: text(data, "Sensitivity").map(|v| v.trim().to_owned()),
        meeting_status: text(data, "MeetingStatus").map(|v| v.trim().to_owned()),
        ..Extras::default()
    };
    if let Some(list) = data.child("Calendar", "Categories") {
        extras.categories = list
            .children_named("Calendar", "Category")
            .filter_map(|c| c.text_value())
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
            .take(100)
            .collect();
    }

    // Recurrence and the dates that differ from it.
    let mut rrule = None;
    let mut tzid = None;
    if let Some(node) = data.child("Calendar", "Recurrence") {
        match recur::parse(node).and_then(|r| recur::to_rrule(&r, first_local)) {
            Some(rule) => {
                rrule = Some(rule);
                tzid = zone.known_name().map(str::to_owned);
            }
            None => extras.unmapped_recurrence = true,
        }
    }
    if rrule.is_some()
        && let Some(list) = data.child("Calendar", "Exceptions")
    {
        let event_len = ends_at_ms - starts_at_ms;
        for exception in list
            .children_named("Calendar", "Exception")
            .take(MAX_EXCEPTIONS)
        {
            let Some(original) = text(exception, "ExceptionStartTime").and_then(parse_eas_time)
            else {
                continue;
            };
            let original = if all_day {
                // The original start of an all-day occurrence is its local
                // midnight in the item's zone.
                zone.utc_ms_to_local(original)
                    .map_or(original, |local| midnight_ms(local.date()))
            } else {
                original
            };
            if text(exception, "Deleted").is_some_and(|v| v.trim() == "1") {
                extras.deleted.push(original);
                continue;
            }
            let start = text(exception, "StartTime").and_then(parse_eas_time);
            let end = text(exception, "EndTime").and_then(parse_eas_time);
            let (start, end) = match (start, end, all_day) {
                (Some(start), Some(end), false) => (start, end.max(start)),
                (Some(start), end, true) => {
                    let first = zone
                        .utc_ms_to_local(start)
                        .map_or(start, |l| midnight_ms(l.date()));
                    let last = end
                        .and_then(|e| zone.utc_ms_to_local(e))
                        .map_or(first + 86_400_000, |l| midnight_ms(l.date()));
                    (first, last.max(first + 86_400_000))
                }
                (Some(start), None, false) => (start, start + event_len.max(0)),
                _ => (original, original + event_len.max(0)),
            };
            extras.changed.push(Changed {
                original_ms: original,
                start_ms: start,
                end_ms: end,
                subject: text(exception, "Subject").map(str::to_owned),
                location: text(exception, "Location").map(str::to_owned),
            });
        }
    }

    // Attendees and who organizes.
    let mut attendees = Vec::new();
    if let Some(list) = data.child("Calendar", "Attendees") {
        for attendee in list
            .children_named("Calendar", "Attendee")
            .take(MAX_ATTENDEES)
        {
            let Some(email) = text(attendee, "AttendeeEmail")
                .map(str::trim)
                .filter(|e| !e.is_empty() && e.len() <= 320)
            else {
                continue;
            };
            attendees.push(IcsAttendee {
                email: email.to_owned(),
                name: text(attendee, "AttendeeName")
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned),
                partstat: Some(partstat(text(attendee, "AttendeeStatus")).to_owned()),
            });
        }
    }
    let meeting = text(data, "MeetingStatus")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let description = data
        .child("AirSyncBase", "Body")
        .and_then(|body| body.child_text("AirSyncBase", "Data"))
        .or_else(|| text(data, "Body"))
        .map(|body| {
            let body: String = body.chars().take(MAX_TEXT).collect();
            let kind = data
                .child("AirSyncBase", "Body")
                .and_then(|b| b.child_text("AirSyncBase", "Type"));
            if kind == Some("2") {
                plain(&body)
            } else {
                body
            }
        })
        .filter(|body| !body.trim().is_empty());
    let rsvp = match text(data, "ResponseType").map(str::trim) {
        Some("3") => Some("ACCEPTED"),
        Some("2") => Some("TENTATIVE"),
        Some("4") => Some("DECLINED"),
        Some("5") => Some("NEEDS-ACTION"),
        _ => None,
    };

    let ics = IcsEvent {
        uid: uid.clone(),
        method: None,
        summary: text(data, "Subject").map(|s| s.chars().take(2048).collect()),
        location: text(data, "Location")
            .map(|s| s.chars().take(2048).collect::<String>())
            .filter(|s| !s.is_empty()),
        organizer: text(data, "OrganizerEmail")
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_owned),
        description,
        attendees,
        join_url: None,
        sequence: 0,
        rrule,
        tzid,
        recurrence_id_ms: None,
        starts_at_ms,
        ends_at_ms: Some(ends_at_ms),
        all_day,
        status: Some(
            if meeting & 4 != 0 {
                "CANCELLED"
            } else {
                "CONFIRMED"
            }
            .to_owned(),
        ),
        reminder_minutes: text(data, "Reminder").and_then(|v| v.trim().parse::<i64>().ok()),
    };
    let raw = extras.to_raw(&uid, &ics);
    Some(Pulled { ics, raw, rsvp })
}

// ------------------------------------------------------------------- push

/// Who the account is, for the organizer fields of a new meeting.
#[derive(Debug, Clone)]
pub(crate) struct Own {
    pub email: String,
    pub name: String,
}

/// Why an item cannot be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unsendable {
    /// The series' repeat pattern is one the Calendar cannot show or edit.
    Series,
    /// The rule of the series has no ActiveSync equivalent.
    Rule,
}

fn zone_for(extras: &Extras, tzid: Option<&str>) -> (EasZone, String) {
    if let Some(blob) = &extras.timezone
        && let Some(zone) = EasZone::decode(blob)
    {
        return (zone, blob.clone());
    }
    if let Some(name) = tzid
        && let Some(zone) = EasZone::from_name(name)
    {
        let blob = zone.encode(name, name);
        return (zone, blob);
    }
    let zone = EasZone::utc();
    let blob = zone.encode("UTC", "UTC");
    (zone, blob)
}

/// The `ApplicationData` of a stored event.
pub(crate) fn to_application_data(
    row: &SyncRow,
    own: &Own,
    now_ms: i64,
) -> Result<Node, Unsendable> {
    let event = &row.event;
    let extras = Extras::from_raw(row.ical_raw.as_deref().unwrap_or(""));
    if event.rrule.is_none() && extras.unmapped_recurrence {
        return Err(Unsendable::Series);
    }
    let (zone, blob) = zone_for(&extras, row.tzid.as_deref());
    let all_day = event.all_day;
    let midnight = |date: NaiveDate| date.and_hms_opt(0, 0, 0).unwrap_or_default();
    let (start_utc, end_utc) = if all_day {
        let first = day_ms(event.starts_at);
        let mut last = day_ms(event.ends_at.unwrap_or(event.starts_at));
        if last <= first {
            last = first + Duration::days(1);
        }
        (
            zone.local_to_utc_ms(midnight(first)),
            zone.local_to_utc_ms(midnight(last)),
        )
    } else {
        (
            event.starts_at,
            event
                .ends_at
                .unwrap_or(event.starts_at)
                .max(event.starts_at),
        )
    };
    let first_local = if all_day {
        day_ms(event.starts_at)
    } else {
        zone.utc_ms_to_local(event.starts_at)
            .map_or_else(|| day_ms(event.starts_at), |local| local.date())
    };
    // A meeting someone else sent keeps its attendee list as the server has it.
    let received = extras
        .meeting_status
        .as_deref()
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|v| v & 2 != 0);
    let is_meeting = !event.attendees.is_empty();
    let meeting = if received {
        extras.meeting_status.clone().unwrap_or_else(|| "3".into())
    } else if is_meeting {
        "1".to_owned()
    } else {
        "0".to_owned()
    };

    let calendar = |name: &str, value: String| Node::text("Calendar", name, value);
    let mut data = Node::el("AirSync", "ApplicationData");
    data.push(calendar("TimeZone", blob));
    data.push(calendar(
        "AllDayEvent",
        if all_day { "1" } else { "0" }.into(),
    ));
    data.push(calendar(
        "BusyStatus",
        extras.busy.clone().unwrap_or_else(|| "2".into()),
    ));
    data.push(calendar("DtStamp", format_eas_time(now_ms)));
    data.push(calendar("EndTime", format_eas_time(end_utc)));
    data.push(calendar(
        "Location",
        event.location.clone().unwrap_or_default(),
    ));
    data.push(calendar("MeetingStatus", meeting));
    if is_meeting && !received {
        data.push(calendar("OrganizerEmail", own.email.clone()));
        data.push(calendar("OrganizerName", own.name.clone()));
    }
    if let Some(rule) = &event.rrule {
        let recurrence: Recurrence =
            recur::from_rrule(rule, first_local).ok_or(Unsendable::Rule)?;
        data.push(recur::to_node(&recurrence));
    }
    if let Some(minutes) = event.reminder_minutes {
        data.push(calendar("Reminder", minutes.clamp(0, 40_320).to_string()));
    }
    data.push(calendar(
        "Sensitivity",
        extras.sensitivity.clone().unwrap_or_else(|| "0".into()),
    ));
    data.push(calendar(
        "Subject",
        event.summary.clone().unwrap_or_default(),
    ));
    data.push(calendar("StartTime", format_eas_time(start_utc)));
    data.push(calendar("UID", row.ical_uid.clone()));
    if is_meeting && !received {
        let mut list = Node::el("Calendar", "Attendees");
        for attendee in event.attendees.iter().take(MAX_ATTENDEES) {
            let mut node = Node::el("Calendar", "Attendee");
            node.push(calendar("AttendeeEmail", attendee.email.clone()));
            node.push(calendar(
                "AttendeeName",
                attendee
                    .name
                    .clone()
                    .unwrap_or_else(|| attendee.email.clone()),
            ));
            node.push(calendar("AttendeeType", "1".into()));
            list.push(node);
        }
        data.push(list);
    }
    if !extras.categories.is_empty() {
        let mut list = Node::el("Calendar", "Categories");
        for category in extras.categories.iter().take(100) {
            list.push(calendar("Category", category.clone()));
        }
        data.push(list);
    }
    if event.rrule.is_some() && (!extras.deleted.is_empty() || !extras.changed.is_empty()) {
        let mut list = Node::el("Calendar", "Exceptions");
        let from_utc = |ms: i64| -> i64 {
            // An all-day occurrence is named by its local midnight.
            if all_day {
                zone.local_to_utc_ms(midnight(day_ms(ms)))
            } else {
                ms
            }
        };
        for ms in extras.deleted.iter().take(MAX_EXCEPTIONS) {
            let mut node = Node::el("Calendar", "Exception");
            node.push(calendar("Deleted", "1".into()));
            node.push(calendar(
                "ExceptionStartTime",
                format_eas_time(from_utc(*ms)),
            ));
            list.push(node);
        }
        for moved in extras.changed.iter().take(MAX_EXCEPTIONS) {
            let mut node = Node::el("Calendar", "Exception");
            node.push(calendar("Deleted", "0".into()));
            node.push(calendar(
                "ExceptionStartTime",
                format_eas_time(from_utc(moved.original_ms)),
            ));
            node.push(calendar(
                "StartTime",
                format_eas_time(from_utc(moved.start_ms)),
            ));
            node.push(calendar("EndTime", format_eas_time(from_utc(moved.end_ms))));
            if let Some(subject) = &moved.subject {
                node.push(calendar("Subject", subject.clone()));
            }
            if let Some(location) = &moved.location {
                node.push(calendar("Location", location.clone()));
            }
            list.push(node);
        }
        data.push(list);
    }
    if let Some(description) = event.description.as_deref().filter(|d| !d.is_empty()) {
        let description: String = description.chars().take(MAX_TEXT).collect();
        data.push(
            Node::el("AirSyncBase", "Body")
                .with(Node::text("AirSyncBase", "Type", "1"))
                .with(Node::text(
                    "AirSyncBase",
                    "EstimatedDataSize",
                    description.len().to_string(),
                ))
                .with(Node::text("AirSyncBase", "Data", description)),
        );
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CalendarEvent;

    fn row(event: CalendarEvent, raw: &str, tzid: Option<&str>) -> SyncRow {
        SyncRow {
            ical_uid: "uid-1".into(),
            sequence: 0,
            caldav_href: None,
            etag: None,
            ical_raw: Some(raw.into()),
            deleted: false,
            tzid: tzid.map(str::to_owned),
            revision: 1,
            event,
        }
    }

    fn event(starts_at: i64, ends_at: i64) -> CalendarEvent {
        CalendarEvent {
            id: 1,
            account_id: 1,
            message_id: None,
            summary: Some("Planning".into()),
            location: Some("Room 4".into()),
            organizer: None,
            description: Some("Agenda".into()),
            attendees: Vec::new(),
            join_url: None,
            rsvp_status: None,
            is_local: false,
            calendar_id: Some(1),
            rrule: None,
            starts_at,
            ends_at: Some(ends_at),
            all_day: false,
            status: None,
            method: None,
            reminder_minutes: Some(15),
        }
    }

    fn own() -> Own {
        Own {
            email: "ann@example.org".into(),
            name: "Ann".into(),
        }
    }

    fn item(children: &[(&str, &str)]) -> Node {
        let mut data = Node::el("AirSync", "ApplicationData");
        for (name, value) in children {
            data.push(Node::text("Calendar", name, *value));
        }
        data
    }

    #[test]
    fn times_are_read_and_written_in_the_basic_utc_form() {
        assert_eq!(parse_eas_time("20261201T090000Z"), Some(1_796_115_600_000));
        assert_eq!(
            parse_eas_time("2026-12-01T09:00:00.000Z"),
            parse_eas_time("20261201T090000Z")
        );
        assert_eq!(format_eas_time(1_796_115_600_000), "20261201T090000Z");
        assert_eq!(parse_eas_time("soon"), None);
    }

    #[test]
    fn an_item_becomes_an_event_with_its_extra_values_kept() {
        let mut data = item(&[
            ("StartTime", "20261201T090000Z"),
            ("EndTime", "20261201T100000Z"),
            ("Subject", "Planning"),
            ("Location", "Room 4"),
            ("UID", "abc-123"),
            ("Reminder", "10"),
            ("BusyStatus", "1"),
            ("Sensitivity", "2"),
            ("OrganizerEmail", "boss@example.org"),
            ("MeetingStatus", "3"),
            ("ResponseType", "3"),
        ]);
        data.push(
            Node::el("Calendar", "Attendees").with(
                Node::el("Calendar", "Attendee")
                    .with(Node::text("Calendar", "AttendeeEmail", "ann@example.org"))
                    .with(Node::text("Calendar", "AttendeeName", "Ann"))
                    .with(Node::text("Calendar", "AttendeeStatus", "3")),
            ),
        );
        data.push(
            Node::el("Calendar", "Categories")
                .with(Node::text("Calendar", "Category", "Blue"))
                .with(Node::text("Calendar", "Category", "Work")),
        );
        let pulled = from_application_data("9:1", &data).unwrap();
        assert_eq!(pulled.ics.uid, "abc-123");
        assert_eq!(pulled.ics.summary.as_deref(), Some("Planning"));
        assert_eq!(
            pulled.ics.starts_at_ms,
            parse_eas_time("20261201T090000Z").unwrap()
        );
        assert_eq!(pulled.ics.reminder_minutes, Some(10));
        assert_eq!(pulled.ics.organizer.as_deref(), Some("boss@example.org"));
        assert_eq!(
            pulled.ics.attendees[0].partstat.as_deref(),
            Some("ACCEPTED")
        );
        assert_eq!(pulled.rsvp, Some("ACCEPTED"));
        let extras = Extras::from_raw(&pulled.raw);
        assert_eq!(extras.busy.as_deref(), Some("1"));
        assert_eq!(extras.sensitivity.as_deref(), Some("2"));
        assert_eq!(extras.categories, vec!["Blue", "Work"]);
        assert_eq!(extras.meeting_status.as_deref(), Some("3"));
    }

    #[test]
    fn an_item_without_a_start_is_skipped_and_a_missing_uid_uses_the_server_id() {
        assert!(from_application_data("9:1", &item(&[("Subject", "x")])).is_none());
        let pulled = from_application_data(
            "9:7",
            &item(&[
                ("StartTime", "20261201T090000Z"),
                ("EndTime", "20261201T100000Z"),
            ]),
        )
        .unwrap();
        assert_eq!(pulled.ics.uid, "9:7");
    }

    #[test]
    fn a_cancelled_meeting_is_marked_cancelled() {
        let pulled = from_application_data(
            "9:1",
            &item(&[
                ("StartTime", "20261201T090000Z"),
                ("EndTime", "20261201T100000Z"),
                ("MeetingStatus", "7"),
            ]),
        )
        .unwrap();
        assert_eq!(pulled.ics.status.as_deref(), Some("CANCELLED"));
    }

    #[test]
    fn an_all_day_event_keeps_its_dates_in_the_items_own_zone() {
        // Berlin in winter: local midnight of 2026-12-02 is 23:00 UTC the day
        // before. The event is the whole of 2 December, not the 1st.
        let zone = EasZone::from_name("W. Europe Standard Time").unwrap();
        let blob = zone.encode("W. Europe Standard Time", "W. Europe Daylight Time");
        let data = item(&[
            ("TimeZone", &blob),
            ("AllDayEvent", "1"),
            ("StartTime", "20261201T230000Z"),
            ("EndTime", "20261202T230000Z"),
            ("Subject", "Holiday"),
        ]);
        let pulled = from_application_data("9:1", &data).unwrap();
        assert!(pulled.ics.all_day);
        assert_eq!(
            day_ms(pulled.ics.starts_at_ms),
            NaiveDate::from_ymd_opt(2026, 12, 2).unwrap()
        );
        assert_eq!(
            day_ms(pulled.ics.ends_at_ms.unwrap()),
            NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
        );

        // Sent back, it is the same instants.
        let stored = row(
            event(pulled.ics.starts_at_ms, pulled.ics.ends_at_ms.unwrap()),
            &pulled.raw,
            None,
        );
        let mut stored = stored;
        stored.event.all_day = true;
        let sent = to_application_data(&stored, &own(), 0).unwrap();
        assert_eq!(
            sent.child_text("Calendar", "StartTime"),
            Some("20261201T230000Z")
        );
        assert_eq!(
            sent.child_text("Calendar", "EndTime"),
            Some("20261202T230000Z")
        );
        assert_eq!(sent.child_text("Calendar", "AllDayEvent"), Some("1"));
        assert_eq!(sent.child_text("Calendar", "TimeZone"), Some(blob.as_str()));
    }

    #[test]
    fn a_series_with_a_cancelled_and_a_moved_date_round_trips() {
        let zone = EasZone::from_name("W. Europe Standard Time").unwrap();
        let blob = zone.encode("W. Europe Standard Time", "W. Europe Daylight Time");
        let mut data = item(&[
            ("TimeZone", &blob),
            ("StartTime", "20261207T080000Z"),
            ("EndTime", "20261207T090000Z"),
            ("Subject", "Stand-up"),
        ]);
        data.push(
            Node::el("Calendar", "Recurrence")
                .with(Node::text("Calendar", "Type", "1"))
                .with(Node::text("Calendar", "Interval", "1"))
                .with(Node::text("Calendar", "DayOfWeek", "2"))
                .with(Node::text("Calendar", "Occurrences", "10")),
        );
        data.push(
            Node::el("Calendar", "Exceptions")
                .with(
                    Node::el("Calendar", "Exception")
                        .with(Node::text("Calendar", "Deleted", "1"))
                        .with(Node::text(
                            "Calendar",
                            "ExceptionStartTime",
                            "20261214T080000Z",
                        )),
                )
                .with(
                    Node::el("Calendar", "Exception")
                        .with(Node::text("Calendar", "Deleted", "0"))
                        .with(Node::text(
                            "Calendar",
                            "ExceptionStartTime",
                            "20261221T080000Z",
                        ))
                        .with(Node::text("Calendar", "StartTime", "20261221T090000Z"))
                        .with(Node::text("Calendar", "EndTime", "20261221T100000Z"))
                        .with(Node::text("Calendar", "Subject", "Stand-up (late)")),
                ),
        );
        let pulled = from_application_data("9:1", &data).unwrap();
        assert_eq!(
            pulled.ics.rrule.as_deref(),
            Some("FREQ=WEEKLY;INTERVAL=1;BYDAY=MO;COUNT=10")
        );
        assert_eq!(pulled.ics.tzid.as_deref(), Some("W. Europe Standard Time"));
        let extras = Extras::from_raw(&pulled.raw);
        assert_eq!(
            extras.deleted,
            vec![parse_eas_time("20261214T080000Z").unwrap()]
        );
        assert_eq!(extras.changed.len(), 1);
        assert_eq!(
            extras.changed[0].subject.as_deref(),
            Some("Stand-up (late)")
        );

        // Sent back unchanged it carries the same recurrence and exceptions.
        let mut stored = row(
            event(pulled.ics.starts_at_ms, pulled.ics.ends_at_ms.unwrap()),
            &pulled.raw,
            pulled.ics.tzid.as_deref(),
        );
        stored.event.rrule = pulled.ics.rrule.clone();
        let sent = to_application_data(&stored, &own(), 0).unwrap();
        let recurrence = sent.child("Calendar", "Recurrence").unwrap();
        assert_eq!(recurrence.child_text("Calendar", "Type"), Some("1"));
        assert_eq!(recurrence.child_text("Calendar", "DayOfWeek"), Some("2"));
        assert_eq!(recurrence.child_text("Calendar", "Occurrences"), Some("10"));
        let exceptions = sent.child("Calendar", "Exceptions").unwrap();
        let all: Vec<_> = exceptions.children_named("Calendar", "Exception").collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].child_text("Calendar", "Deleted"), Some("1"));
        assert_eq!(
            all[1].child_text("Calendar", "ExceptionStartTime"),
            Some("20261221T080000Z")
        );
        assert_eq!(
            all[1].child_text("Calendar", "StartTime"),
            Some("20261221T090000Z")
        );
    }

    #[test]
    fn a_pattern_the_calendar_cannot_show_is_listed_once_and_never_sent_back() {
        let mut data = item(&[
            ("StartTime", "20261208T080000Z"),
            ("EndTime", "20261208T090000Z"),
        ]);
        data.push(
            Node::el("Calendar", "Recurrence")
                .with(Node::text("Calendar", "Type", "6"))
                .with(Node::text("Calendar", "WeekOfMonth", "2"))
                .with(Node::text("Calendar", "DayOfWeek", "4"))
                .with(Node::text("Calendar", "MonthOfYear", "12")),
        );
        let pulled = from_application_data("9:1", &data).unwrap();
        assert_eq!(pulled.ics.rrule, None);
        let stored = row(
            event(pulled.ics.starts_at_ms, pulled.ics.ends_at_ms.unwrap()),
            &pulled.raw,
            None,
        );
        assert_eq!(
            to_application_data(&stored, &own(), 0).unwrap_err(),
            Unsendable::Series
        );
    }

    #[test]
    fn a_new_meeting_names_its_organizer_and_attendees() {
        let mut meeting = event(
            parse_eas_time("20261201T090000Z").unwrap(),
            parse_eas_time("20261201T100000Z").unwrap(),
        );
        meeting.attendees = vec![crate::models::EventAttendee {
            email: "bob@example.org".into(),
            name: Some("Bob".into()),
            partstat: Some("NEEDS-ACTION".into()),
        }];
        let sent = to_application_data(&row(meeting, "", None), &own(), 0).unwrap();
        assert_eq!(sent.child_text("Calendar", "MeetingStatus"), Some("1"));
        assert_eq!(
            sent.child_text("Calendar", "OrganizerEmail"),
            Some("ann@example.org")
        );
        let list = sent.child("Calendar", "Attendees").unwrap();
        let attendee = list.child("Calendar", "Attendee").unwrap();
        assert_eq!(
            attendee.child_text("Calendar", "AttendeeEmail"),
            Some("bob@example.org")
        );
        assert_eq!(sent.child_text("Calendar", "UID"), Some("uid-1"));
        assert_eq!(sent.child_text("Calendar", "Reminder"), Some("15"));
        assert!(sent.child("AirSyncBase", "Body").is_some());
        // Dates are plain UTC without a zone of its own.
        assert_eq!(
            sent.child_text("Calendar", "StartTime"),
            Some("20261201T090000Z")
        );
    }

    #[test]
    fn a_received_meeting_keeps_the_servers_attendee_list() {
        let mut meeting = event(
            parse_eas_time("20261201T090000Z").unwrap(),
            parse_eas_time("20261201T100000Z").unwrap(),
        );
        meeting.attendees = vec![crate::models::EventAttendee {
            email: "bob@example.org".into(),
            name: None,
            partstat: None,
        }];
        let raw = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:uid-1\r\nX-EAS-MEETING:3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let sent = to_application_data(&row(meeting, raw, None), &own(), 0).unwrap();
        assert_eq!(sent.child_text("Calendar", "MeetingStatus"), Some("3"));
        assert!(sent.child("Calendar", "Attendees").is_none());
        assert!(sent.child("Calendar", "OrganizerEmail").is_none());
    }

    #[test]
    fn html_in_a_body_is_reduced_to_text_and_damaged_values_are_ignored() {
        let mut data = item(&[
            ("StartTime", "20261201T090000Z"),
            ("EndTime", "20261201T100000Z"),
            ("Reminder", "soon"),
        ]);
        data.push(
            Node::el("AirSyncBase", "Body")
                .with(Node::text("AirSyncBase", "Type", "2"))
                .with(Node::text(
                    "AirSyncBase",
                    "Data",
                    "<p>Hello &amp; welcome</p>",
                )),
        );
        let pulled = from_application_data("9:1", &data).unwrap();
        assert_eq!(pulled.ics.description.as_deref(), Some("Hello & welcome"));
        assert_eq!(pulled.ics.reminder_minutes, None);
    }
}
