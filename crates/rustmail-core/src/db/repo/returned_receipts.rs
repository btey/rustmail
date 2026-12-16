//! Read receipts that came back for sent mail (RFC 8098); see migration 037.

use crate::error::Result;
use crate::mime::ReturnedReceipt;
use rusqlite::{Connection, params};

/// Keep what a receipt message says. A receipt that says "displayed" is not
/// replaced by a later "deleted" one for the same recipient.
pub fn record(conn: &Connection, message_id: i64, receipt: &ReturnedReceipt) -> Result<()> {
    conn.execute(
        "INSERT INTO returned_receipts
           (account_id, original_message_id, recipient, disposition, reported_at)
         SELECT account_id, ?2, ?3, ?4, date FROM messages WHERE id = ?1
         ON CONFLICT (account_id, original_message_id, recipient) DO UPDATE SET
           disposition = excluded.disposition, reported_at = excluded.reported_at
           WHERE returned_receipts.disposition <> 'displayed'",
        params![
            message_id,
            receipt.original_message_id,
            receipt.recipient,
            receipt.disposition
        ],
    )?;
    Ok(())
}

/// The recipients who opened the message with this Message-ID, oldest first.
pub fn displayed_for(
    conn: &Connection,
    account_id: i64,
    original_message_id: &str,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT recipient FROM returned_receipts
         WHERE account_id = ?1 AND original_message_id = ?2 AND disposition = 'displayed'
         ORDER BY reported_at, recipient LIMIT 50",
    )?;
    let rows = stmt
        .query_map(params![account_id, original_message_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(recipient: &str, disposition: &'static str) -> ReturnedReceipt {
        ReturnedReceipt {
            original_message_id: "sent-1@example.org".into(),
            recipient: recipient.into(),
            disposition,
        }
    }

    #[test]
    fn a_displayed_receipt_is_kept_and_listed_for_its_message() {
        let conn = crate::db::testutil::conn();
        crate::db::testutil::seed_account(&conn);
        let (_, first) = crate::db::testutil::seed_message(&conn, "a@example.org", "x", false);
        let (_, second) = crate::db::testutil::seed_message(&conn, "b@example.org", "y", false);
        record(&conn, first, &receipt("Bob@Example.org", "displayed")).unwrap();
        // The same recipient again, and a later "deleted", change nothing.
        record(&conn, first, &receipt("bob@example.org", "displayed")).unwrap();
        record(&conn, second, &receipt("bob@example.org", "deleted")).unwrap();
        record(&conn, second, &receipt("carol@example.org", "deleted")).unwrap();
        assert_eq!(
            displayed_for(&conn, 1, "sent-1@example.org").unwrap(),
            vec!["Bob@Example.org".to_owned()]
        );
        assert!(
            displayed_for(&conn, 1, "other@example.org")
                .unwrap()
                .is_empty()
        );
        assert!(
            displayed_for(&conn, 2, "sent-1@example.org")
                .unwrap()
                .is_empty()
        );
        // The sent message's own detail lists who opened it.
        let (_, sent) = crate::db::testutil::seed_message(&conn, "me@test.dev", "z", false);
        conn.execute(
            "UPDATE messages SET is_outgoing = 1, message_id = 'sent-1@example.org' WHERE id = ?1",
            [sent],
        )
        .unwrap();
        assert_eq!(
            crate::db::repo::messages::detail(&conn, sent)
                .unwrap()
                .returned_receipts,
            vec!["Bob@Example.org".to_owned()]
        );
    }
}
