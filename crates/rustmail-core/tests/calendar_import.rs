use rustmail_core::Core;
use rustmail_core::calendar_file::CalendarImportSummary;
use rustmail_core::config::Paths;

async fn setup() -> (tempfile::TempDir, Core) {
    let tmp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(tmp.path())).await.unwrap();
    core.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO accounts (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                 VALUES (1,'a@example.com','imap','password','me','127.0.0.1',1,'127.0.0.1',1,0)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (tmp, core)
}

const FILE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\n\
BEGIN:VEVENT\r\nUID:one@x\r\nSUMMARY:Planning\r\nDTSTART:20300105T090000Z\r\nDTEND:20300105T100000Z\r\nLOCATION:Room 4\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:two@x\r\nSUMMARY:Standup\r\nDTSTART:20300106T080000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\nATTENDEE;CN=Eve:mailto:eve@example.org\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:three@x\r\nSUMMARY:Off\r\nSTATUS:CANCELLED\r\nDTSTART:20300107T080000Z\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";

#[tokio::test]
async fn a_calendar_file_adds_its_events_once_and_never_sends_an_invitation() {
    let (_tmp, core) = setup().await;
    let first = core.import_calendar_file(1, FILE).await.unwrap();
    assert_eq!(
        first,
        CalendarImportSummary {
            added: 2,
            skipped: 0,
            invalid: 1,
            over_limit: 0
        }
    );
    let events = core
        .list_events(1_893_000_000_000, 1_895_000_000_000)
        .await
        .unwrap();
    let planning = events
        .iter()
        .find(|e| e.summary.as_deref() == Some("Planning"))
        .expect("the event is in the calendar");
    assert_eq!(planning.location.as_deref(), Some("Room 4"));
    assert_eq!(planning.ends_at, Some(planning.starts_at + 3_600_000));
    assert!(planning.attendees.is_empty());
    // The repeating event is expanded into its three days.
    let standups = events
        .iter()
        .filter(|e| e.summary.as_deref() == Some("Standup"))
        .count();
    assert_eq!(standups, 3);
    // The same file again adds nothing.
    let again = core.import_calendar_file(1, FILE).await.unwrap();
    assert_eq!((again.added, again.skipped, again.invalid), (0, 2, 1));
    // Not a calendar, and a file that is too large.
    let none = core.import_calendar_file(1, "hello").await.unwrap();
    assert_eq!(none, CalendarImportSummary::default());
    let huge = "x".repeat(5 * 1024 * 1024 + 1);
    assert!(core.import_calendar_file(1, &huge).await.is_err());
}
