//! Choosing newsgroups from the list a news server offers, inside the account
//! form. The form keeps the subscriptions as text (`advanced.news_groups`);
//! this module searches the server's list and toggles single groups in that
//! text, so the text stays the one place that decides what is subscribed.
use super::*;
use rustmail_core::nntp::client::parse_group_list;
use std::collections::HashSet;

/// Rows shown at once. A server can offer tens of thousands of groups; the
/// search narrows them down.
const MAX_SHOWN: usize = 300;

/// What the server listed for the last search and how many rows are shown.
type Listed = std::sync::Arc<std::sync::Mutex<(Vec<(String, String)>, usize)>>;

/// The wildmat sent to the server for what the user typed: nothing for an
/// empty search, the text as it is when it has `*` or `?`, otherwise the text
/// as a part of the name. Characters a group name cannot have are dropped.
pub(super) fn search_pattern(text: &str) -> Option<String> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '_' | '*' | '?'))
        .collect();
    if cleaned.is_empty() {
        None
    } else if cleaned.contains(['*', '?']) {
        Some(cleaned)
    } else {
        Some(format!("*{cleaned}*"))
    }
}

/// The subscription text with `name` added, or removed when it is already
/// there (case does not matter). Words that are not group names stay.
pub(super) fn toggled_groups(text: &str, name: &str) -> String {
    let (valid, invalid) = parse_group_list(text);
    let mut groups: Vec<String> = Vec::new();
    let mut removed = false;
    for group in valid {
        if group.eq_ignore_ascii_case(name) {
            removed = true;
        } else if !groups.iter().any(|seen| seen.eq_ignore_ascii_case(&group)) {
            groups.push(group);
        }
    }
    if !removed {
        groups.push(name.to_owned());
    }
    groups.extend(invalid);
    groups.join(", ")
}

/// The rows to show for the server's list: name, description and whether the
/// group is already subscribed; and whether the list was cut short.
pub(super) fn choices(
    list: &[(String, String)],
    subscribed: &str,
    shown: usize,
) -> (Vec<(String, String, bool)>, bool) {
    let (valid, _) = parse_group_list(subscribed);
    let picked: HashSet<String> = valid.iter().map(|g| g.to_ascii_lowercase()).collect();
    let rows = list
        .iter()
        .take(shown)
        .map(|(name, description)| {
            (
                name.clone(),
                description.clone(),
                picked.contains(&name.to_ascii_lowercase()),
            )
        })
        .collect();
    (rows, list.len() > shown)
}

fn model(rows: Vec<(String, String, bool)>) -> ModelRc<NewsGroupChoice> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|(name, description, picked)| NewsGroupChoice {
                name: name.into(),
                description: description.into(),
                picked,
            })
            .collect::<Vec<_>>(),
    ))
}

/// One letter, digit, dot, dash, plus or underscore: what a group name is
/// made of, so what type-ahead takes.
fn is_name_char(text: &str) -> bool {
    let mut chars = text.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
}

/// The index of the first name that starts with `prefix` (compared without
/// regard to case), or -1.
fn first_with_prefix(names: impl Iterator<Item = String>, prefix: &str) -> i32 {
    let prefix = prefix.to_lowercase();
    if prefix.is_empty() {
        return -1;
    }
    names
        .map(|name| name.to_lowercase())
        .position(|name| name.starts_with(&prefix))
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let weak = app.as_weak();
    let state = Rc::clone(state);
    let runtime = Rc::clone(runtime);
    // Everything the server listed for the last search, and how many rows of
    // it are shown; "Show more groups" raises the count.
    let listed: Listed =
        std::sync::Arc::new(std::sync::Mutex::new((Vec::new(), MAX_SHOWN)));
    app.global::<GroupFindUi>().on_is_name_char(|text| is_name_char(text.as_str()));
    app.global::<GroupFindUi>().on_find(|rows, prefix| {
        first_with_prefix(rows.iter().map(|row| row.name.to_string()), prefix.as_str())
    });
    app.on_news_group_action(move |action, value| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        match action.as_str() {
            "toggle" | "more" => {
                let mut advanced = app.get_advanced();
                let text = if action.as_str() == "toggle" {
                    toggled_groups(advanced.news_groups.as_str(), value.as_str())
                } else {
                    advanced.news_groups.to_string()
                };
                let mut listed = listed.lock().unwrap_or_else(|e| e.into_inner());
                if action.as_str() == "more" {
                    listed.1 += MAX_SHOWN;
                }
                // The same rows with their flags set from the new text.
                advanced.news_groups = text.clone().into();
                let (rows, cut) = choices(&listed.0, &text, listed.1);
                advanced.news_group_choices = model(rows);
                advanced.news_groups_more = cut;
                app.set_advanced(advanced);
                if action.as_str() == "more" {
                    app.set_sync_status(if cut {
                        UiMessage::detail(
                            "Showing {} newsgroups. Narrow the search or show more to see the others.",
                            listed.1,
                        )
                    } else {
                        UiMessage::plain("Newsgroups loaded.")
                    });
                }
            }
            "browse" => {
                if app.get_advanced().news_groups_busy {
                    return;
                }
                let host = app.get_imap_host().trim().to_owned();
                if host.is_empty() {
                    app.set_sync_status(UiMessage::plain("Enter the news server first."));
                    return;
                }
                let security = rustmail_core::models::ConnectionSecurity::parse(
                    app.get_imap_security().as_str(),
                )
                .unwrap_or_default();
                let port_text = app.get_imap_port().trim().to_owned();
                let port = if port_text.is_empty() {
                    if security == rustmail_core::models::ConnectionSecurity::Tls {
                        563
                    } else {
                        119
                    }
                } else {
                    match port_text.parse::<u16>() {
                        Ok(port) if port > 0 => port,
                        _ => {
                            app.set_sync_status(UiMessage::plain(
                                "News server port must be between 1 and 65535.",
                            ));
                            return;
                        }
                    }
                };
                let mut connection = rustmail_core::models::MailConnectionSettings {
                    imap_security: security,
                    trusted_certificate_pem: app.get_trusted_certificate_pem().to_string(),
                    ..Default::default()
                };
                if let Err(error) = account_controller::apply_advanced_options(
                    &app.get_advanced(),
                    &mut connection,
                ) {
                    app.set_sync_status(error.message());
                    return;
                }
                let Some(core) = state.borrow().core.clone() else {
                    app.set_sync_status(UiMessage::plain(
                        "Local mail data is unavailable. Retry startup.",
                    ));
                    return;
                };
                let args = AddPasswordAccountArgs {
                    // An existing account's stored login is used when the
                    // password field is left empty.
                    email: app.get_account_email().to_string(),
                    display_name: None,
                    username: app.get_account_username().to_string(),
                    password: app.get_account_password().to_string(),
                    mail_protocol: MailProtocol::News,
                    jmap_url: String::new(),
                    imap_host: host,
                    imap_port: port,
                    smtp_host: String::new(),
                    smtp_port: 0,
                    connection,
                    smtp_password: None,
                    client_key_pem: None,
                };
                let pattern = search_pattern(value.as_str());
                let mut advanced = app.get_advanced();
                advanced.news_groups_busy = true;
                app.set_advanced(advanced);
                app.set_sync_status(UiMessage::plain("Loading the newsgroups…"));
                let weak = app.as_weak();
                let listed = std::sync::Arc::clone(&listed);
                runtime.spawn(async move {
                    let result = core.list_news_groups(args, pattern).await;
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        let mut advanced = app.get_advanced();
                        advanced.news_groups_busy = false;
                        match result {
                            Ok(list) => {
                                let (rows, cut) =
                                    choices(&list, advanced.news_groups.as_str(), MAX_SHOWN);
                                *listed.lock().unwrap_or_else(|e| e.into_inner()) = (list, MAX_SHOWN);
                                advanced.news_groups_more = cut;
                                let empty = rows.is_empty();
                                advanced.news_group_choices = model(rows);
                                app.set_advanced(advanced);
                                app.set_sync_status(if empty {
                                    UiMessage::plain("No newsgroups match that search.")
                                } else if cut {
                                    UiMessage::detail(
                                        "Showing {} newsgroups. Narrow the search or show more to see the others.",
                                        MAX_SHOWN,
                                    )
                                } else {
                                    UiMessage::plain("Newsgroups loaded.")
                                });
                            }
                            Err(error) => {
                                app.set_advanced(advanced);
                                app.set_sync_status(UiMessage::detail(
                                    "Could not list the newsgroups: {}",
                                    error,
                                ));
                            }
                        }
                    });
                });
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn type_ahead_finds_the_first_group_with_the_typed_start() {
        use super::{first_with_prefix, is_name_char};
        let names = || ["alt.test", "comp.lang.c", "Comp.Lang.Rust", "rec.food"].map(String::from).into_iter();
        assert_eq!(first_with_prefix(names(), "comp"), 1);
        assert_eq!(first_with_prefix(names(), "COMP.LANG.R"), 2);
        assert_eq!(first_with_prefix(names(), "rec.f"), 3);
        assert_eq!(first_with_prefix(names(), "zzz"), -1);
        assert_eq!(first_with_prefix(names(), ""), -1);
        assert!(is_name_char("a") && is_name_char("7") && is_name_char(".") && is_name_char("-"));
        assert!(!is_name_char(" ") && !is_name_char("ab") && !is_name_char("") && !is_name_char("\t"));
    }

    use super::*;

    #[test]
    fn a_search_becomes_a_wildmat_without_characters_a_group_cannot_have() {
        assert_eq!(search_pattern("  "), None);
        assert_eq!(search_pattern("rust").as_deref(), Some("*rust*"));
        assert_eq!(search_pattern("comp.lang.*").as_deref(), Some("comp.lang.*"));
        assert_eq!(search_pattern("a b\r\nLIST").as_deref(), Some("*abLIST*"));
    }

    #[test]
    fn toggling_a_group_adds_or_removes_it_and_keeps_other_words() {
        assert_eq!(toggled_groups("", "alt.test"), "alt.test");
        assert_eq!(
            toggled_groups("comp.lang.rust alt.test", "ALT.test"),
            "comp.lang.rust"
        );
        assert_eq!(
            toggled_groups("comp.lang.rust", "alt.test"),
            "comp.lang.rust, alt.test"
        );
        // A word that is not a group name is not lost.
        assert_eq!(toggled_groups("bad/name", "alt.test"), "alt.test, bad/name");
    }

    #[test]
    fn the_list_marks_subscribed_groups_and_is_cut_at_the_row_limit() {
        let list: Vec<(String, String)> = (0..MAX_SHOWN + 5)
            .map(|n| (format!("alt.g{n}"), String::new()))
            .collect();
        let (rows, cut) = choices(&list, "ALT.G1, alt.g2", MAX_SHOWN);
        assert!(cut);
        assert_eq!(rows.len(), MAX_SHOWN);
        assert!(rows[1].2 && rows[2].2 && !rows[0].2 && !rows[3].2);
        assert!(!choices(&list[..3], "", MAX_SHOWN).1);
        // Showing more takes the next rows, and the last page is not cut.
        assert_eq!(choices(&list, "", MAX_SHOWN * 2).0.len(), MAX_SHOWN + 5);
        assert!(!choices(&list, "", MAX_SHOWN * 2).1);
    }
}
