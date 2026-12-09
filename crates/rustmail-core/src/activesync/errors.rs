//! Short, plain texts for what goes wrong with an ActiveSync account, shown
//! in the account's sync status (Settings, the status line, the account list).
//!
//! The protocol reports trouble as a `Status` number inside the answer (its
//! meaning depends on the command) or as an HTTP status. The code that sends
//! a command words its own error as "The server refused the change (Sync
//! status 7)."; [`friendly`] adds what the number means to such a text, so
//! every command gets the same wording without each one carrying a table.
//!
//! The meanings are from the public protocol documents (MS-ASCMD, the common
//! status codes and the `Sync` / `FolderSync` status tables), written down
//! from memory and not checked against a real server. A number that is not in
//! a table is left as it was: the text still names the status.

use crate::error::CoreError;

/// What the sync status shows for `error`.
pub fn friendly(error: &CoreError) -> String {
    match error {
        CoreError::NeedsReauth => "The server did not accept the user name or password. \
             Check them in the account settings."
            .into(),
        CoreError::Offline => "The server could not be reached. Rustmail will try again.".into(),
        CoreError::Network(text) | CoreError::Auth(text) | CoreError::Tls(text) => {
            explain_status(text)
        }
        other => explain_status(&other.to_string()),
    }
}

/// `text` with the meaning of a trailing "status N" added inside its
/// parentheses, when the number is known for that command.
pub fn explain_status(text: &str) -> String {
    let Some(at) = text.find("status ") else {
        return text.to_owned();
    };
    let digits_at = at + "status ".len();
    let digits: String = text[digits_at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return text.to_owned();
    }
    let Ok(code) = digits.parse::<u32>() else {
        return text.to_owned();
    };
    // The word before "status" names the command ("Sync", "FolderSync", ...).
    let before = text[..at].trim_end();
    let command = before
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or("");
    let Some(meaning) = status_meaning(command, code) else {
        return text.to_owned();
    };
    let end = digits_at + digits.len();
    format!("{}: {}{}", &text[..end], meaning, &text[end..])
}

/// The meaning of status `code` of `command` (the word the text uses for it).
pub fn status_meaning(command: &str, code: u32) -> Option<&'static str> {
    if code >= 100 {
        return common_status(code);
    }
    match command {
        "FolderSync" => match code {
            9 => Some("the folder list key was not accepted, the folders are read again"),
            10 => Some("the server found the request incomplete"),
            11 => Some("the server found the request not valid"),
            _ => None,
        },
        // `Sync`, the collection part of it and the item changes.
        "Sync" | "collection" | "" => match code {
            3 => Some("the sync key was not accepted, the folder is read again"),
            4 => Some("the server did not understand the request"),
            5 => Some("the server had an error, it will be tried again"),
            6 => Some("the server could not process the item (a conversion or content error)"),
            7 => Some("the item changed on the server meanwhile; the server's copy wins"),
            8 => Some("the item no longer exists on the server"),
            9 => Some("the server is out of disk space"),
            12 => Some("the folder list changed on the server"),
            13 => Some("the server found the request incomplete"),
            16 => Some("the server cannot do this now, it will be tried again"),
            _ => None,
        },
        _ => None,
    }
}

/// The status codes every command shares (101 and up).
fn common_status(code: u32) -> Option<&'static str> {
    Some(match code {
        101..=103 => "the server did not understand the request",
        108 => "the device ID is missing or not valid",
        109 => "the device type is missing or not valid",
        110 => "the server had an error",
        111 => "the server is busy, it will be tried again",
        112 => "the server's directory refused access",
        113 => "the mailbox is full",
        114 => "the mailbox server is offline",
        115 => "the number of messages you may send is used up",
        116 => "a recipient could not be found",
        118 => "the message was sent before",
        119 => "the message has no recipient",
        120 => "the server could not hand the message on",
        122 => "an attachment is too large for the server",
        123 => "this user has no mailbox",
        126 => "ActiveSync is switched off for this user",
        127 => "the mailbox moved to a new server; check the server address",
        128 => "the mailbox is on an older server that cannot sync",
        129 => "this device is blocked for this user",
        130 => "access was refused",
        131 => "the account is disabled",
        132..=136 => "the server's sync state is not usable, the folder is read again",
        137 => "the server does not support this command",
        138 => "the server is too old for the protocol version Rustmail uses",
        139 => "the server wants policies that Rustmail cannot meet",
        140 => "the server asked for a remote wipe; Rustmail never does that",
        141 => "the device is not provisioned yet",
        142 => "the server's policy changed, the device is provisioned again",
        143 => "the policy key is not valid, the device is provisioned again",
        144 => "the server does not allow devices managed elsewhere",
        149 => "the item was not found",
        150 => "the server has too many folders",
        151 => "the server found no folders",
        164 => "the server does not support the body type asked for",
        165 => "the server wants information about the device first",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_gets_its_meaning_inside_the_sentence() {
        assert_eq!(
            explain_status("The server refused the change (Sync status 7)."),
            "The server refused the change (Sync status 7: the item changed on the server \
             meanwhile; the server's copy wins)."
        );
        assert_eq!(
            explain_status("The server could not list the folders (FolderSync status 9)."),
            "The server could not list the folders (FolderSync status 9: the folder list key \
             was not accepted, the folders are read again)."
        );
    }

    #[test]
    fn the_shared_codes_apply_to_every_command() {
        assert!(
            explain_status("The server refused the message (send status 140).")
                .contains("remote wipe; Rustmail never does that")
        );
        assert!(explain_status("(ItemOperations status 126)").contains("switched off"));
    }

    #[test]
    fn an_unknown_number_or_a_text_without_one_stays_as_it_was() {
        for text in [
            "The server refused the change (Sync status 99).",
            "The server is busy; try again in a few minutes.",
            "status",
            "(Sync status )",
        ] {
            assert_eq!(explain_status(text), text);
        }
    }

    #[test]
    fn small_codes_of_another_command_are_not_guessed() {
        // 7 means a conflict for Sync only.
        assert_eq!(
            explain_status("Could not search (Search status 7)."),
            "Could not search (Search status 7)."
        );
    }

    #[test]
    fn the_account_errors_have_their_own_words() {
        assert!(friendly(&CoreError::NeedsReauth).contains("user name or password"));
        assert!(friendly(&CoreError::Offline).contains("could not be reached"));
        assert_eq!(
            friendly(&CoreError::Network("The server is busy.".into())),
            "The server is busy."
        );
        assert!(
            friendly(&CoreError::Network("(Sync status 3)".into()))
                .contains("folder is read again")
        );
    }

    #[test]
    fn every_listed_code_has_a_short_text() {
        for code in 101..=151 {
            if let Some(text) = common_status(code) {
                assert!(text.len() < 90, "{code}: {text}");
            }
        }
    }
}
