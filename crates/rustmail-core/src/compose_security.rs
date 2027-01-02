//! Signing and encryption chosen in the composer for one message, over the
//! account's settings, and the keys there are to choose from.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::mail_security::{Gpg, MailSecurity, classify_protection, parse_listing};
use crate::{Core, CoreError, Result, db::repo};

/// What the writer chose for one message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MessageSecurity {
    pub sign: bool,
    pub encrypt: bool,
    /// The writer's own key; empty keeps the account's.
    pub signing_fingerprint: String,
    /// Recipient address (lower case) to the key chosen for it. Added to the
    /// account's bindings.
    pub recipient_keys: BTreeMap<String, String>,
}

impl MessageSecurity {
    pub fn applied(&self, account: &MailSecurity) -> MailSecurity {
        let mut policy = account.clone();
        policy.sign_by_default = self.sign;
        policy.require_encryption = self.encrypt;
        if !self.signing_fingerprint.is_empty() {
            policy.signing_fingerprint = self.signing_fingerprint.clone();
        }
        for (address, key) in &self.recipient_keys {
            if key.is_empty() {
                policy.recipient_keys.remove(&address.to_lowercase());
            } else {
                policy
                    .recipient_keys
                    .insert(address.to_lowercase(), key.clone());
            }
        }
        policy
    }
}

/// The choice kept with a draft.
pub(crate) fn stored(conn: &Connection, draft_id: i64) -> Result<Option<MessageSecurity>> {
    let text: Option<String> = conn
        .query_row(
            "SELECT security FROM drafts_meta WHERE message_id = ?1",
            params![draft_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
}

/// A key that can be chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChoice {
    pub fingerprint: String,
    pub name: String,
}

/// What the composer shows before the writer changes anything.
#[derive(Debug, Clone, Default)]
pub struct ComposeSecurity {
    /// The account's settings, raised by its reply rules.
    pub policy: MailSecurity,
    /// The writer's keys that can sign.
    pub own_keys: Vec<KeyChoice>,
}

/// Largest attached key file that is read.
const MAX_KEY_BYTES: usize = 1024 * 1024;

/// Whether an attachment may hold a public key.
fn key_attachment(name: Option<&str>, mime_type: Option<&str>) -> bool {
    mime_type.is_some_and(|kind| kind.eq_ignore_ascii_case("application/pgp-keys"))
        || name.is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            [".asc", ".pgp", ".gpg", ".key"]
                .iter()
                .any(|end| name.ends_with(end))
        })
}

/// An armored file of public keys, and nothing private.
fn public_keys_only(data: &[u8]) -> bool {
    let has = |marker: &[u8]| data.windows(marker.len()).any(|part| part == marker);
    has(b"-----BEGIN PGP PUBLIC KEY BLOCK-----") && !has(b"PRIVATE KEY BLOCK-----")
}

/// The public keys of `listing` that can encrypt to `address`.
fn encryption_keys(listing: &str, address: &str, now: i64) -> Vec<KeyChoice> {
    let wanted = format!("<{}>", address.to_lowercase());
    parse_listing(listing)
        .into_iter()
        .filter(|key| {
            !matches!(key.validity, 'r' | 'e' | 'd' | 'i')
                && key.capabilities.contains('E')
                && key.expires.is_none_or(|at| at > now)
        })
        .filter_map(|key| {
            let name = key.user_ids.iter().find(|id| {
                let id = id.to_lowercase();
                id.ends_with(&wanted) || id == address.to_lowercase()
            })?;
            Some(KeyChoice {
                name: name.clone(),
                fingerprint: key.fingerprint,
            })
        })
        .collect()
}

impl Core {
    /// The choice saved with a draft, if the writer made one.
    pub async fn draft_security(&self, draft_id: i64) -> Result<Option<MessageSecurity>> {
        self.db.read(move |conn| stored(conn, draft_id)).await
    }

    /// The policy that applies to a message from `account_id` that answers
    /// `reply_to`, and the keys the writer can sign with.
    pub async fn compose_security(
        &self,
        account_id: i64,
        reply_to: Option<i64>,
    ) -> Result<ComposeSecurity> {
        let account = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?
            .settings
            .security;
        let mut policy = account;
        if let Some(parent) = reply_to
            && (policy.sign_replies || policy.encrypt_replies)
            && let Ok(Some(raw)) = self.original_for_policy(parent).await
        {
            let (signed, encrypted) = classify_protection(&raw);
            policy = policy.for_reply(signed, encrypted);
        }
        let own_keys = if policy.smime {
            Vec::new()
        } else {
            let listing = Gpg::default().list_keys(true).await.unwrap_or_default();
            let now = chrono::Utc::now().timestamp();
            parse_listing(&listing)
                .into_iter()
                .filter(|key| key.signing_capable(now))
                .map(|key| KeyChoice {
                    name: key.user_ids.first().cloned().unwrap_or_default(),
                    fingerprint: key.fingerprint,
                })
                .collect()
        };
        Ok(ComposeSecurity { policy, own_keys })
    }

    /// For each address, the public keys in the keyring that name it.
    pub async fn recipient_key_choices(
        &self,
        addresses: Vec<String>,
    ) -> Result<Vec<(String, Vec<KeyChoice>)>> {
        let listing = Gpg::default().list_keys(false).await?;
        let now = chrono::Utc::now().timestamp();
        Ok(addresses
            .into_iter()
            .map(|address| {
                let keys = encryption_keys(&listing, &address, now);
                (address, keys)
            })
            .collect())
    }

    /// Look the address's key up on the Internet (WKD, then the key server).
    pub async fn find_recipient_key(&self, address: &str) -> Result<()> {
        Gpg::default()
            .find_online(address, crate::mail_security::DEFAULT_KEYSERVER)
            .await
    }

    /// Add the public keys attached to a message to the keyring and return
    /// their fingerprints. Private keys are never taken from mail, and an
    /// imported key is not trusted or bound to anyone by this.
    pub async fn import_attached_keys(&self, message_id: i64) -> Result<Vec<String>> {
        let attachments = self
            .db
            .read(move |conn| repo::messages::detail(conn, message_id))
            .await?
            .attachments;
        let gpg = Gpg::default();
        let mut found = Vec::new();
        for attachment in attachments
            .iter()
            .filter(|a| key_attachment(a.filename.as_deref(), a.mime_type.as_deref()))
            .filter(|a| {
                a.size
                    .is_none_or(|size| usize::try_from(size).is_ok_and(|s| s <= MAX_KEY_BYTES))
            })
            .take(8)
        {
            let path = self.get_attachment(attachment.id).await?;
            let data = crate::file_io::read(path, MAX_KEY_BYTES, "Attached key").await?;
            if !public_keys_only(&data) {
                continue;
            }
            let shown = gpg.show_keys(&data).await?;
            gpg.import_key(&data).await?;
            found.extend(parse_listing(&shown).into_iter().map(|key| key.fingerprint));
        }
        Ok(found)
    }

    /// The public key to send along with a message.
    pub async fn public_key_of(&self, fingerprint: &str) -> Result<Vec<u8>> {
        Gpg::default().export_public_key(fingerprint).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_replaces_the_switches_and_adds_keys() {
        let mut account = MailSecurity {
            require_encryption: true,
            signing_fingerprint: "AA".into(),
            ..Default::default()
        };
        account
            .recipient_keys
            .insert("b@example.org".into(), "BB".into());
        account
            .recipient_keys
            .insert("c@example.org".into(), "CC".into());
        let mut choice = MessageSecurity {
            sign: true,
            ..Default::default()
        };
        choice
            .recipient_keys
            .insert("D@example.org".into(), "DD".into());
        choice
            .recipient_keys
            .insert("c@example.org".into(), String::new());
        let policy = choice.applied(&account);
        assert!(policy.sign_by_default && !policy.require_encryption);
        assert_eq!(policy.signing_fingerprint, "AA");
        assert_eq!(
            policy.recipient_keys.keys().collect::<Vec<_>>(),
            ["b@example.org", "d@example.org"]
        );
    }

    #[test]
    fn only_public_keys_are_taken_from_mail() {
        assert!(key_attachment(Some("Ann.ASC"), None));
        assert!(key_attachment(None, Some("application/pgp-keys")));
        assert!(!key_attachment(Some("photo.png"), Some("image/png")));
        let public = b"-----BEGIN PGP PUBLIC KEY BLOCK-----\nx\n";
        assert!(public_keys_only(public));
        let both = [public.as_slice(), b"-----BEGIN PGP PRIVATE KEY BLOCK-----"].concat();
        assert!(!public_keys_only(&both));
        assert!(!public_keys_only(b"-----BEGIN PGP SIGNATURE-----"));
    }

    #[test]
    fn only_usable_keys_that_name_the_address_are_offered() {
        let line = |validity, expiry, capabilities, fingerprint: &str, uid| {
            format!(
                "pub:{validity}:3072:1:0123456789ABCDEF:1700000000:{expiry}::-:::{capabilities}::::::23::0:\n\
                 fpr:::::::::{fingerprint}:\n\
                 uid:{validity}::::1700000000::HASH::{uid}::::::::::0:\n"
            )
        };
        let ann = "Ann <ann@example.org>";
        let listing = [
            line('-', "", "escESC", &"A".repeat(40), ann),
            line('r', "", "escESC", &"B".repeat(40), ann),
            line('-', "1700000001", "escESC", &"C".repeat(40), ann),
            line('-', "", "scSC", &"D".repeat(40), ann),
            line(
                '-',
                "",
                "escESC",
                &"E".repeat(40),
                "Joann <joann@example.org>",
            ),
        ]
        .concat();
        let found = encryption_keys(&listing, "ANN@example.org", 1_800_000_000);
        assert_eq!(
            found
                .iter()
                .map(|key| key.fingerprint.as_str())
                .collect::<Vec<_>>(),
            ["A".repeat(40)]
        );
    }
}
