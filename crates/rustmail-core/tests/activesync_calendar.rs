//! Calendars of an ActiveSync account against the in-process fake server:
//! calendar folders, reading (windows, changes, deletions, a lost key, time
//! zones and summer time, all-day dates, series with a cancelled and a moved
//! date, attendees), sending (a new event with a stable client id, a change,
//! a deletion, a conflict, an item that is gone, a failed request) and
//! meeting answers. Nothing here contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use chrono::{TimeZone, Utc};
use eas_server::eas_server_calendar::{event, with_field, with_node};
use eas_server::{EasServer, Folder};
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::wbxml::Node;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::db::repo;
use rustmail_core::events::CoreEvent;
use rustmail_core::models::{
    Address, CalendarEvent, CreateEventArgs, RsvpEventArgs, SecretString, UpdateEventArgs,
};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const CALENDAR: &str = "9";
const DAY_MS: i64 = 86_400_000;

async fn start(temp: &Path) -> Core {
    Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.join("credentials.json"),
        )),
    )
    .await
    .unwrap()
}

fn args(server: &EasServer) -> AddActiveSyncAccountArgs {
    AddActiveSyncAccountArgs {
        email: "ann@example.org".into(),
        display_name: Some("Ann".into()),
        username: "ann".into(),
        password: SecretString::new("secret"),
        activesync: ActiveSyncSettings {
            server: server.base(),
            ..Default::default()
        },
        accept_invalid_certs: false,
        trusted_certificate_pem: String::new(),
        client_certificate_pem: String::new(),
        client_key_pem: SecretString::default(),
        proxy: None,
    }
}

/// Wait until `check` holds, asking the calendar task to run now and then.
async fn wait_for<F, Fut>(core: &Core, account_id: i64, what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for attempt in 0..150 {
        if check().await {
            return;
        }
        if attempt % 5 == 0 {
            core.calendar_sync_now(Some(account_id)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let config = core
        .calendar_db
        .read(move |conn| repo::caldav::get_config(conn, account_id))
        .await
        .unwrap();
    panic!("gave up waiting for: {what}; link: {config:?}");
}

/// A core with one account whose first calendar cycle has finished.
async fn account(temp: &Path, server: &EasServer) -> (Core, i64) {
    let core = start(temp).await;
    let account = core.add_activesync_account(args(server)).await.unwrap();
    let id = account.id;
    wait_for(&core, id, "the first calendar read", || async {
        core.list_calendars(Some(id))
            .await
            .unwrap()
            .iter()
            .any(|calendar| calendar.last_synced_at.is_some())
    })
    .await;
    (core, id)
}

async fn stored(core: &Core, account_id: i64) -> Vec<CalendarEvent> {
    core.calendar_db
        .read(move |conn| {
            let mut out = Vec::new();
            let mut statement = conn.prepare(
                "SELECT id FROM calendar_events WHERE account_id = ?1 ORDER BY starts_at",
            )?;
            let ids: Vec<i64> = statement
                .query_map([account_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in ids {
                out.extend(repo::calendar::get(conn, id)?);
            }
            Ok(out)
        })
        .await
        .unwrap()
}

async fn titled(core: &Core, account_id: i64, title: &str) -> Option<CalendarEvent> {
    stored(core, account_id)
        .await
        .into_iter()
        .find(|event| event.summary.as_deref() == Some(title))
}

async fn row(core: &Core, event_id: i64) -> repo::calendar::SyncRow {
    core.calendar_db
        .read(move |conn| repo::calendar::sync_row_for(conn, event_id))
        .await
        .unwrap()
        .unwrap()
}

/// `20261201T090000Z` for a UTC instant.
fn eas(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .unwrap()
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

fn tomorrow_at(hour: i64) -> i64 {
    let midnight = Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap();
    midnight.and_utc().timestamp_millis() + DAY_MS + hour * 3_600_000
}

fn berlin() -> String {
    // The structure Exchange sends for Central European time.
    use base64::Engine;
    let mut bytes = Vec::with_capacity(172);
    let name = |text: &str| {
        let mut out = Vec::new();
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.resize(64, 0);
        out
    };
    let date = |month: u16, week: u16, hour: u16| {
        let mut out = Vec::new();
        for value in [0u16, month, 0, week, hour, 0, 0, 0] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    };
    bytes.extend_from_slice(&(-60i32).to_le_bytes());
    bytes.extend(name("W. Europe Standard Time"));
    bytes.extend(date(10, 5, 3));
    bytes.extend_from_slice(&0i32.to_le_bytes());
    bytes.extend(name("W. Europe Daylight Time"));
    bytes.extend(date(3, 5, 2));
    bytes.extend_from_slice(&(-60i32).to_le_bytes());
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A zone without summer time, `bias` minutes behind UTC (Windows sign).
fn fixed_zone(bias: i32) -> String {
    use base64::Engine;
    let mut bytes = Vec::with_capacity(172);
    bytes.extend_from_slice(&bias.to_le_bytes());
    bytes.resize(172, 0);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn attendee(email: &str, name: &str, status: &str) -> Node {
    Node::el("Calendar", "Attendee")
        .with(Node::text("Calendar", "AttendeeEmail", email))
        .with(Node::text("Calendar", "AttendeeName", name))
        .with(Node::text("Calendar", "AttendeeStatus", status))
        .with(Node::text("Calendar", "AttendeeType", "1"))
}

fn weekly(interval: &str, days: &str, count: &str) -> Node {
    Node::el("Calendar", "Recurrence")
        .with(Node::text("Calendar", "Type", "1"))
        .with(Node::text("Calendar", "Interval", interval))
        .with(Node::text("Calendar", "DayOfWeek", days))
        .with(Node::text("Calendar", "Occurrences", count))
}

fn create_args(account_id: i64, title: &str, start: i64) -> CreateEventArgs {
    CreateEventArgs {
        account_id,
        calendar_id: None,
        summary: title.into(),
        description: Some("Agenda".into()),
        location: Some("Room 4".into()),
        join_url: None,
        starts_at: start,
        ends_at: start + 3_600_000,
        all_day: false,
        attendees: Vec::new(),
    }
}

// ---------------------------------------------------------------- folders

#[tokio::test]
async fn calendar_folders_become_the_accounts_calendars() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    server
        .state()
        .folders
        .push(Folder::new("20", "0", "Team", 13));
    let (core, id) = account(temp.path(), &server).await;
    let calendars = core.list_calendars(Some(id)).await.unwrap();
    let names: Vec<_> = calendars
        .iter()
        .map(|c| c.display_name.clone().unwrap_or_default())
        .collect();
    assert_eq!(calendars.len(), 2, "{names:?}");
    assert!(names.contains(&"Calendar".to_owned()) && names.contains(&"Team".to_owned()));
    // The default calendar folder is the account's default; both are writable.
    let default = calendars.iter().find(|c| c.is_default).unwrap();
    assert_eq!(default.url, CALENDAR);
    assert!(calendars.iter().all(|c| !c.read_only && c.enabled));
    // The window is asked from the server: 90 days is "three months".
    assert_eq!(
        server
            .state()
            .calendars
            .folders
            .get(CALENDAR)
            .and_then(|f| f.last_filter.clone())
            .as_deref(),
        Some("6")
    );
    // The link is kept and says it is an ActiveSync one.
    let config = core
        .calendar_db
        .read(move |conn| repo::caldav::get_config(conn, id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(config.kind, "activesync");
}

// ---------------------------------------------------------------- reading

#[tokio::test]
async fn events_are_read_changed_and_removed_with_the_server() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let start = tomorrow_at(9);
    server.state().calendars.add(
        CALENDAR,
        "9:1",
        with_field(
            event("uid-1", "Planning", &eas(start), &eas(start + 3_600_000)),
            "Calendar",
            "Location",
            "Room 4",
        ),
    );
    let (core, id) = account(temp.path(), &server).await;
    let planning = titled(&core, id, "Planning").await.unwrap();
    assert_eq!(planning.location.as_deref(), Some("Room 4"));
    assert_eq!(planning.starts_at, start);
    assert_eq!(planning.ends_at, Some(start + 3_600_000));
    assert!(!planning.all_day && planning.rrule.is_none());

    // A change on the server arrives; so does a new item and a deletion.
    server.state().calendars.change(
        CALENDAR,
        "9:1",
        event(
            "uid-1",
            "Planning (moved)",
            &eas(start + 7_200_000),
            &eas(start + 10_800_000),
        ),
    );
    server.state().calendars.add(
        CALENDAR,
        "9:2",
        event(
            "uid-2",
            "Lunch",
            &eas(start + 14_400_000),
            &eas(start + 18_000_000),
        ),
    );
    wait_for(&core, id, "the change and the new event", || async {
        titled(&core, id, "Planning (moved)").await.is_some()
            && titled(&core, id, "Lunch").await.is_some()
    })
    .await;
    assert!(titled(&core, id, "Planning").await.is_none());
    assert_eq!(
        titled(&core, id, "Planning (moved)")
            .await
            .unwrap()
            .starts_at,
        start + 7_200_000
    );

    server.state().calendars.delete(CALENDAR, "9:2");
    wait_for(&core, id, "the deletion", || async {
        titled(&core, id, "Lunch").await.is_none()
    })
    .await;
    assert_eq!(stored(&core, id).await.len(), 1);
}

#[tokio::test]
async fn a_large_calendar_is_read_in_windows() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let start = tomorrow_at(9);
    {
        let mut state = server.state();
        for n in 0..7 {
            state.calendars.add(
                CALENDAR,
                &format!("9:{n}"),
                event(
                    &format!("uid-{n}"),
                    &format!("Item {n}"),
                    &eas(start + n * 86_400_000),
                    &eas(start + n * 86_400_000 + 3_600_000),
                ),
            );
        }
        state
            .calendars
            .folders
            .get_mut(CALENDAR)
            .unwrap()
            .max_window = Some(3);
    }
    let (core, id) = account(temp.path(), &server).await;
    wait_for(&core, id, "every window", || async {
        stored(&core, id).await.len() == 7
    })
    .await;
    // Initial key, then three windows (3 + 3 + 1).
    let keys = server.state().calendars.folders[CALENDAR].keys_seen.clone();
    assert!(
        keys.iter().filter(|key| key.starts_with('p')).count() >= 2,
        "{keys:?}"
    );
}

#[tokio::test]
async fn a_key_the_server_forgot_starts_over_and_drops_what_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let start = tomorrow_at(9);
    {
        let mut state = server.state();
        state.calendars.add(
            CALENDAR,
            "9:1",
            event("uid-1", "Stays", &eas(start), &eas(start + 3_600_000)),
        );
        state.calendars.add(
            CALENDAR,
            "9:2",
            event("uid-2", "Goes", &eas(start), &eas(start + 3_600_000)),
        );
    }
    let (core, id) = account(temp.path(), &server).await;
    assert_eq!(stored(&core, id).await.len(), 2);
    {
        let mut state = server.state();
        // The delete is lost with the key: only a fresh read can tell.
        state.calendars.delete(CALENDAR, "9:2");
        state
            .calendars
            .folders
            .get_mut(CALENDAR)
            .unwrap()
            .invalid_key_once = true;
    }
    wait_for(&core, id, "the folder is read again", || async {
        titled(&core, id, "Goes").await.is_none()
    })
    .await;
    assert!(titled(&core, id, "Stays").await.is_some());
    let keys = server.state().calendars.folders[CALENDAR].keys_seen.clone();
    assert!(
        keys.iter().filter(|key| *key == "0").count() >= 2,
        "{keys:?}"
    );
}

#[tokio::test]
async fn an_event_outside_the_window_is_not_kept() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let long_ago = tomorrow_at(9) - 400 * DAY_MS;
    let far_ahead = tomorrow_at(9) + 800 * DAY_MS;
    let soon = tomorrow_at(9);
    {
        let mut state = server.state();
        for (n, (title, at)) in [("Old", long_ago), ("Far", far_ahead), ("Soon", soon)]
            .into_iter()
            .enumerate()
        {
            state.calendars.add(
                CALENDAR,
                &format!("9:{n}"),
                event(&format!("uid-{n}"), title, &eas(at), &eas(at + 3_600_000)),
            );
        }
    }
    let (core, id) = account(temp.path(), &server).await;
    let titles: Vec<_> = stored(&core, id)
        .await
        .into_iter()
        .filter_map(|e| e.summary)
        .collect();
    assert_eq!(titles, vec!["Soon"]);
}

// ------------------------------------------------------- zones and series

#[tokio::test]
async fn a_weekly_series_keeps_its_local_time_across_the_change_to_winter_time() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    // Mondays 09:00 in Berlin. 2026-10-19 is summer time (07:00 UTC); the
    // clocks go back on Sunday 2026-10-25, so 2026-10-26 is 08:00 UTC.
    let data = with_node(
        with_field(
            with_field(
                event(
                    "series-1",
                    "Stand-up",
                    "20261019T070000Z",
                    "20261019T073000Z",
                ),
                "Calendar",
                "TimeZone",
                &berlin(),
            ),
            "Calendar",
            "Location",
            "Office",
        ),
        weekly("1", "2", "4"),
    );
    server.state().calendars.add(CALENDAR, "9:1", data);
    let (core, id) = account(temp.path(), &server).await;
    let master = titled(&core, id, "Stand-up").await.unwrap();
    assert_eq!(
        master.rrule.as_deref(),
        Some("FREQ=WEEKLY;INTERVAL=1;BYDAY=MO;COUNT=4")
    );
    let from = Utc
        .with_ymd_and_hms(2026, 10, 1, 0, 0, 0)
        .unwrap()
        .timestamp_millis();
    let to = Utc
        .with_ymd_and_hms(2026, 12, 31, 0, 0, 0)
        .unwrap()
        .timestamp_millis();
    let starts: Vec<String> = core
        .list_events(from, to)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.summary.as_deref() == Some("Stand-up"))
        .map(|e| eas(e.starts_at))
        .collect();
    assert_eq!(
        starts,
        vec![
            "20261019T070000Z",
            "20261026T080000Z",
            "20261102T080000Z",
            "20261109T080000Z"
        ]
    );
}

#[tokio::test]
async fn a_cancelled_and_a_moved_date_of_a_series_show_up_in_the_calendar() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let data = with_node(
        with_node(
            event("series-2", "Review", "20261207T090000Z", "20261207T100000Z"),
            weekly("1", "2", "4"),
        ),
        Node::el("Calendar", "Exceptions")
            .with(
                Node::el("Calendar", "Exception")
                    .with(Node::text("Calendar", "Deleted", "1"))
                    .with(Node::text(
                        "Calendar",
                        "ExceptionStartTime",
                        "20261214T090000Z",
                    )),
            )
            .with(
                Node::el("Calendar", "Exception")
                    .with(Node::text("Calendar", "Deleted", "0"))
                    .with(Node::text(
                        "Calendar",
                        "ExceptionStartTime",
                        "20261221T090000Z",
                    ))
                    .with(Node::text("Calendar", "StartTime", "20261221T130000Z"))
                    .with(Node::text("Calendar", "EndTime", "20261221T140000Z")),
            ),
    );
    server.state().calendars.add(CALENDAR, "9:1", data);
    let (core, id) = account(temp.path(), &server).await;
    let from = Utc
        .with_ymd_and_hms(2026, 12, 1, 0, 0, 0)
        .unwrap()
        .timestamp_millis();
    let to = Utc
        .with_ymd_and_hms(2027, 1, 20, 0, 0, 0)
        .unwrap()
        .timestamp_millis();
    let starts: Vec<String> = core
        .list_events(from, to)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.summary.as_deref() == Some("Review"))
        .map(|e| eas(e.starts_at))
        .collect();
    // 7 December, (14 December cancelled), 21 December moved to 13:00, 28 December.
    assert_eq!(
        starts,
        vec!["20261207T090000Z", "20261221T130000Z", "20261228T090000Z"]
    );
    let _ = id;
}

#[tokio::test]
async fn an_all_day_event_keeps_its_date_in_the_items_zone() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    // UTC+5 without summer time: the local midnight that starts tomorrow is
    // 19:00 UTC today, and the event ends at the next local midnight.
    let tomorrow = tomorrow_at(0);
    let data = with_field(
        with_field(
            with_field(
                event(
                    "day-1",
                    "Holiday",
                    &eas(tomorrow - 5 * 3_600_000),
                    &eas(tomorrow + DAY_MS - 5 * 3_600_000),
                ),
                "Calendar",
                "AllDayEvent",
                "1",
            ),
            "Calendar",
            "TimeZone",
            &fixed_zone(-300),
        ),
        "Calendar",
        "Location",
        "Home",
    );
    server.state().calendars.add(CALENDAR, "9:1", data);
    let (core, id) = account(temp.path(), &server).await;
    let holiday = titled(&core, id, "Holiday").await.unwrap();
    assert!(holiday.all_day);
    // A date, not an instant: midnight UTC of tomorrow, ending the day after.
    assert_eq!(holiday.starts_at, tomorrow);
    assert_eq!(holiday.ends_at, Some(tomorrow + DAY_MS));
    assert_eq!(holiday.location.as_deref(), Some("Home"));
}

// ---------------------------------------------------------------- meetings

#[tokio::test]
async fn attendees_and_the_answer_of_the_owner_are_read_and_a_reply_goes_to_the_server() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let start = tomorrow_at(14);
    let data = with_node(
        with_field(
            with_field(
                with_field(
                    event("meet-1", "Budget", &eas(start), &eas(start + 3_600_000)),
                    "Calendar",
                    "MeetingStatus",
                    "3",
                ),
                "Calendar",
                "OrganizerEmail",
                "boss@example.org",
            ),
            "Calendar",
            "ResponseType",
            "5",
        ),
        Node::el("Calendar", "Attendees")
            .with(attendee("ann@example.org", "Ann", "0"))
            .with(attendee("bob@example.org", "Bob", "3"))
            .with(attendee("cy@example.org", "Cy", "4"))
            .with(attendee("di@example.org", "Di", "2")),
    );
    server.state().calendars.add(CALENDAR, "9:1", data);
    let (core, id) = account(temp.path(), &server).await;
    let budget = titled(&core, id, "Budget").await.unwrap();
    assert_eq!(budget.organizer.as_deref(), Some("boss@example.org"));
    let states: Vec<(String, Option<String>)> = budget
        .attendees
        .iter()
        .map(|a| (a.email.clone(), a.partstat.clone()))
        .collect();
    assert_eq!(
        states,
        vec![
            (
                "ann@example.org".to_owned(),
                Some("NEEDS-ACTION".to_owned())
            ),
            ("bob@example.org".to_owned(), Some("ACCEPTED".to_owned())),
            ("cy@example.org".to_owned(), Some("DECLINED".to_owned())),
            ("di@example.org".to_owned(), Some("TENTATIVE".to_owned())),
        ]
    );
    assert_eq!(budget.rsvp_status.as_deref(), Some("NEEDS-ACTION"));

    // A refused answer is an error and changes nothing here.
    server.state().calendars.meeting_status = Some("2".into());
    let refused = core
        .rsvp_event(RsvpEventArgs {
            event_id: budget.id,
            response: "accepted".into(),
        })
        .await;
    assert!(refused.is_err());
    assert_eq!(
        titled(&core, id, "Budget")
            .await
            .unwrap()
            .rsvp_status
            .as_deref(),
        Some("NEEDS-ACTION")
    );

    server.state().calendars.meeting_status = None;
    let answered = core
        .rsvp_event(RsvpEventArgs {
            event_id: budget.id,
            response: "accepted".into(),
        })
        .await
        .unwrap();
    assert_eq!(answered.rsvp_status.as_deref(), Some("ACCEPTED"));
    let responses = server.state().calendars.meeting_responses.clone();
    let last = responses.last().unwrap();
    assert_eq!(last.0, CALENDAR);
    assert_eq!(last.1, "9:1");
    assert_eq!(last.2, "1");

    for (answer, code) in [("tentative", "2"), ("declined", "3")] {
        core.rsvp_event(RsvpEventArgs {
            event_id: budget.id,
            response: answer.into(),
        })
        .await
        .unwrap();
        assert_eq!(
            server.state().calendars.meeting_responses.last().unwrap().2,
            code
        );
    }
}

// ----------------------------------------------------------------- sending

#[tokio::test]
async fn a_new_event_is_added_changed_and_deleted_on_the_server() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let (core, id) = account(temp.path(), &server).await;
    let start = tomorrow_at(10);
    let created = core
        .create_event(create_args(id, "Workshop", start))
        .await
        .unwrap();
    wait_for(&core, id, "the event reaches the server", || async {
        !server.state().calendars.items(CALENDAR).is_empty()
    })
    .await;
    let received = server.state().calendars.received(CALENDAR);
    let add = received.iter().find(|r| r.kind == "Add").unwrap();
    assert!(add.id.ends_with("@rustmail"), "{}", add.id);
    let data = add.data.clone().unwrap();
    assert_eq!(data.child_text("Calendar", "Subject"), Some("Workshop"));
    assert_eq!(data.child_text("Calendar", "Location"), Some("Room 4"));
    assert_eq!(
        data.child_text("Calendar", "StartTime"),
        Some(eas(start).as_str())
    );
    assert_eq!(data.child_text("Calendar", "AllDayEvent"), Some("0"));
    assert_eq!(
        data.child("AirSyncBase", "Body")
            .and_then(|b| b.child_text("AirSyncBase", "Data")),
        Some("Agenda")
    );

    // The row is clean and remembers the server's id.
    wait_for(&core, id, "the row is marked sent", || async {
        let row = row(&core, created.id).await;
        row.caldav_href.is_some()
    })
    .await;
    let server_id = row(&core, created.id).await.caldav_href.unwrap();
    assert!(server_id.starts_with("9:c"), "{server_id}");

    // The event is not duplicated by the next read.
    core.calendar_sync_now(Some(id)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(stored(&core, id).await.len(), 1);

    // An edit is sent as a change of that item.
    core.update_event(UpdateEventArgs {
        event_id: created.id,
        summary: "Workshop (longer)".into(),
        description: Some("Agenda".into()),
        location: Some("Room 5".into()),
        join_url: None,
        starts_at: start,
        ends_at: start + 7_200_000,
        all_day: false,
        attendees: Vec::new(),
        notify: false,
    })
    .await
    .unwrap();
    wait_for(&core, id, "the change reaches the server", || async {
        server
            .state()
            .calendars
            .received(CALENDAR)
            .iter()
            .any(|r| r.kind == "Change")
    })
    .await;
    let sent = server.state().calendars.item(CALENDAR, &server_id).unwrap();
    assert_eq!(
        sent.data.child_text("Calendar", "Subject"),
        Some("Workshop (longer)")
    );
    assert_eq!(
        sent.data.child_text("Calendar", "EndTime"),
        Some(eas(start + 7_200_000).as_str())
    );

    // A deletion is sent too, and the row goes.
    core.delete_event(created.id, false).await.unwrap();
    wait_for(&core, id, "the deletion reaches the server", || async {
        server.state().calendars.items(CALENDAR).is_empty()
    })
    .await;
    wait_for(&core, id, "the row is removed", || async {
        stored(&core, id).await.is_empty()
    })
    .await;
    let kinds: Vec<String> = server
        .state()
        .calendars
        .received(CALENDAR)
        .iter()
        .map(|r| r.kind.clone())
        .collect();
    assert_eq!(kinds, vec!["Add", "Change", "Delete"]);
}

#[tokio::test]
async fn a_meeting_made_here_names_its_organizer_and_attendees_and_sends_no_mail() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let (core, id) = account(temp.path(), &server).await;
    let mut args = create_args(id, "Kick-off", tomorrow_at(11));
    args.attendees = vec![Address {
        name: Some("Bob".into()),
        email: "bob@example.org".into(),
    }];
    core.create_event(args).await.unwrap();
    wait_for(&core, id, "the meeting reaches the server", || async {
        !server.state().calendars.items(CALENDAR).is_empty()
    })
    .await;
    let data = server.state().calendars.received(CALENDAR)[0]
        .data
        .clone()
        .unwrap();
    assert_eq!(data.child_text("Calendar", "MeetingStatus"), Some("1"));
    assert_eq!(
        data.child_text("Calendar", "OrganizerEmail"),
        Some("ann@example.org")
    );
    let attendee = data
        .child("Calendar", "Attendees")
        .and_then(|list| list.child("Calendar", "Attendee"))
        .unwrap();
    assert_eq!(
        attendee.child_text("Calendar", "AttendeeEmail"),
        Some("bob@example.org")
    );
    // The server mails the invitation; nothing is queued from here.
    let queued: i64 = core
        .db
        .read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT COUNT(*) FROM actions WHERE kind LIKE 'send%'",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0))
        })
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn an_edit_made_while_the_server_changed_the_event_keeps_both() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let (core, id) = account(temp.path(), &server).await;
    let start = tomorrow_at(10);
    let created = core
        .create_event(create_args(id, "Offsite", start))
        .await
        .unwrap();
    wait_for(&core, id, "the event is on the server", || async {
        row(&core, created.id).await.caldav_href.is_some()
    })
    .await;
    let server_id = row(&core, created.id).await.caldav_href.unwrap();
    let mut events = core.bus.subscribe();

    // The server version changes and the next edit is refused as a conflict.
    server.state().calendars.change(
        CALENDAR,
        &server_id,
        event(
            "changed",
            "Offsite (server)",
            &eas(start),
            &eas(start + 3_600_000),
        ),
    );
    server
        .state()
        .calendars
        .folders
        .get_mut(CALENDAR)
        .unwrap()
        .refuse_change = Some("7".into());
    core.update_event(UpdateEventArgs {
        event_id: created.id,
        summary: "Offsite (mine)".into(),
        description: None,
        location: None,
        join_url: None,
        starts_at: start,
        ends_at: start + 3_600_000,
        all_day: false,
        attendees: Vec::new(),
        notify: false,
    })
    .await
    .unwrap();
    wait_for(&core, id, "both versions exist", || async {
        titled(&core, id, "Offsite (mine) (your edit)")
            .await
            .is_some()
            && titled(&core, id, "Offsite (server)").await.is_some()
    })
    .await;
    // The copy is a new event on the server as well, in the end.
    wait_for(&core, id, "the copy reaches the server", || async {
        server.state().calendars.items(CALENDAR).len() == 2
    })
    .await;
    let mut noticed = false;
    while let Ok(event) = events.try_recv() {
        if let CoreEvent::Notice { message, .. } = event {
            noticed |= message.contains("(your edit)");
        }
    }
    assert!(noticed, "the user is told");
}

#[tokio::test]
async fn an_event_edited_here_after_the_server_deleted_it_is_sent_again() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let (core, id) = account(temp.path(), &server).await;
    let start = tomorrow_at(10);
    let created = core
        .create_event(create_args(id, "Review", start))
        .await
        .unwrap();
    wait_for(&core, id, "the event is on the server", || async {
        row(&core, created.id).await.caldav_href.is_some()
    })
    .await;
    let server_id = row(&core, created.id).await.caldav_href.unwrap();
    // Gone from the server without this side reading the deletion yet.
    {
        let mut state = server.state();
        state.calendars.delete(CALENDAR, &server_id);
    }
    core.update_event(UpdateEventArgs {
        event_id: created.id,
        summary: "Review (again)".into(),
        description: None,
        location: None,
        join_url: None,
        starts_at: start,
        ends_at: start + 3_600_000,
        all_day: false,
        attendees: Vec::new(),
        notify: false,
    })
    .await
    .unwrap();
    wait_for(&core, id, "the event is created again", || async {
        server
            .state()
            .calendars
            .items(CALENDAR)
            .iter()
            .any(|item| item.data.child_text("Calendar", "Subject") == Some("Review (again)"))
    })
    .await;
    // And it is still the one event here.
    assert!(titled(&core, id, "Review (again)").await.is_some());
}

#[tokio::test]
async fn a_change_the_server_refuses_stays_here_and_is_tried_again() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let (core, id) = account(temp.path(), &server).await;
    server
        .state()
        .calendars
        .folders
        .entry(CALENDAR.to_owned())
        .or_default()
        .refuse_add = Some("6".into());
    let created = core
        .create_event(create_args(id, "Stubborn", tomorrow_at(10)))
        .await
        .unwrap();
    wait_for(&core, id, "the first try was made", || async {
        server
            .state()
            .calendars
            .received(CALENDAR)
            .iter()
            .any(|r| r.kind == "Add")
    })
    .await;
    // The refused try left it marked for sending; the next cycle sends it,
    // with the same client id.
    wait_for(&core, id, "the second try works", || async {
        server.state().calendars.items(CALENDAR).len() == 1
    })
    .await;
    let received = server.state().calendars.received(CALENDAR);
    let adds: Vec<&str> = received
        .iter()
        .filter(|r| r.kind == "Add")
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(adds.len(), 2);
    assert_eq!(adds[0], adds[1], "the same client id on every try");
    wait_for(&core, id, "the row is marked sent", || async {
        row(&core, created.id).await.caldav_href.is_some()
    })
    .await;
}

#[tokio::test]
async fn a_request_that_fails_leaves_the_event_marked_and_the_next_cycle_sends_it() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start().await;
    let (core, id) = account(temp.path(), &server).await;
    // Make the server fail the next requests while the event is made.
    server.state().fail_next = vec![500, 500, 500];
    let created = core
        .create_event(create_args(id, "Eventually", tomorrow_at(10)))
        .await
        .unwrap();
    // The server stores the event before this side records the server's id
    // for it, so wait for both: on a slow machine the check ran in between.
    wait_for(
        &core,
        id,
        "the event gets through after the failures",
        || async {
            server.state().calendars.items(CALENDAR).len() == 1
                && row(&core, created.id).await.caldav_href.is_some()
        },
    )
    .await;
    assert_eq!(stored(&core, id).await.len(), 1);
}
