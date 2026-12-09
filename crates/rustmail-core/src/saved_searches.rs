//! Searches the person saved by name (`from:alice larger:5M`), so they can run
//! them again with one click. Only the query text is kept; it runs against the
//! local index like any typed search.

use crate::Core;
use crate::error::{CoreError, Result};
use crate::models::now_ms;
use rusqlite::params;
use serde::{Deserialize, Serialize};

pub const MAX_SAVED: i64 = 50;
pub const MAX_NAME_CHARS: usize = 60;
pub const MAX_QUERY_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearch {
    pub id: i64,
    pub name: String,
    pub query: String,
}

/// Control characters (line breaks, bidi marks) have no place in a name or a
/// query shown on one line.
fn clean(text: &str, max_chars: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = crate::mime::without_bidi_controls(&text).into_owned();
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

impl Core {
    /// Saved searches, by name.
    pub async fn list_saved_searches(&self) -> Result<Vec<SavedSearch>> {
        self.db
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT id, name, query FROM saved_searches ORDER BY name COLLATE NOCASE",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok(SavedSearch {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        query: row.get(2)?,
                    })
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// Save `query` under `name`. A name that is already saved (any case) gets
    /// the new query. At most [`MAX_SAVED`] searches are kept.
    pub async fn save_search(&self, name: String, query: String) -> Result<SavedSearch> {
        let name = clean(&name, MAX_NAME_CHARS);
        let query = clean(&query, MAX_QUERY_CHARS);
        if name.is_empty() {
            return Err(CoreError::Other("a saved search needs a name".into()));
        }
        if query.is_empty() {
            return Err(CoreError::Other(
                "there is nothing to save: the search is empty".into(),
            ));
        }
        self.db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let count: i64 =
                    tx.query_row("SELECT COUNT(*) FROM saved_searches", [], |r| r.get(0))?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM saved_searches WHERE name = ?1)",
                    params![name],
                    |r| r.get(0),
                )?;
                if !exists && count >= MAX_SAVED {
                    return Err(CoreError::Other(format!(
                        "at most {MAX_SAVED} searches can be saved; delete one first"
                    )));
                }
                tx.execute(
                    "INSERT INTO saved_searches (name, query, created_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(name) DO UPDATE SET query = excluded.query",
                    params![name, query, now_ms()],
                )?;
                let id: i64 = tx.query_row(
                    "SELECT id FROM saved_searches WHERE name = ?1",
                    params![name],
                    |r| r.get(0),
                )?;
                let name: String = tx.query_row(
                    "SELECT name FROM saved_searches WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                tx.commit()?;
                Ok(SavedSearch { id, name, query })
            })
            .await
    }

    /// Give a saved search another name. A name another search already has
    /// (any case) is refused; the same search may change only the case.
    pub async fn rename_saved_search(&self, id: i64, name: String) -> Result<SavedSearch> {
        let name = clean(&name, MAX_NAME_CHARS);
        if name.is_empty() {
            return Err(CoreError::Other("a saved search needs a name".into()));
        }
        self.db
            .write(move |conn| {
                let taken: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM saved_searches WHERE name = ?1 AND id != ?2)",
                    params![name, id],
                    |r| r.get(0),
                )?;
                if taken {
                    return Err(CoreError::Other(format!(
                        "a saved search named \u{201c}{name}\u{201d} already exists"
                    )));
                }
                let changed = conn.execute(
                    "UPDATE saved_searches SET name = ?2 WHERE id = ?1",
                    params![id, name],
                )?;
                if changed == 0 {
                    return Err(CoreError::NotFound("saved search".into()));
                }
                let query: String = conn.query_row(
                    "SELECT query FROM saved_searches WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                Ok(SavedSearch { id, name, query })
            })
            .await
    }

    /// Replace the query a saved search runs, keeping its name. This is how a
    /// saved search is edited: run it, change the text in the search box, and
    /// store that text over it.
    pub async fn update_saved_search_query(&self, id: i64, query: String) -> Result<SavedSearch> {
        let query = clean(&query, MAX_QUERY_CHARS);
        if query.is_empty() {
            return Err(CoreError::Other(
                "there is nothing to save: the search is empty".into(),
            ));
        }
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE saved_searches SET query = ?2 WHERE id = ?1",
                    params![id, query],
                )?;
                if changed == 0 {
                    return Err(CoreError::NotFound("saved search".into()));
                }
                let name: String = conn.query_row(
                    "SELECT name FROM saved_searches WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                Ok(SavedSearch { id, name, query })
            })
            .await
    }

    pub async fn delete_saved_search(&self, id: i64) -> Result<()> {
        self.db
            .write(move |conn| {
                conn.execute("DELETE FROM saved_searches WHERE id = ?1", params![id])?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn names_and_queries_are_one_clean_line() {
        assert_eq!(clean("  big \n\t files\u{202e} ", 60), "big files");
        assert_eq!(clean(&"x".repeat(100), 60).chars().count(), 60);
        assert_eq!(clean("\n\r", 60), "");
    }
}
