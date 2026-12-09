//! The organization's address list over ActiveSync: `Search` in the global
//! address list (store `GAL`) and `ResolveRecipients`, both read only.
//!
//! The composer asks [`Core::directory_search`] while the user types a
//! recipient. The answer is kept in memory per account (the same cache the
//! Microsoft 365 directory uses, never stored on disk) and shown as
//! suggestions. A server that does not offer `Search`, or refuses it, is asked
//! through `ResolveRecipients` instead, which resolves a name or a part of one.

use super::session::Session;
use super::wbxml::Node;
use crate::Core;
use crate::error::{CoreError, Result};
use crate::models::MailProtocol;

/// Most hits one search returns (the server's own range limit is 100).
const MAX_HITS: usize = 50;
/// Longest query sent.
const MAX_QUERY: usize = 128;
/// Most names one `ResolveRecipients` request carries (the protocol allows 20).
const MAX_RESOLVE: usize = 20;
/// Most matches kept for one name.
const MAX_AMBIGUOUS: usize = 9;

/// What the server made of one name or address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRecipient {
    /// What was asked.
    pub query: String,
    /// `ResolveRecipients` status: `1` resolved, `2` and `3` several people,
    /// `4` nobody, `5` and `6` a server problem.
    pub status: String,
    /// (display name, address) of each person found.
    pub matches: Vec<(String, String)>,
}

fn clean_query(query: &str) -> String {
    query
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_QUERY)
        .collect()
}

fn hit(name: &str, email: &str) -> Option<(String, String)> {
    let email = super::contacts::email_address(email)?;
    let name = name.trim();
    Some((
        if name.is_empty() {
            email.clone()
        } else {
            name.chars().take(256).collect()
        },
        email,
    ))
}

/// Search the global address list: (name, address) pairs, read only.
pub(crate) async fn gal_search(
    session: &mut Session,
    query: &str,
    limit: usize,
) -> Result<Vec<(String, String)>> {
    let query = clean_query(query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, MAX_HITS);
    let request = Node::el("Search", "Search").with(
        Node::el("Search", "Store")
            .with(Node::text("Search", "Name", "GAL"))
            .with(Node::text("Search", "Query", query))
            .with(Node::el("Search", "Options").with(Node::text(
                "Search",
                "Range",
                format!("0-{}", limit - 1),
            ))),
    );
    let answer = session
        .run("Search", Some(&request))
        .await?
        .ok_or_else(|| CoreError::Network("The server sent an empty Search answer.".into()))?;
    if !answer.is("Search", "Search") {
        return Err(CoreError::Network(
            "The Search answer is not a Search document.".into(),
        ));
    }
    if let Some(status) = answer.child_text("Search", "Status")
        && status != "1"
    {
        return Err(CoreError::Network(format!(
            "The server refused the address list search (status {status})."
        )));
    }
    let store = answer
        .child("Search", "Response")
        .and_then(|response| response.child("Search", "Store"))
        .ok_or_else(|| CoreError::Network("The Search answer has no result.".into()))?;
    if let Some(status) = store.child_text("Search", "Status")
        && status != "1"
    {
        return Err(CoreError::Network(format!(
            "The address list search failed (status {status})."
        )));
    }
    let mut hits: Vec<(String, String)> = Vec::new();
    for result in store.children_named("Search", "Result") {
        let Some(properties) = result.child("Search", "Properties") else {
            continue;
        };
        let name = properties.child_text("GAL", "DisplayName").unwrap_or("");
        let email = properties.child_text("GAL", "EmailAddress").unwrap_or("");
        if let Some((name, email)) = hit(name, email)
            && !hits
                .iter()
                .any(|(_, known)| known.eq_ignore_ascii_case(&email))
        {
            hits.push((name, email));
        }
        if hits.len() >= limit {
            break;
        }
    }
    Ok(hits)
}

/// Resolve names or addresses (`ResolveRecipients`): up to 20 at a time.
pub(crate) async fn resolve_recipients(
    session: &mut Session,
    names: &[String],
) -> Result<Vec<ResolvedRecipient>> {
    let asked: Vec<String> = names
        .iter()
        .map(|name| clean_query(name))
        .filter(|name| !name.is_empty())
        .take(MAX_RESOLVE)
        .collect();
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    let mut request = Node::el("ResolveRecipients", "ResolveRecipients");
    for name in &asked {
        request.push(Node::text("ResolveRecipients", "To", name.clone()));
    }
    request.push(Node::el("ResolveRecipients", "Options").with(Node::text(
        "ResolveRecipients",
        "MaxAmbiguousRecipients",
        MAX_AMBIGUOUS.to_string(),
    )));
    let answer = session
        .run("ResolveRecipients", Some(&request))
        .await?
        .ok_or_else(|| {
            CoreError::Network("The server sent an empty ResolveRecipients answer.".into())
        })?;
    if !answer.is("ResolveRecipients", "ResolveRecipients") {
        return Err(CoreError::Network(
            "The answer is not a ResolveRecipients document.".into(),
        ));
    }
    if let Some(status) = answer.child_text("ResolveRecipients", "Status")
        && status != "1"
    {
        return Err(CoreError::Network(format!(
            "The server could not resolve the names (status {status})."
        )));
    }
    let mut out = Vec::new();
    for response in answer.children_named("ResolveRecipients", "Response") {
        let query = response
            .child_text("ResolveRecipients", "To")
            .unwrap_or("")
            .to_owned();
        let mut matches = Vec::new();
        for recipient in response.children_named("ResolveRecipients", "Recipient") {
            let name = recipient
                .child_text("ResolveRecipients", "DisplayName")
                .unwrap_or("");
            let email = recipient
                .child_text("ResolveRecipients", "EmailAddress")
                .unwrap_or("");
            if let Some(found) = hit(name, email)
                && !matches.contains(&found)
            {
                matches.push(found);
            }
            if matches.len() >= MAX_AMBIGUOUS {
                break;
            }
        }
        out.push(ResolvedRecipient {
            query,
            status: response
                .child_text("ResolveRecipients", "Status")
                .unwrap_or("")
                .to_owned(),
            matches,
        });
        if out.len() >= MAX_RESOLVE {
            break;
        }
    }
    Ok(out)
}

impl Core {
    /// An ActiveSync session for a stored account (no connection test: the
    /// saved protocol version and policy key are used, and a server that
    /// wants provisioning again is provisioned on the way).
    async fn activesync_session(&self, account_id: i64) -> Result<Session> {
        let config = self
            .db
            .read(move |conn| crate::db::repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.mail_protocol != MailProtocol::ActiveSync {
            return Err(CoreError::Other(
                "this account is not an ActiveSync account".into(),
            ));
        }
        let params = super::sync::client_params(&self.credentials, &config).await?;
        Session::open(self.db.clone(), account_id, params).await
    }

    /// Whether the account has an organization directory the composer can ask
    /// (Microsoft 365 or ActiveSync).
    pub async fn has_directory_search(&self, account_id: i64) -> bool {
        self.db
            .read(move |conn| crate::db::repo::accounts::get_config(conn, account_id))
            .await
            .ok()
            .flatten()
            .is_some_and(|config| {
                matches!(
                    config.mail_protocol,
                    MailProtocol::Exchange | MailProtocol::ActiveSync
                )
            })
    }

    /// Look people up in the organization directory of a Microsoft 365 or
    /// ActiveSync account (read only): (name, address) pairs, also kept in
    /// memory for [`Core::directory_suggestions`].
    pub async fn directory_search(
        &self,
        account_id: i64,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        let protocol = self
            .db
            .read(move |conn| crate::db::repo::accounts::get_config(conn, account_id))
            .await?
            .map(|config| config.mail_protocol);
        match protocol {
            Some(MailProtocol::ActiveSync) => {
                self.activesync_directory_search(account_id, query, limit)
                    .await
            }
            _ => {
                self.exchange_directory_search(account_id, query, limit)
                    .await
            }
        }
    }

    /// Search the global address list of an ActiveSync account; a server
    /// without `Search` (or one that refuses it) is asked through
    /// `ResolveRecipients`.
    pub async fn activesync_directory_search(
        &self,
        account_id: i64,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        let mut session = self.activesync_session(account_id).await?;
        let hits = match gal_search(&mut session, query, limit).await {
            Ok(hits) => hits,
            Err(error @ (CoreError::NeedsReauth | CoreError::Auth(_) | CoreError::Offline)) => {
                return Err(error);
            }
            Err(_) => resolve_recipients(&mut session, &[query.to_owned()])
                .await?
                .into_iter()
                .flat_map(|resolved| resolved.matches)
                .take(limit.clamp(1, MAX_HITS))
                .collect(),
        };
        crate::exchange::remember_directory(account_id, &hits);
        Ok(hits)
    }

    /// Resolve names or addresses against the server's directory (up to 20),
    /// for checking what a user typed into a recipient field.
    pub async fn activesync_resolve_recipients(
        &self,
        account_id: i64,
        names: Vec<String>,
    ) -> Result<Vec<ResolvedRecipient>> {
        let mut session = self.activesync_session(account_id).await?;
        resolve_recipients(&mut session, &names).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_trimmed_cleaned_and_bounded() {
        assert_eq!(clean_query("  an\nn  "), "ann");
        assert_eq!(clean_query(&"x".repeat(1000)).chars().count(), MAX_QUERY);
        assert_eq!(clean_query("   "), "");
    }

    #[test]
    fn a_hit_needs_an_address_and_falls_back_to_it_as_the_name() {
        assert_eq!(
            hit("Ann Lee", "\"Ann\" <ann@example.org>"),
            Some(("Ann Lee".into(), "ann@example.org".into()))
        );
        assert_eq!(
            hit("", "ann@example.org"),
            Some(("ann@example.org".into(), "ann@example.org".into()))
        );
        assert_eq!(hit("Ann", "no address"), None);
    }
}
