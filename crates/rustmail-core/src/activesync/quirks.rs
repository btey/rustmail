//! What a server offers and how Rustmail adapts to a server that offers less.
//!
//! ActiveSync servers differ more than the protocol documents suggest. This
//! module keeps the decisions in one place so each is written down once and
//! tested. Only differences that follow from the protocol itself are listed
//! (the version in use and the command list the server announces in
//! `OPTIONS`); nothing is keyed on a product name, because the product names
//! and their behaviour were not checked against real servers.
//!
//! | Situation | What Rustmail does | Where |
//! |---|---|---|
//! | Version 12.x: `Sync` wants a `Class` element naming the data kind | sends `Class` for 12.x only | [`sync_needs_class`] |
//! | Version 12.x: sending needs 14.0 or newer | refuses a send with a clear text | `send.rs` |
//! | Version below 16.0: no drafts on the server | drafts stay on this computer | `send.rs` |
//! | Version 2.5: no `AirSyncBase` bodies | not offered (12.1 is the oldest version used) | [`supports_body_preference`] |
//! | `SmartReply` or `SmartForward` missing from the command list | a reply or forward is sent whole with `SendMail` | `send.rs` |
//! | `Provision` missing from the command list | the device is not provisioned | `session.rs` |
//! | `ItemOperations` missing | not checked beforehand: the fetch fails, the cut text stays with a note | `mail.rs` |
//! | `MoveItems`, `MeetingResponse`, `Ping` missing | not checked beforehand: the command is tried and its failure is shown (a move under the failed changes); polling covers a missing `Ping` | `mail_actions.rs`, `calendar/` |
//! | `Search` refused | the address list is asked through `ResolveRecipients` | `directory.rs` |
//! | A server that sends more items than `WindowSize` asked for | the whole answer is taken, up to the limits of `wbxml::Limits` and the 48 MiB response cap; an answer over them fails the cycle with a clear text and the sync key does not move | `client.rs`, `wbxml.rs` |
//! | A server that answers with an empty body | read as "nothing changed" | `client.rs` |
//!
//! [`Capabilities::missing`] lists what a server did not announce, in words,
//! for the places that want to tell the user beforehand.

use super::client::ServerInfo;

/// Whether the server named itself like Microsoft Exchange: its
/// `MS-Server-ActiveSync` value is a plain dotted number ("15.2", "14.3").
/// Informational only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Exchange,
    Other,
}

/// The commands a server announced and the version in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub version: String,
    pub family: Family,
    pub item_operations: bool,
    pub smart_reply: bool,
    pub move_items: bool,
    pub search: bool,
    pub resolve_recipients: bool,
    pub meeting_response: bool,
    pub ping: bool,
    pub provision: bool,
}

impl Capabilities {
    /// What `info` (from `OPTIONS`) and the negotiated `version` allow.
    pub fn of(info: &ServerInfo, version: &str) -> Self {
        Self {
            version: version.to_owned(),
            family: family_of(&info.server_version),
            item_operations: info.supports("ItemOperations"),
            smart_reply: info.supports("SmartReply") && info.supports("SmartForward"),
            move_items: info.supports("MoveItems"),
            search: info.supports("Search"),
            resolve_recipients: info.supports("ResolveRecipients"),
            meeting_response: info.supports("MeetingResponse"),
            ping: info.supports("Ping"),
            provision: info.supports("Provision"),
        }
    }

    /// The things this server cannot do, in plain words for the sync status
    /// (empty when it offers everything Rustmail uses).
    pub fn missing(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !self.item_operations {
            missing.push("fetching long messages and attachments");
        }
        if !self.smart_reply {
            missing.push("replying without sending the original again");
        }
        if !self.move_items {
            missing.push("moving messages");
        }
        if !self.search && !self.resolve_recipients {
            missing.push("the address list");
        }
        if !self.meeting_response {
            missing.push("answering invitations");
        }
        if !self.ping {
            missing.push("push (the server is polled)");
        }
        missing
    }
}

fn family_of(server_version: &str) -> Family {
    let value = server_version.trim();
    let dotted = !value.is_empty()
        && value.split('.').all(|part| {
            !part.is_empty() && part.len() <= 6 && part.chars().all(|c| c.is_ascii_digit())
        });
    if dotted {
        Family::Exchange
    } else {
        Family::Other
    }
}

/// Version 12.x wants the `Class` element in a `Sync` collection; 14.0 and
/// later do not.
pub fn sync_needs_class(version: &str) -> bool {
    version.starts_with("12.")
}

/// `AirSyncBase` body preferences (plain text, HTML, MIME) exist from 12.0.
pub fn supports_body_preference(version: &str) -> bool {
    !version.starts_with("2.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(commands: &[&str], server: &str) -> ServerInfo {
        ServerInfo {
            versions: vec!["14.1".into()],
            commands: commands.iter().map(|c| (*c).to_owned()).collect(),
            server_version: server.into(),
        }
    }

    const ALL: &[&str] = &[
        "Sync",
        "FolderSync",
        "ItemOperations",
        "SmartReply",
        "SmartForward",
        "MoveItems",
        "Search",
        "ResolveRecipients",
        "MeetingResponse",
        "Ping",
        "Provision",
    ];

    #[test]
    fn a_full_command_list_misses_nothing() {
        let capabilities = Capabilities::of(&info(ALL, "14.3"), "14.1");
        assert!(capabilities.missing().is_empty());
        assert_eq!(capabilities.family, Family::Exchange);
        assert!(capabilities.provision);
    }

    #[test]
    fn each_missing_command_is_named() {
        let some: Vec<&str> = ALL
            .iter()
            .copied()
            .filter(|c| !matches!(*c, "ItemOperations" | "Ping" | "MoveItems"))
            .collect();
        let missing = Capabilities::of(&info(&some, ""), "14.1").missing();
        assert_eq!(
            missing,
            vec![
                "fetching long messages and attachments",
                "moving messages",
                "push (the server is polled)"
            ]
        );
    }

    #[test]
    fn smart_reply_needs_both_commands() {
        let only_reply: Vec<&str> = ALL
            .iter()
            .copied()
            .filter(|c| *c != "SmartForward")
            .collect();
        assert!(!Capabilities::of(&info(&only_reply, ""), "14.1").smart_reply);
    }

    #[test]
    fn the_address_list_is_missing_only_without_both_ways() {
        let none: Vec<&str> = ALL
            .iter()
            .copied()
            .filter(|c| !matches!(*c, "Search" | "ResolveRecipients"))
            .collect();
        assert!(
            Capabilities::of(&info(&none, ""), "14.1")
                .missing()
                .contains(&"the address list")
        );
        let resolve_only: Vec<&str> = ALL.iter().copied().filter(|c| *c != "Search").collect();
        assert!(
            !Capabilities::of(&info(&resolve_only, ""), "14.1")
                .missing()
                .contains(&"the address list")
        );
    }

    #[test]
    fn the_server_family_comes_from_the_version_string() {
        assert_eq!(family_of("15.2"), Family::Exchange);
        assert_eq!(family_of("14.3.1.2"), Family::Exchange);
        assert_eq!(family_of(""), Family::Other);
        assert_eq!(family_of("Some Server 2.1"), Family::Other);
        assert_eq!(family_of("15..2"), Family::Other);
    }

    #[test]
    fn the_class_element_is_for_version_12_only() {
        assert!(sync_needs_class("12.1"));
        assert!(!sync_needs_class("14.1"));
        assert!(!sync_needs_class("16.0"));
        assert!(supports_body_preference("12.1"));
        assert!(!supports_body_preference("2.5"));
    }
}
