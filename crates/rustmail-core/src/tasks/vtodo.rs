//! iCalendar `VTODO` text for tasks (RFC 5545), in both directions, and the
//! rule that settles a task changed on both sides.
//!
//! This is the mapping half of the optional CalDAV task sync (Phase 11). It
//! touches no network and no database: [`VTodo::from_task`] builds the value,
//! [`render`] writes it, [`parse`] reads a server's copy, [`resolve`] says
//! which side wins, [`render_merged`] writes into the server's last copy.
//!
//! Mapping (see also the table in `tasks/mod.rs`):
//! - title `SUMMARY`, description `DESCRIPTION`, start `DTSTART`, due `DUE`,
//!   completion time `COMPLETED`, labels `CATEGORIES`, percentage
//!   `PERCENT-COMPLETE`, `LAST-MODIFIED` from `updated_at`.
//! - priority 3/2/1/0 (high to none) is `PRIORITY` 1/5/9/0; reading takes
//!   1 to 4 as high, 5 as medium, 6 to 9 as low.
//! - `STATUS` follows the column (Done is COMPLETED, Next and Waiting are
//!   IN-PROCESS, the rest NEEDS-ACTION); the exact column kind is also kept in
//!   `X-RUSTMAIL-COLUMN`, which wins when read back.
//! - the checklist is one `X-RUSTMAIL-CHECKLIST:[x] text` line per item.
//! - mail links are `X-RUSTMAIL-MAIL:<Message-ID>` lines (the link survives on
//!   another device because it names the message, not a row).
//!
//! Times are written in UTC. Reading accepts `…Z`, floating `YYYYMMDDTHHMMSS`
//! (taken as UTC) and `VALUE=DATE` (UTC midnight). A time with a `TZID` is
//! converted from that zone: first with the object's own `VTIMEZONE`, then
//! with the built-in zone table (Windows and IANA names, daylight saving for
//! the common zones). A zone known to neither is read as UTC, which can be off
//! by that zone's offset; the conversion cannot tell a time that does not
//! exist (the hour skipped in spring) from a real one and takes it as written.

use super::{ColumnKind, Task};
use crate::calendar::ZoneTable;
use crate::error::{CoreError, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// A task as iCalendar sees it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VTodo {
    pub uid: String,
    pub summary: String,
    pub description: String,
    pub start: Option<i64>,
    pub due: Option<i64>,
    pub completed: Option<i64>,
    /// 0 none .. 3 highest, as in [`Task::priority`].
    pub priority: i64,
    pub percent: Option<i64>,
    pub categories: Vec<String>,
    /// `(done, text)` per checklist item.
    pub checklist: Vec<(bool, String)>,
    pub mail_ids: Vec<String>,
    /// The column kind from `X-RUSTMAIL-COLUMN`, or the one `STATUS` implies.
    pub column: Option<ColumnKind>,
    pub last_modified: Option<i64>,
    /// The object carried at least one `X-RUSTMAIL-*` line, so the server keeps
    /// our extra properties and the checklist it shows is complete. A copy
    /// without any (written by another program, or stripped by the server)
    /// must not empty the local checklist.
    pub has_extensions: bool,
    /// The object repeats (`RRULE` or `RDATE`). A task here cannot repeat; the
    /// rule stays in the server copy that pushes are merged into.
    pub repeats: bool,
    /// Context name (`X-RUSTMAIL-CONTEXT`).
    pub context: Option<String>,
    /// First assignee: `X-RUSTMAIL-ASSIGNEE` (address) and `-NAME`.
    pub assignee_email: Option<String>,
    pub assignee_name: Option<String>,
    /// Follow-up date (`X-RUSTMAIL-FOLLOWUP`) and "move back when replied to"
    /// (`X-RUSTMAIL-MOVE-BACK:1`).
    pub follow_up: Option<i64>,
    pub move_back: bool,
    /// UIDs of the tasks this one depends on (`RELATED-TO;RELTYPE=DEPENDS-ON`)
    /// and of the tasks it blocks (`X-RUSTMAIL-BLOCKS`).
    pub depends: Vec<String>,
    pub blocks: Vec<String>,
    /// The calendar text this value was read from, kept so a later push can
    /// merge into it instead of replacing it. Set by [`parse`] only.
    pub raw: Option<String>,
}

impl VTodo {
    /// The VTODO of a task. `labels` are label names, `checklist` the items
    /// in order, `mail_ids` the `Message-ID`s of its mail links.
    pub fn from_task(
        task: &Task,
        column: ColumnKind,
        labels: &[String],
        checklist: &[(bool, String)],
        mail_ids: &[String],
    ) -> Self {
        Self {
            uid: task.uid.clone(),
            summary: task.title.clone(),
            description: task.description.clone(),
            start: task.start_at,
            due: task.due_at,
            completed: task.completed_at,
            priority: task.priority.clamp(0, 3),
            percent: task.percent,
            categories: labels.to_vec(),
            checklist: checklist.to_vec(),
            mail_ids: mail_ids.to_vec(),
            column: Some(column),
            last_modified: Some(task.updated_at),
            has_extensions: true,
            repeats: false,
            assignee_email: task.assignee_email.clone().filter(|e| !e.is_empty()),
            assignee_name: task.assignee_name.clone().filter(|e| !e.is_empty()),
            follow_up: task.follow_up_at,
            move_back: task.move_back_on_reply,
            ..Self::default()
        }
    }
}

fn status_of(column: Option<ColumnKind>, completed: bool) -> &'static str {
    match column {
        Some(ColumnKind::Done) => "COMPLETED",
        Some(ColumnKind::Next | ColumnKind::Waiting) => "IN-PROCESS",
        _ if completed => "COMPLETED",
        _ => "NEEDS-ACTION",
    }
}

fn column_of_status(status: &str) -> Option<ColumnKind> {
    match status.to_ascii_uppercase().as_str() {
        "COMPLETED" | "CANCELLED" => Some(ColumnKind::Done),
        "IN-PROCESS" => Some(ColumnKind::Next),
        "NEEDS-ACTION" => Some(ColumnKind::Inbox),
        _ => None,
    }
}

fn priority_out(priority: i64) -> u8 {
    match priority {
        3.. => 1,
        2 => 5,
        1 => 9,
        _ => 0,
    }
}

fn priority_in(value: i64) -> i64 {
    match value {
        1..=4 => 3,
        5 => 2,
        6..=9 => 1,
        _ => 0,
    }
}

fn stamp(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or_default()
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Fold a line to 75 octets (RFC 5545 3.1), never inside a character.
fn fold(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + line.len() / 70 * 3);
    let mut width = 0;
    for ch in line.chars() {
        let size = ch.len_utf8();
        if width + size > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(ch);
        width += size;
    }
    out
}

fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = raw.strip_prefix([' ', '\t'])
            && let Some(last) = lines.last_mut()
        {
            last.push_str(rest);
        } else {
            lines.push(raw.to_owned());
        }
    }
    lines
}

/// The property lines of the VTODO this app writes (no BEGIN/END).
fn body_lines(todo: &VTodo) -> Vec<String> {
    let mut lines = vec![
        format!("UID:{}", escape(&todo.uid)),
        format!("DTSTAMP:{}", stamp(todo.last_modified.unwrap_or_default())),
        format!("SUMMARY:{}", escape(&todo.summary)),
    ];
    if !todo.description.is_empty() {
        lines.push(format!("DESCRIPTION:{}", escape(&todo.description)));
    }
    if let Some(ms) = todo.start {
        lines.push(format!("DTSTART:{}", stamp(ms)));
    }
    if let Some(ms) = todo.due {
        lines.push(format!("DUE:{}", stamp(ms)));
    }
    if let Some(ms) = todo.completed {
        lines.push(format!("COMPLETED:{}", stamp(ms)));
    }
    if todo.priority > 0 {
        lines.push(format!("PRIORITY:{}", priority_out(todo.priority)));
    }
    if let Some(percent) = todo.percent {
        lines.push(format!("PERCENT-COMPLETE:{}", percent.clamp(0, 100)));
    }
    lines.push(format!(
        "STATUS:{}",
        status_of(todo.column, todo.completed.is_some())
    ));
    if !todo.categories.is_empty() {
        let names: Vec<String> = todo.categories.iter().map(|name| escape(name)).collect();
        lines.push(format!("CATEGORIES:{}", names.join(",")));
    }
    if let Some(ms) = todo.last_modified {
        lines.push(format!("LAST-MODIFIED:{}", stamp(ms)));
    }
    if let Some(column) = todo.column {
        lines.push(format!("X-RUSTMAIL-COLUMN:{}", column.as_str()));
    }
    if let Some(context) = todo.context.as_deref().filter(|c| !c.is_empty()) {
        lines.push(format!("X-RUSTMAIL-CONTEXT:{}", escape(context)));
    }
    if let Some(email) = todo.assignee_email.as_deref().filter(|c| !c.is_empty()) {
        lines.push(format!("X-RUSTMAIL-ASSIGNEE:{}", escape(email)));
        if let Some(name) = todo.assignee_name.as_deref().filter(|c| !c.is_empty()) {
            lines.push(format!("X-RUSTMAIL-ASSIGNEE-NAME:{}", escape(name)));
        }
    }
    if let Some(ms) = todo.follow_up {
        lines.push(format!("X-RUSTMAIL-FOLLOWUP:{}", stamp(ms)));
    }
    if todo.move_back {
        lines.push("X-RUSTMAIL-MOVE-BACK:1".to_owned());
    }
    for uid in &todo.depends {
        lines.push(format!("RELATED-TO;RELTYPE=DEPENDS-ON:{}", escape(uid)));
    }
    for uid in &todo.blocks {
        lines.push(format!("X-RUSTMAIL-BLOCKS:{}", escape(uid)));
    }
    for (done, text) in &todo.checklist {
        let mark = if *done { "x" } else { " " };
        lines.push(format!("X-RUSTMAIL-CHECKLIST:[{mark}] {}", escape(text)));
    }
    for id in &todo.mail_ids {
        lines.push(format!("X-RUSTMAIL-MAIL:{}", escape(id)));
    }
    lines
}

fn join_folded(lines: Vec<String>) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&fold(&line));
        out.push_str("\r\n");
    }
    out
}

/// The calendar text of one task, ready for a `PUT`.
pub fn render(todo: &VTodo, product: &str) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{}", escape(product)),
        "BEGIN:VTODO".to_owned(),
    ];
    lines.extend(body_lines(todo));
    lines.push("END:VTODO".to_owned());
    lines.push("END:VCALENDAR".to_owned());
    join_folded(lines)
}

/// Largest server copy that is merged into (bigger ones are replaced).
const MAX_MERGE_BASE: usize = 256 * 1024;

fn property_name(line: &str) -> String {
    let end = line.find([':', ';']).unwrap_or(line.len());
    line[..end].to_ascii_uppercase()
}

fn property_params_value(line: &str) -> Option<(&str, &str)> {
    let (head, value) = line.split_once(':')?;
    let params = head.split_once(';').map_or("", |(_, p)| p);
    Some((params, value))
}

/// Like [`render`], but written into `base`, the calendar text the server
/// last held for this task: every property this app does not manage
/// (`VALARM` and other sub-components, `LOCATION`, `URL`, `RRULE`, `RDATE`,
/// `EXDATE`, `RELATED-TO` of other kinds, `ATTACH`, `SEQUENCE`, other `X-`
/// lines, time zone definitions, other VTODOs of the file) stays as it was. A
/// start, due or completion time that did not change keeps its original line
/// (its zone or date-only form), and so does an equivalent `PRIORITY` or
/// `STATUS`. With no usable `base` this is [`render`].
pub fn render_merged(todo: &VTodo, product: &str, base: Option<&str>) -> String {
    let Some(base) = base.filter(|b| b.len() <= MAX_MERGE_BASE) else {
        return render(todo, product);
    };
    let lines = unfold(base);
    let zones = ZoneTable::from_ics(base);
    let begins = lines
        .iter()
        .position(|l| l.eq_ignore_ascii_case("BEGIN:VTODO"));
    let Some(begin) = begins else {
        return render(todo, product);
    };

    // Pass 1: which original lines of the first VTODO stay as they are.
    let mut depth = 0usize;
    let mut end = None;
    let mut keep_original: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, line) in lines.iter().enumerate().skip(begin + 1) {
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("BEGIN:") {
            depth += 1;
            continue;
        }
        if upper.starts_with("END:") {
            if depth == 0 {
                end = Some(i);
                break;
            }
            depth -= 1;
            continue;
        }
        if depth > 0 {
            continue;
        }
        let name = property_name(line);
        let Some((params, value)) = property_params_value(line) else {
            continue;
        };
        let same = match name.as_str() {
            "DTSTART" => todo.start.is_some() && parse_time(params, value, &zones) == todo.start,
            "DUE" => todo.due.is_some() && parse_time(params, value, &zones) == todo.due,
            "COMPLETED" => {
                todo.completed.is_some() && parse_time(params, value, &zones) == todo.completed
            }
            "PRIORITY" => {
                todo.priority > 0
                    && priority_in(value.trim().parse::<i64>().unwrap_or(0)) == todo.priority
            }
            "STATUS" => {
                let ours = status_of(todo.column, todo.completed.is_some());
                column_of_status(value.trim()).is_some()
                    && column_of_status(value.trim()) == column_of_status(ours)
            }
            _ => false,
        };
        if same {
            keep_original.insert(name);
        }
    }
    let Some(end) = end else {
        return render(todo, product);
    };

    let generated: Vec<String> = body_lines(todo)
        .into_iter()
        .filter(|line| {
            let name = property_name(line);
            // A kept original replaces the generated one (except STATUS lines
            // are also kept as the original).
            !keep_original.contains(&name)
        })
        .collect();
    let writes_due = todo.due.is_some() && !keep_original.contains("DUE");

    let mut out: Vec<String> = Vec::with_capacity(lines.len() + generated.len());
    let mut depth = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        if i <= begin || i > end {
            out.push(line.clone());
            continue;
        }
        if i == end {
            out.extend(generated.iter().cloned());
            out.push(line.clone());
            continue;
        }
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("BEGIN:") {
            depth += 1;
            out.push(line.clone());
            continue;
        }
        if upper.starts_with("END:") {
            depth = depth.saturating_sub(1);
            out.push(line.clone());
            continue;
        }
        if depth > 0 {
            out.push(line.clone());
            continue;
        }
        let name = property_name(line);
        let managed = match name.as_str() {
            "UID" | "DTSTAMP" | "SUMMARY" | "DESCRIPTION" | "CATEGORIES" | "LAST-MODIFIED" => true,
            "DTSTART" | "DUE" | "COMPLETED" | "PRIORITY" | "STATUS" => {
                !keep_original.contains(&name)
            }
            "PERCENT-COMPLETE" => true,
            "DURATION" => writes_due,
            "RELATED-TO" => property_params_value(line)
                .is_some_and(|(params, _)| params.to_ascii_uppercase().contains("DEPENDS-ON")),
            n => n.starts_with("X-RUSTMAIL-"),
        };
        if !managed {
            out.push(line.clone());
        }
    }
    join_folded(out)
}

/// The server copy `base` moved on to the next date of its repeat rule, for a
/// task finished here: a task does not repeat on this side, so completing it
/// would otherwise end the series on the server. `None` when it has no rule or
/// no date to repeat from, or when this was its last time.
///
/// Dates are moved as written (same zone, same date-only form), so a series
/// keeps its time of day.
pub fn next_round(base: &str) -> Option<String> {
    /// The wall-clock time of a value, and how it was written.
    fn wall(value: &str) -> Option<(NaiveDateTime, &'static str, bool)> {
        let value = value.trim();
        if !value.contains('T') {
            let date = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
            return Some((date.and_hms_opt(0, 0, 0)?, "%Y%m%d", false));
        }
        let (text, utc) = value
            .strip_suffix('Z')
            .map_or((value, false), |text| (text, true));
        let time = NaiveDateTime::parse_from_str(text, "%Y%m%dT%H%M%S").ok()?;
        Some((time, "%Y%m%dT%H%M%S", utc))
    }

    let mut lines: Vec<String> = unfold(base).into_iter().filter(|l| !l.is_empty()).collect();
    let begin = lines
        .iter()
        .position(|l| l.eq_ignore_ascii_case("BEGIN:VTODO"))?;
    // The task's own lines: not those of an alarm inside it.
    let mut own = Vec::new();
    let mut depth = 0usize;
    for (at, line) in lines.iter().enumerate().skip(begin + 1) {
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("BEGIN:") {
            depth += 1;
        } else if upper.starts_with("END:") {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if depth == 0 {
            own.push((at, property_name(line)));
        }
    }
    // One changed date of a series is not the series.
    if own.iter().any(|(_, name)| name == "RECURRENCE-ID") {
        return None;
    }
    let value_of = |at: usize| property_params_value(&lines[at]).map(|(_, value)| value);
    let find = |wanted: &str| {
        own.iter()
            .find(|(_, name)| name == wanted)
            .map(|(at, _)| *at)
    };
    let rule_at = find("RRULE")?;
    let rule = value_of(rule_at)?.trim().to_owned();
    let (anchor, format, _) = wall(value_of(find("DTSTART").or_else(|| find("DUE"))?)?)?;
    let skipped: Vec<NaiveDateTime> = own
        .iter()
        .filter(|(_, name)| name == "EXDATE")
        .filter_map(|(at, _)| value_of(*at))
        .flat_map(|value| value.split(','))
        .filter_map(|value| wall(value).map(|(time, ..)| time))
        .collect();
    let from = anchor.and_utc().timestamp_millis();
    const CENTURY: i64 = 100 * 366 * 86_400_000;
    // Wall-clock times are expanded as UTC, which has no clock changes.
    let later = crate::caldav::rrule::expand_in_zone(
        &rule,
        from,
        0,
        !format.contains('T'),
        None,
        from,
        from.saturating_add(CENTURY),
        Some("UTC"),
    )?;
    let (passed, next) = later
        .iter()
        .filter_map(|o| DateTime::<Utc>::from_timestamp_millis(o.start))
        .map(|time| time.naive_utc())
        .enumerate()
        .find(|(_, time)| !skipped.contains(time))?;
    let delta = next - anchor;

    for (at, name) in &own {
        if name != "DTSTART" && name != "DUE" {
            continue;
        }
        let line = &lines[*at];
        let (head, value) = line.split_once(':')?;
        let (time, format, utc) = wall(value)?;
        let moved = (time + delta).format(format);
        lines[*at] = format!("{head}:{moved}{}", if utc { "Z" } else { "" });
    }
    // The rounds gone by no longer count against a COUNT.
    let parts: Vec<String> = rule
        .split(';')
        .map(|part| match part.split_once('=') {
            Some((key, count)) if key.eq_ignore_ascii_case("COUNT") => {
                count.parse::<usize>().map_or_else(
                    |_| part.to_owned(),
                    |count| format!("COUNT={}", count.saturating_sub(passed + 1)),
                )
            }
            _ => part.to_owned(),
        })
        .collect();
    lines[rule_at] = format!("RRULE:{}", parts.join(";"));
    Some(join_folded(lines))
}

fn tzid_of(params: &str) -> Option<&str> {
    params.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("TZID")
            .then(|| value.trim().trim_matches('"'))
    })
}

fn parse_time(params: &str, value: &str, zones: &ZoneTable) -> Option<i64> {
    let value = value.trim();
    if params.to_ascii_uppercase().contains("VALUE=DATE") && !value.contains('T') {
        let date = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    if let Some(utc) = value.strip_suffix('Z') {
        let naive = NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%S").ok()?;
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).timestamp_millis());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S") {
        // A zone the object or the built-in table knows; otherwise UTC.
        if let Some(ms) = tzid_of(params).and_then(|zone| zones.to_utc_ms(value, zone)) {
            return Some(ms);
        }
        return Some(naive.and_utc().timestamp_millis());
    }
    let date = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

fn split_categories(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                current.push('\\');
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ',' => out.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    out.push(current);
    out.into_iter()
        .map(|name| unescape(&name).trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

const MAX_TEXT: usize = 64 * 1024;
const MAX_ITEMS: usize = 500;

/// Read the first VTODO of a calendar object. Properties this app does not
/// know are skipped; a calendar with no VTODO or no UID is refused. Sub-
/// components (alarms) are ignored.
pub fn parse(text: &str) -> Result<VTodo> {
    if text.len() > 4 * 1024 * 1024 {
        return Err(CoreError::Other("the task file is too large".into()));
    }
    let zones = ZoneTable::from_ics(text);
    let mut todo = VTodo::default();
    let mut inside = false;
    let mut depth = 0usize;
    let mut found = false;
    let mut status_column = None;
    for line in unfold(text) {
        let upper = line.to_ascii_uppercase();
        if upper == "BEGIN:VTODO" && !found {
            inside = true;
            found = true;
            continue;
        }
        if inside && upper.starts_with("BEGIN:") {
            depth += 1;
            continue;
        }
        if inside && upper == "END:VTODO" && depth == 0 {
            inside = false;
            continue;
        }
        if inside && upper.starts_with("END:") {
            depth = depth.saturating_sub(1);
            continue;
        }
        if !inside || depth > 0 {
            continue;
        }
        let Some((head, value)) = line.split_once(':') else {
            continue;
        };
        let (name, params) = head.split_once(';').unwrap_or((head, ""));
        let name = name.to_ascii_uppercase();
        if name.starts_with("X-RUSTMAIL-") {
            todo.has_extensions = true;
        }
        let cap = |text: String| -> String { text.chars().take(MAX_TEXT).collect() };
        match name.as_str() {
            "UID" => todo.uid = unescape(value).trim().to_owned(),
            "SUMMARY" => todo.summary = cap(unescape(value)),
            "DESCRIPTION" => todo.description = cap(unescape(value)),
            "DTSTART" => todo.start = parse_time(params, value, &zones),
            "DUE" => todo.due = parse_time(params, value, &zones),
            "COMPLETED" => todo.completed = parse_time(params, value, &zones),
            "LAST-MODIFIED" => todo.last_modified = parse_time(params, value, &zones),
            "PRIORITY" => {
                todo.priority = priority_in(value.trim().parse::<i64>().unwrap_or(0));
            }
            "PERCENT-COMPLETE" => {
                todo.percent = value.trim().parse::<i64>().ok().map(|p| p.clamp(0, 100));
            }
            "STATUS" => status_column = column_of_status(value.trim()),
            "CATEGORIES" => {
                for name in split_categories(value) {
                    if todo.categories.len() < MAX_ITEMS && !todo.categories.contains(&name) {
                        todo.categories.push(name);
                    }
                }
            }
            "RRULE" | "RDATE" => todo.repeats = true,
            "X-RUSTMAIL-COLUMN" => todo.column = ColumnKind::parse(value.trim()),
            "X-RUSTMAIL-CONTEXT" => {
                let name = unescape(value).trim().to_owned();
                todo.context = (!name.is_empty()).then(|| name.chars().take(200).collect());
            }
            "X-RUSTMAIL-ASSIGNEE" => {
                let email = unescape(value).trim().to_owned();
                todo.assignee_email =
                    (!email.is_empty()).then(|| email.chars().take(320).collect());
            }
            "X-RUSTMAIL-ASSIGNEE-NAME" => {
                let name = unescape(value).trim().to_owned();
                todo.assignee_name = (!name.is_empty()).then(|| name.chars().take(200).collect());
            }
            "X-RUSTMAIL-FOLLOWUP" => todo.follow_up = parse_time(params, value, &zones),
            "X-RUSTMAIL-MOVE-BACK" => todo.move_back = value.trim() == "1",
            "X-RUSTMAIL-BLOCKS" if todo.blocks.len() < MAX_ITEMS => {
                let uid = unescape(value).trim().to_owned();
                if !uid.is_empty() && !todo.blocks.contains(&uid) {
                    todo.blocks.push(uid);
                }
            }
            "RELATED-TO"
                if todo.depends.len() < MAX_ITEMS
                    && params.to_ascii_uppercase().contains("RELTYPE=DEPENDS-ON") =>
            {
                let uid = unescape(value).trim().to_owned();
                if !uid.is_empty() && !todo.depends.contains(&uid) {
                    todo.depends.push(uid);
                }
            }
            "X-RUSTMAIL-CHECKLIST" if todo.checklist.len() < MAX_ITEMS => {
                let value = unescape(value);
                let (done, rest) = if let Some(rest) = value.strip_prefix("[x] ") {
                    (true, rest)
                } else if let Some(rest) = value.strip_prefix("[ ] ") {
                    (false, rest)
                } else {
                    (false, value.as_str())
                };
                todo.checklist.push((done, cap(rest.to_owned())));
            }
            "X-RUSTMAIL-MAIL" if todo.mail_ids.len() < MAX_ITEMS => {
                let id = unescape(value).trim().to_owned();
                if !id.is_empty() {
                    todo.mail_ids.push(id);
                }
            }
            _ => {}
        }
    }
    if !found {
        return Err(CoreError::Other("the calendar object has no task".into()));
    }
    if todo.uid.is_empty() {
        return Err(CoreError::Other("the task has no UID".into()));
    }
    if todo.column.is_none() {
        todo.column = status_column;
    }
    if text.len() <= MAX_MERGE_BASE {
        todo.raw = Some(text.to_owned());
    }
    Ok(todo)
}

/// Which copy of a task changed on both sides is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Winner {
    Local,
    Remote,
}

/// The conflict policy (decided in `tasks/mod.rs`, applied here as the
/// whole-task form of it): the copy changed last wins, a tie goes to the local
/// copy so the next push makes the two equal, and an edit beats a delete that
/// came before it. `None` means the copy is gone on that side.
pub fn resolve(
    local_updated_at: Option<i64>,
    local_deleted_at: Option<i64>,
    remote_last_modified: Option<i64>,
    remote_deleted: bool,
) -> Winner {
    let local = local_deleted_at.or(local_updated_at).unwrap_or(0);
    // A server copy with no LAST-MODIFIED is older than any local change.
    let remote = if remote_deleted {
        i64::MAX
    } else {
        remote_last_modified.unwrap_or(0)
    };
    if remote_deleted {
        // The delete happened at an unknown time; the local edit wins only if
        // the caller knows of an edit that is newer than the last sync, which
        // it expresses by passing the delete's time as `remote_last_modified`.
        return match remote_last_modified {
            Some(deleted_at)
                if local_deleted_at.is_none() && local_updated_at.unwrap_or(0) > deleted_at =>
            {
                Winner::Local
            }
            _ => Winner::Remote,
        };
    }
    if remote > local {
        Winner::Remote
    } else {
        Winner::Local
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::TaskSource;

    fn task() -> Task {
        Task {
            id: 1,
            uid: "u-1".into(),
            project_id: 1,
            column_id: 2,
            title: "Buy; milk, bread".into(),
            description: "Line one\nLine two \\ done".into(),
            due_at: Some(1_700_000_000_000),
            start_at: Some(1_699_000_000_000),
            priority: 3,
            context_id: None,
            assignee_email: None,
            assignee_name: None,
            position: "a".into(),
            completed_at: None,
            source: TaskSource::Manual,
            created_at: 1,
            updated_at: 1_700_000_100_000,
            label_ids: vec![],
            checklist_total: 0,
            checklist_done: 0,
            link_count: 0,
            move_back_on_reply: false,
            follow_up_at: None,
            quick_capture: false,
            percent: Some(40),
        }
    }

    #[test]
    fn a_task_survives_the_trip_through_calendar_text() {
        let todo = VTodo::from_task(
            &task(),
            ColumnKind::Next,
            &["Home, urgent".to_owned(), "Errands".to_owned()],
            &[(true, "Milk".to_owned()), (false, "Bread; rye".to_owned())],
            &["<abc@example.org>".to_owned()],
        );
        let text = render(&todo, "-//Rustmail//Tasks//EN");
        assert!(text.contains("STATUS:IN-PROCESS"), "{text}");
        assert!(text.contains("PRIORITY:1"), "{text}");
        assert!(text.contains("DUE:20231114T221320Z"), "{text}");
        assert!(text.lines().all(|line| line.len() <= 75), "{text}");
        let back = parse(&text).unwrap();
        assert_eq!(VTodo { raw: None, ..back }, todo);
    }

    #[test]
    fn long_lines_fold_and_unfold_without_breaking_a_character() {
        let mut t = task();
        t.title = "é".repeat(120);
        let todo = VTodo::from_task(&t, ColumnKind::Inbox, &[], &[], &[]);
        let text = render(&todo, "x");
        assert!(text.contains("\r\n "), "folded");
        assert_eq!(parse(&text).unwrap().summary, t.title);
    }

    #[test]
    fn a_server_task_without_our_extensions_maps_by_status_and_priority() {
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:srv-9\r\nSUMMARY:Call\r\nDUE;VALUE=DATE:20240105\r\nPRIORITY:7\r\nSTATUS:COMPLETED\r\nCOMPLETED:20240104T101500Z\r\nCATEGORIES:Work,Phone\r\nBEGIN:VALARM\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let todo = parse(text).unwrap();
        assert_eq!(todo.uid, "srv-9");
        assert_eq!(todo.priority, 1);
        assert_eq!(todo.column, Some(ColumnKind::Done));
        assert_eq!(todo.categories, ["Work", "Phone"]);
        assert_eq!(todo.due, Some(1_704_412_800_000));
        assert_eq!(todo.completed, Some(1_704_363_300_000));
        // The alarm's TRIGGER is not read as a task property.
        assert_eq!(todo.summary, "Call");
        // Nothing of ours came back, so a checklist must not be wiped by it.
        assert!(!todo.has_extensions);
        assert!(!todo.repeats);
    }

    #[test]
    fn priorities_map_both_ways() {
        for (ours, theirs) in [(3, 1), (2, 5), (1, 9)] {
            assert_eq!(priority_out(ours), theirs);
            assert_eq!(priority_in(i64::from(theirs)), ours);
        }
        assert_eq!(priority_out(0), 0);
        assert_eq!(priority_in(0), 0);
        assert_eq!(priority_in(4), 3);
    }

    #[test]
    fn a_calendar_without_a_task_or_uid_is_refused() {
        assert!(
            parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\nEND:VEVENT\r\nEND:VCALENDAR")
                .is_err()
        );
        assert!(
            parse("BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nSUMMARY:x\r\nEND:VTODO\r\nEND:VCALENDAR")
                .is_err()
        );
    }

    #[test]
    fn the_copy_changed_last_wins_and_a_tie_goes_to_the_local_copy() {
        assert_eq!(resolve(Some(10), None, Some(20), false), Winner::Remote);
        assert_eq!(resolve(Some(30), None, Some(20), false), Winner::Local);
        assert_eq!(resolve(Some(20), None, Some(20), false), Winner::Local);
        // A server copy with no LAST-MODIFIED never beats a local change.
        assert_eq!(resolve(Some(1), None, None, false), Winner::Local);
        // A local delete is a change made at its own time.
        assert_eq!(resolve(Some(10), Some(40), Some(30), false), Winner::Local);
        assert_eq!(resolve(Some(10), Some(25), Some(30), false), Winner::Remote);
    }

    #[test]
    fn an_edit_made_after_a_server_delete_beats_the_delete() {
        // The server deleted the task at 20; a local edit at 30 keeps it.
        assert_eq!(resolve(Some(30), None, Some(20), true), Winner::Local);
        assert_eq!(resolve(Some(10), None, Some(20), true), Winner::Remote);
        // No time known for the delete: the delete wins.
        assert_eq!(resolve(Some(30), None, None, true), Winner::Remote);
    }

    fn due_of(lines: &str) -> Option<i64> {
        let text = format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:z\r\n{lines}\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
        );
        parse(&text).unwrap().due
    }

    fn utc(text: &str) -> i64 {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    #[test]
    fn a_time_in_a_named_zone_is_converted_from_that_zone() {
        // Madrid is UTC+1 in winter and UTC+2 in summer.
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20260115T120000"),
            Some(utc("2026-01-15T11:00:00"))
        );
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20260715T120000"),
            Some(utc("2026-07-15T10:00:00"))
        );
        // A Windows name and a quoted value mean the same.
        assert_eq!(
            due_of("DUE;TZID=\"Romance Standard Time\":20260715T120000"),
            Some(utc("2026-07-15T10:00:00"))
        );
        // A UTC time ignores any zone written beside it.
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20260715T120000Z"),
            Some(utc("2026-07-15T12:00:00"))
        );
    }

    #[test]
    fn the_hours_around_the_spring_change_use_the_right_offset() {
        // Summer time began on Sunday 2026-03-29 at 01:00 UTC.
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20260328T235900"),
            Some(utc("2026-03-28T22:59:00"))
        );
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20260329T030000"),
            Some(utc("2026-03-29T01:00:00"))
        );
        // The day before the autumn change (2026-10-25) is still +2, the day
        // after it is +1.
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20261024T120000"),
            Some(utc("2026-10-24T10:00:00"))
        );
        assert_eq!(
            due_of("DUE;TZID=Europe/Madrid:20261026T120000"),
            Some(utc("2026-10-26T11:00:00"))
        );
    }

    #[test]
    fn the_objects_own_vtimezone_wins_and_an_unknown_zone_reads_as_utc() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:Office\r\nBEGIN:STANDARD\r\nDTSTART:16010101T000000\r\nTZOFFSETFROM:+0300\r\nTZOFFSETTO:+0300\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nBEGIN:VTODO\r\nUID:z\r\nDUE;TZID=Office:20260610T090000\r\nDTSTART;TZID=Nowhere/Land:20260610T090000\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let todo = parse(text).unwrap();
        assert_eq!(todo.due, Some(utc("2026-06-10T06:00:00")));
        // A zone nobody knows is taken as UTC (documented limit).
        assert_eq!(todo.start, Some(utc("2026-06-10T09:00:00")));
    }

    #[test]
    fn a_repeating_task_is_marked_as_repeating() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:r\r\nSUMMARY:Water plants\r\nRRULE:FREQ=WEEKLY\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        assert!(parse(text).unwrap().repeats);
    }

    #[test]
    fn a_merge_keeps_unknown_lines_and_other_components_and_replaces_ours() {
        let base = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:u-1\r\nSUMMARY:Old\r\n\
            LOCATION:Here\r\nDURATION:PT2H\r\nRRULE:FREQ=DAILY\r\nRELATED-TO;RELTYPE=DEPENDS-ON:x\r\n\
            RELATED-TO;RELTYPE=PARENT:p\r\nX-RUSTMAIL-CONTEXT:old\r\nBEGIN:VALARM\r\nSUMMARY:alarm\r\nEND:VALARM\r\n\
            END:VTODO\r\nEND:VCALENDAR\r\n";
        let mut todo = VTodo::from_task(&task(), ColumnKind::Inbox, &[], &[], &[]);
        todo.depends = vec!["y".into()];
        let text = render_merged(&todo, "p", Some(base));
        for kept in [
            "LOCATION:Here",
            "RRULE:FREQ=DAILY",
            "RELTYPE=PARENT:p",
            "BEGIN:VALARM",
            "SUMMARY:alarm",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        // Ours are replaced (one SUMMARY of the task, one DEPENDS-ON), and a
        // due time replaces DURATION.
        assert!(text.contains("SUMMARY:Buy\\; milk\\, bread"), "{text}");
        assert!(
            !text.contains("SUMMARY:Old") && !text.contains("DEPENDS-ON:x"),
            "{text}"
        );
        assert!(
            text.contains("DEPENDS-ON:y") && !text.contains("DURATION"),
            "{text}"
        );
        assert!(!text.contains("X-RUSTMAIL-CONTEXT:old"), "{text}");
        let back = parse(&text).unwrap();
        assert!(back.repeats);
        assert_eq!(back.summary, task().title);
        // No usable base: a fresh object.
        assert_eq!(render_merged(&todo, "p", Some("junk")), render(&todo, "p"));
        assert_eq!(render_merged(&todo, "p", None), render(&todo, "p"));
    }
}
