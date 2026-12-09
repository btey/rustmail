//! Map IMAP folders to roles: RFC 6154 special-use attributes first, then
//! Gmail-style names, then common-name heuristics.

use crate::imap::RemoteFolder;
use crate::models::roles;
use crate::repo::folders::FolderPermissions;

pub fn detect_role(folder: &RemoteFolder) -> Option<&'static str> {
    if folder.name.eq_ignore_ascii_case("INBOX") {
        return Some(roles::INBOX);
    }

    for attr in &folder.attributes {
        // Attributes are Debug-formatted and lowercased. imap-proto parses
        // RFC 6154 special-use into typed variants ("sent", "junk", ...);
        // servers it doesn't recognize come through as extension("\\sent").
        if attr == "sent" || attr.contains("\\sent") {
            return Some(roles::SENT);
        }
        if attr == "drafts" || attr.contains("\\drafts") {
            return Some(roles::DRAFTS);
        }
        if attr == "trash" || attr.contains("\\trash") {
            return Some(roles::TRASH);
        }
        if attr == "junk" || attr.contains("\\junk") {
            return Some(roles::SPAM);
        }
        if attr == "archive" || attr.contains("\\archive") {
            return Some(roles::ARCHIVE);
        }
        if attr == "all" || attr.contains("\\all") {
            return Some(roles::ALL);
        }
    }

    let last_segment = folder
        .delimiter
        .as_deref()
        .and_then(|d| folder.name.rsplit(d).next())
        .unwrap_or(&folder.name)
        .to_lowercase();
    let full = folder.name.to_lowercase();

    if full.starts_with("[gmail]") || full.starts_with("[google mail]") {
        return match last_segment.as_str() {
            "sent mail" => Some(roles::SENT),
            "drafts" => Some(roles::DRAFTS),
            "trash" | "bin" => Some(roles::TRASH),
            "spam" => Some(roles::SPAM),
            "all mail" => Some(roles::ALL),
            _ => None, // Starred/Important are views, not folders we sync
        };
    }

    match last_segment.as_str() {
        "sent" | "sent items" | "sent messages" | "sent-mail" => Some(roles::SENT),
        "drafts" | "draft" => Some(roles::DRAFTS),
        "trash" | "deleted" | "deleted items" | "deleted messages" | "bin" => Some(roles::TRASH),
        "spam" | "junk" | "junk mail" | "junk e-mail" => Some(roles::SPAM),
        "archive" | "archives" | "all mail" => Some(roles::ARCHIVE),
        _ => None,
    }
}

/// Roles a user may assign explicitly through account settings.
const OVERRIDABLE_ROLES: [&str; 5] = [
    roles::SENT,
    roles::DRAFTS,
    roles::TRASH,
    roles::SPAM,
    roles::ARCHIVE,
];

/// Like `detect_role`, but honours the account's explicit folder choices. A
/// chosen folder takes the role; any other folder that would auto-detect to
/// the same role loses it, so every role stays unique.
pub fn resolve_role(
    folder: &RemoteFolder,
    settings: &crate::models::MailConnectionSettings,
) -> Option<&'static str> {
    for role in OVERRIDABLE_ROLES {
        if settings.folder_override(role) == Some(folder.name.as_str()) {
            return Some(role);
        }
    }
    let detected = detect_role(folder)?;
    if settings.folder_override(detected).is_some() {
        return None;
    }
    Some(detected)
}

/// Should this folder be synced at all?
/// [`should_sync`] with the account's "subscribed folders only" choice: a
/// folder the user did not subscribe to is left out, except INBOX. `None`
/// (the option off, or no subscription list) leaves the answer unchanged.
pub fn should_sync_subscribed(
    folder: &RemoteFolder,
    role: Option<&str>,
    subscribed: Option<&std::collections::HashSet<String>>,
) -> bool {
    if !should_sync(folder, role) {
        return false;
    }
    match subscribed {
        Some(names) => {
            role == Some(crate::models::roles::INBOX)
                || folder.name.eq_ignore_ascii_case("INBOX")
                || names.contains(&folder.name)
        }
        None => true,
    }
}

/// Whether the person asked to leave this folder out of the sync. Names are
/// compared without regard to case, against the whole name or its last part.
/// INBOX is never left out.
pub fn is_skipped(folder: &RemoteFolder, skip: &[String]) -> bool {
    if skip.is_empty() || folder.name.eq_ignore_ascii_case("INBOX") {
        return false;
    }
    let last = folder
        .delimiter
        .as_deref()
        .filter(|d| !d.is_empty())
        .and_then(|d| folder.name.rsplit(d).next())
        .unwrap_or(&folder.name);
    skip.iter().any(|name| {
        let name = name.trim();
        !name.is_empty()
            && (folder.name.eq_ignore_ascii_case(name) || last.eq_ignore_ascii_case(name))
    })
}

pub fn should_sync(folder: &RemoteFolder, role: Option<&str>) -> bool {
    if folder
        .attributes
        .iter()
        .any(|attribute| attribute.contains("noselect") || attribute.contains("nonexistent"))
    {
        return false;
    }
    let full = folder.name.to_lowercase();
    // Gmail: skip label-folders without roles to avoid duplicate downloads;
    // everything lives in All Mail + INBOX + special folders.
    !((full.starts_with("[gmail]") || full.starts_with("[google mail]")) && role.is_none())
}

/// Project the mailbox operations that LIST can determine without issuing an
/// ACL round-trip for every mailbox. `\\NoInferiors` is authoritative for
/// child creation; rename/delete remain conservative for special-use and
/// non-selectable nodes, with the server still enforcing ACLs on mutation.
pub fn permissions(folder: &RemoteFolder, role: Option<&str>) -> FolderPermissions {
    let has_delimiter = folder
        .delimiter
        .as_deref()
        .is_some_and(|delimiter| !delimiter.is_empty());
    let no_inferiors = folder
        .attributes
        .iter()
        .any(|attribute| attribute.contains("noinferiors"));
    let selectable = should_sync(folder, role);
    FolderPermissions {
        can_create_children: has_delimiter && !no_inferiors,
        can_rename: selectable && role.is_none(),
        can_delete: selectable && role.is_none(),
    }
}

pub fn parent_name(folder: &RemoteFolder) -> Option<&str> {
    folder
        .delimiter
        .as_deref()
        .filter(|delimiter| !delimiter.is_empty())
        .and_then(|delimiter| folder.name.rsplit_once(delimiter))
        .map(|(parent, _)| parent)
        .filter(|parent| !parent.is_empty())
}

pub fn ancestor_names(folder: &RemoteFolder) -> Vec<String> {
    let Some(delimiter) = folder
        .delimiter
        .as_deref()
        .filter(|delimiter| !delimiter.is_empty())
    else {
        return Vec::new();
    };
    let mut ancestors = Vec::new();
    let mut current = folder.name.as_str();
    while let Some((parent, _)) = current.rsplit_once(delimiter) {
        if parent.is_empty() {
            break;
        }
        ancestors.push(parent.to_owned());
        current = parent;
    }
    ancestors
}

#[cfg(test)]
mod tests {
    #[test]
    fn folders_the_person_left_out_are_skipped_by_name_or_last_part_but_never_inbox() {
        let folder = |name: &str, delimiter: Option<&str>| RemoteFolder {
            name: name.into(),
            delimiter: delimiter.map(str::to_owned),
            attributes: Vec::new(),
        };
        let skip = vec![" Old mail ".to_owned(), "inbox".to_owned(), String::new()];
        assert!(is_skipped(&folder("Old Mail", Some("/")), &skip));
        assert!(is_skipped(&folder("Archive/old mail", Some("/")), &skip));
        assert!(!is_skipped(
            &folder("Archive/old mail/2019", Some("/")),
            &skip
        ));
        assert!(!is_skipped(&folder("Other", Some("/")), &skip));
        assert!(
            !is_skipped(&folder("INBOX", Some("/")), &skip),
            "INBOX stays"
        );
        assert!(!is_skipped(&folder("Old Mail", None), &[]));
        assert!(!is_skipped(&folder("x", None), &["".to_owned()]));
    }

    #[test]
    fn subscribed_only_keeps_inbox_and_subscribed_folders_and_nothing_else() {
        let folder = |name: &str, attributes: &[&str]| RemoteFolder {
            name: name.into(),
            delimiter: Some("/".into()),
            attributes: attributes.iter().map(|a| (*a).to_owned()).collect(),
        };
        let subscribed: std::collections::HashSet<String> = ["Sent", "Projects/Alpha"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let check =
            |name: &str, role: Option<&str>, set: Option<&std::collections::HashSet<String>>| {
                should_sync_subscribed(&folder(name, &[]), role, set)
            };
        assert!(check("Sent", None, Some(&subscribed)));
        assert!(check("Projects/Alpha", None, Some(&subscribed)));
        assert!(!check("Archive-2019", None, Some(&subscribed)));
        // INBOX always syncs, however the server spells it.
        assert!(check("INBOX", None, Some(&subscribed)));
        assert!(check("Inbox", None, Some(&subscribed)));
        // No list (option off, or the server has none): as before.
        assert!(check("Archive-2019", None, None));
        // A folder that cannot be selected stays out either way.
        assert!(!should_sync_subscribed(
            &folder("Sent", &["noselect"]),
            None,
            Some(&subscribed)
        ));
    }

    use super::*;

    fn folder(name: &str, attributes: &[&str]) -> RemoteFolder {
        RemoteFolder {
            name: name.into(),
            delimiter: Some("/".into()),
            attributes: attributes
                .iter()
                .map(|attribute| (*attribute).into())
                .collect(),
        }
    }

    #[test]
    fn explicit_folder_choice_wins_and_keeps_roles_unique() {
        let settings = crate::models::MailConnectionSettings {
            sent_folder: "Mail/Outgoing".into(),
            ..Default::default()
        };
        // The chosen folder takes the role even without special-use data.
        assert_eq!(
            resolve_role(&folder("Mail/Outgoing", &[]), &settings),
            Some(roles::SENT)
        );
        // The automatically detected Sent folder loses it.
        assert_eq!(resolve_role(&folder("Sent", &[]), &settings), None);
        // Other roles are unaffected.
        assert_eq!(
            resolve_role(&folder("Drafts", &[]), &settings),
            Some(roles::DRAFTS)
        );
        // No override: behaviour is identical to detection.
        let none = crate::models::MailConnectionSettings::default();
        assert_eq!(resolve_role(&folder("Sent", &[]), &none), Some(roles::SENT));
    }

    #[test]
    fn noselect_nodes_remain_valid_hierarchy_parents() {
        let year = folder("Archive/2025", &["noselect"]);
        let leaf = folder("Archive/2025/GitHub", &[]);

        assert!(!should_sync(&year, None));
        assert_eq!(parent_name(&year), Some("Archive"));
        assert_eq!(parent_name(&leaf), Some("Archive/2025"));
        assert!(permissions(&year, None).can_create_children);
        assert!(!permissions(&year, None).can_rename);
    }

    #[test]
    fn no_inferiors_disables_only_child_creation() {
        let leaf = folder("Projects", &["noinferiors"]);
        let capabilities = permissions(&leaf, None);
        assert!(!capabilities.can_create_children);
        assert!(capabilities.can_rename);
        assert!(capabilities.can_delete);
    }

    #[test]
    fn nonexistent_nodes_inherit_noselect_semantics() {
        let missing_parent = folder("Archive/2024", &["nonexistent", "haschildren"]);

        assert!(!should_sync(&missing_parent, None));
        assert_eq!(parent_name(&missing_parent), Some("Archive"));
    }

    #[test]
    fn top_level_and_flat_names_have_no_parent() {
        assert_eq!(parent_name(&folder("Archive", &[])), None);
        let mut flat = folder("Archive/2025", &[]);
        flat.delimiter = None;
        assert_eq!(parent_name(&flat), None);
    }

    #[test]
    fn missing_hierarchy_elements_can_be_reconstructed() {
        assert_eq!(
            ancestor_names(&folder("Archive/2025/GitHub", &[])),
            ["Archive/2025", "Archive"]
        );
    }
}
