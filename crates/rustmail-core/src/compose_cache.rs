//! What a reply or forward needs beyond the stored message: the address the
//! sender wants answers at, and the remote pictures the user let it download.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;
use crate::models::Address;

/// A picture larger than this is not kept.
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// All the pictures kept for one message; a forward carries every one.
const MAX_MESSAGE_BYTES: i64 = 15 * 1024 * 1024;
const MAX_MESSAGE_IMAGES: i64 = 64;

pub(crate) fn set_reply_to(
    conn: &Connection,
    message_id: i64,
    addresses: &[Address],
) -> Result<()> {
    if addresses.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT OR REPLACE INTO message_reply_to (message_id, addresses_json) VALUES (?1, ?2)",
        params![
            message_id,
            serde_json::to_string(addresses).unwrap_or_default()
        ],
    )?;
    Ok(())
}

fn reply_to_row(conn: &Connection, message_id: i64) -> Result<Option<Vec<Address>>> {
    let json = conn
        .query_row(
            "SELECT addresses_json FROM message_reply_to WHERE message_id = ?1",
            [message_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

fn put_image(
    conn: &Connection,
    message_id: i64,
    url: &str,
    mime: &str,
    bytes: &[u8],
) -> Result<()> {
    let (count, total): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(bytes)), 0) FROM remote_images
         WHERE message_id = ?1 AND url <> ?2",
        params![message_id, url],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if count >= MAX_MESSAGE_IMAGES || total + bytes.len() as i64 > MAX_MESSAGE_BYTES {
        return Ok(());
    }
    // A message deleted while its picture downloaded has nothing to keep it.
    conn.execute(
        "INSERT OR REPLACE INTO remote_images (message_id, url, mime, bytes)
         SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1)",
        params![message_id, url, mime, bytes],
    )?;
    Ok(())
}

/// `url` as the image loader spells it, from the value of a `src` attribute.
pub fn image_url(src: &str) -> Option<String> {
    let src = src.replace("&amp;", "&");
    let url = reqwest::Url::parse(src.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.into())
}

static IMG_SRC: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(r#"(?is)(<img\b[^>]*?\ssrc\s*=\s*")([^"]*)(")"#).unwrap()
});

/// The remote pictures `html` shows.
pub fn remote_image_urls(html: &str) -> Vec<String> {
    IMG_SRC
        .captures_iter(html)
        .filter_map(|found| image_url(&found[2]))
        .collect()
}

/// `html` with each remote picture found in `kept` written into it, so that
/// it travels with the message and nobody fetches it again.
pub fn embed_images(html: &str, kept: &HashMap<String, (String, Vec<u8>)>) -> String {
    use base64::Engine;
    if kept.is_empty() {
        return html.to_owned();
    }
    IMG_SRC
        .replace_all(html, |found: &regex::Captures<'_>| {
            match image_url(&found[2]).and_then(|url| kept.get(&url)) {
                Some((mime, bytes)) => format!(
                    "{}data:{mime};base64,{}{}",
                    &found[1],
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                    &found[3]
                ),
                None => found[0].to_owned(),
            }
        })
        .into_owned()
}

impl crate::Core {
    /// The `Reply-To` of a message; empty when it has none.
    pub async fn message_reply_to(&self, message_id: i64) -> Result<Vec<Address>> {
        let (stored, raw_path) = self
            .db
            .read(move |conn| {
                Ok((
                    reply_to_row(conn, message_id)?,
                    crate::db::repo::messages::get_row(conn, message_id)?
                        .and_then(|row| row.raw_path),
                ))
            })
            .await?;
        if let Some(stored) = stored {
            return Ok(stored);
        }
        // Mail stored before the header was recorded.
        let Some(path) = raw_path else {
            return Ok(Vec::new());
        };
        let Ok(head) =
            crate::file_io::read_headers(path, crate::MAX_CACHED_HEADER_BYTES, "cached headers")
                .await
        else {
            return Ok(Vec::new());
        };
        Ok(crate::mime::parse_message(&head)
            .map(|parsed| parsed.headers.reply_to)
            .unwrap_or_default())
    }

    /// Keep a downloaded picture with its message. Anything that is not a
    /// picture mail programs show, or is too large, is left out.
    pub async fn keep_remote_image(
        &self,
        message_id: i64,
        url: String,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let Some(mime) = crate::mime::sniff_image(&bytes) else {
            return Ok(());
        };
        if bytes.len() > MAX_IMAGE_BYTES {
            return Ok(());
        }
        self.db
            .write(move |conn| put_image(conn, message_id, &url, mime, &bytes))
            .await
    }

    /// The pictures kept with a message, by address.
    pub async fn kept_remote_images(
        &self,
        message_id: i64,
    ) -> Result<HashMap<String, (String, Vec<u8>)>> {
        self.db
            .read(move |conn| {
                let mut statement = conn
                    .prepare("SELECT url, mime, bytes FROM remote_images WHERE message_id = ?1")?;
                Ok(statement
                    .query_map([message_id], |row| {
                        Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
                    })?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_kept_pictures_are_written_into_the_quote() {
        let html = "<p><img alt=\"a\" src=\"https://example.org/a.png?x=1&amp;y=2\">\
                    <img src=\"https://tracker.example/p.gif\"><img src=\"data:image/png;base64,AA==\"></p>";
        assert_eq!(
            remote_image_urls(html),
            [
                "https://example.org/a.png?x=1&y=2",
                "https://tracker.example/p.gif"
            ]
        );
        let kept = HashMap::from([(
            "https://example.org/a.png?x=1&y=2".to_owned(),
            ("image/png".to_owned(), vec![1, 2, 3]),
        )]);
        let written = embed_images(html, &kept);
        assert!(
            written.contains("<img alt=\"a\" src=\"data:image/png;base64,AQID\">"),
            "{written}"
        );
        assert!(
            written.contains("src=\"https://tracker.example/p.gif\""),
            "{written}"
        );
        assert_eq!(embed_images(html, &HashMap::new()), html);
    }
}
