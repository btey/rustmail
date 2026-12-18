//! Events from an iCalendar (`.ics`) file, for files that arrive from outside
//! (for example from another qube): each event becomes a local event of one
//! account. Nothing is emailed (no attendees are passed on), so importing a
//! file never sends an invitation.

use crate::Core;
use crate::error::{CoreError, Result};
use crate::models::CreateEventArgs;

/// Largest file read.
pub const MAX_CALENDAR_FILE_BYTES: usize = 5 * 1024 * 1024;
/// Most events taken from one file.
pub const MAX_CALENDAR_EVENTS: usize = 500;

/// What an import did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CalendarImportSummary {
    pub added: usize,
    /// Already in the calendar (same title and start); left as they are.
    pub skipped: usize,
    /// Cancelled events, changes to one occurrence of a series, and events
    /// without a start time: not imported.
    pub invalid: usize,
    /// Events left unread after the limit.
    pub over_limit: usize,
}

impl Core {
    /// Add the events of an `.ics` text to the calendar of `account_id`. An
    /// event with the same title and start time as one already there is
    /// skipped, so importing a file twice adds nothing.
    pub async fn import_calendar_file(
        &self,
        account_id: i64,
        text: &str,
    ) -> Result<CalendarImportSummary> {
        if text.len() > MAX_CALENDAR_FILE_BYTES {
            return Err(CoreError::Other("The file is larger than 5 MB".into()));
        }
        let mut summary = CalendarImportSummary::default();
        for event in crate::calendar::parse_ics(text) {
            let cancelled = event.method.as_deref() == Some("CANCEL")
                || event
                    .status
                    .as_deref()
                    .is_some_and(|status| status.eq_ignore_ascii_case("CANCELLED"));
            if cancelled || event.recurrence_id_ms.is_some() || event.starts_at_ms <= 0 {
                summary.invalid += 1;
                continue;
            }
            if summary.added + summary.skipped >= MAX_CALENDAR_EVENTS {
                summary.over_limit += 1;
                continue;
            }
            let title = event
                .summary
                .clone()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| "(no title)".to_owned());
            let exists = self
                .list_events(event.starts_at_ms, event.starts_at_ms + 1)
                .await?
                .into_iter()
                .any(|known| {
                    known.starts_at == event.starts_at_ms
                        && known.summary.as_deref() == Some(title.as_str())
                });
            if exists {
                summary.skipped += 1;
                continue;
            }
            let day = 24 * 60 * 60 * 1000;
            let ends_at = event
                .ends_at_ms
                .filter(|end| *end > event.starts_at_ms)
                .unwrap_or(if event.all_day {
                    event.starts_at_ms + day
                } else {
                    event.starts_at_ms + 60 * 60 * 1000
                });
            let created = self
                .create_event(CreateEventArgs {
                    account_id,
                    calendar_id: None,
                    summary: title,
                    description: event.description.clone(),
                    location: event.location.clone(),
                    join_url: event.join_url.clone(),
                    starts_at: event.starts_at_ms,
                    ends_at,
                    all_day: event.all_day,
                    attendees: Vec::new(),
                })
                .await?;
            if let Some(rule) = event.rrule.clone() {
                self.set_event_recurrence(created.id, Some(rule)).await?;
            }
            if let Some(minutes) = event.reminder_minutes {
                self.set_event_reminder(created.id, Some(minutes)).await?;
            }
            summary.added += 1;
        }
        Ok(summary)
    }
}
