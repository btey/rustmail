//! The reader offers Accept / Maybe / Decline for the invitation a message
//! carries: found by message, never for a cancellation or another message.

use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::calendar::parse_ics;
use rustmail_core::config::Paths;
use rustmail_core::db::repo;
use std::sync::Arc;

const REQUEST: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:planning-1@example.org\r\nSEQUENCE:0\r\nSUMMARY:Planning\r\nLOCATION:Room 4\r\nORGANIZER;CN=Maya:mailto:maya@example.org\r\nATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:me@example.test\r\nDTSTART:20261208T100000Z\r\nDTEND:20261208T110000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

fn cancel() -> String {
    REQUEST
        .replace("METHOD:REQUEST", "METHOD:CANCEL")
        .replace("SEQUENCE:0", "SEQUENCE:1")
}

#[tokio::test]
async fn a_message_with_an_invitation_offers_it_until_it_is_cancelled() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.path().join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.path().join("credentials.json"),
        )),
    )
    .await
    .unwrap();

    assert!(core.invitation_for_message(7).await.unwrap().is_none());

    let request = parse_ics(REQUEST).remove(0);
    core.calendar_db
        .write(move |conn| repo::calendar::upsert(conn, 1, 7, &request))
        .await
        .unwrap();
    let found = core
        .invitation_for_message(7)
        .await
        .unwrap()
        .expect("the invitation");
    assert_eq!(found.summary.as_deref(), Some("Planning"));
    assert_eq!(found.location.as_deref(), Some("Room 4"));
    assert_eq!(found.message_id, Some(7));
    assert_eq!(found.rsvp_status, None);
    // Another message has none.
    assert!(core.invitation_for_message(8).await.unwrap().is_none());

    // The organizer cancels it: nothing to answer any more.
    let cancelled = parse_ics(&cancel()).remove(0);
    core.calendar_db
        .write(move |conn| repo::calendar::upsert(conn, 1, 9, &cancelled))
        .await
        .unwrap();
    assert!(core.invitation_for_message(7).await.unwrap().is_none());
}
