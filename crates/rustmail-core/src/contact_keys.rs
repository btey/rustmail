//! Which keys an address has signed with. A key that differs from the ones
//! seen before is reported for [`NEW_KEY_DAYS`] days. Only mail that was
//! opened and verified on this computer is known.

use crate::error::Result;
use rusqlite::{Connection, params};

pub const NEW_KEY_DAYS: i64 = 30;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Remember that `address` signed with `fingerprint`, and return the key it
/// used before when this one is new.
pub(crate) fn record(
    conn: &Connection,
    address: &str,
    system: &str,
    fingerprint: &str,
    now: i64,
) -> Result<Option<String>> {
    let address = address.trim().to_lowercase();
    if address.is_empty() {
        return Ok(None);
    }
    conn.execute(
        "INSERT INTO contact_keys(address, system, fingerprint, first_seen, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT(address, system, fingerprint) DO UPDATE SET last_seen = ?4",
        params![address, system, fingerprint.to_ascii_uppercase(), now],
    )?;
    let earlier = conn
        .prepare(
            "SELECT other.fingerprint FROM contact_keys this
             JOIN contact_keys other ON other.address = this.address
              AND other.system = this.system AND other.first_seen < this.first_seen
             WHERE this.address = ?1 AND this.system = ?2 AND this.fingerprint = ?3
               AND ?4 - this.first_seen < ?5
             ORDER BY other.last_seen DESC LIMIT 1",
        )?
        .query_map(
            params![
                address,
                system,
                fingerprint.to_ascii_uppercase(),
                now,
                NEW_KEY_DAYS * DAY_MS
            ],
            |row| row.get::<_, String>(0),
        )?
        .next()
        .transpose()?;
    Ok(earlier)
}

/// Whether `address` started to use a new key in the last [`NEW_KEY_DAYS`]
/// days.
pub(crate) fn changed(conn: &Connection, address: &str, now: i64) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM contact_keys this
             JOIN contact_keys other ON other.address = this.address
              AND other.system = this.system AND other.first_seen < this.first_seen
             WHERE this.address = ?1 AND ?2 - this.first_seen < ?3)",
        )?
        .query_row(
            params![address.trim().to_lowercase(), now, NEW_KEY_DAYS * DAY_MS],
            |row| row.get(0),
        )?)
}

/// The addresses known to have a key.
pub(crate) fn addresses(conn: &Connection) -> Result<Vec<String>> {
    Ok(conn
        .prepare("SELECT DISTINCT address FROM contact_keys LIMIT 20000")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_is_reported_for_a_while_and_a_first_one_never() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("db/migrations/042_contact_keys.sql"))
            .unwrap();
        let day = |n: i64| n * DAY_MS;
        let seen = |address: &str, key: &str, now| record(&conn, address, "pgp", key, now).unwrap();
        assert_eq!(seen("Ann@x.org", "aaaa", day(1)), None);
        assert_eq!(seen("ann@x.org", "aaaa", day(2)), None);
        assert_eq!(seen("ann@x.org", "bbbb", day(3)).as_deref(), Some("AAAA"));
        assert_eq!(seen("ann@x.org", "bbbb", day(10)).as_deref(), Some("AAAA"));
        assert_eq!(seen("ann@x.org", "bbbb", day(3 + NEW_KEY_DAYS)), None);
        // The old key used again is not news.
        assert_eq!(seen("ann@x.org", "aaaa", day(4)), None);
        // Another system's key is not a change.
        assert_eq!(
            record(&conn, "ann@x.org", "smime", "cccc", day(5)).unwrap(),
            None
        );
        assert_eq!(addresses(&conn).unwrap(), ["ann@x.org"]);
        assert!(changed(&conn, "Ann@x.org", day(5)).unwrap());
        assert!(!changed(&conn, "ann@x.org", day(3 + NEW_KEY_DAYS)).unwrap());
        assert!(!changed(&conn, "bob@x.org", day(5)).unwrap());
    }
}
