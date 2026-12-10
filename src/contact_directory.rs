//! Searching the organization's address list from the Contacts view: Microsoft
//! 365 and Exchange ActiveSync accounts (read only), asked on request. A
//! person found can be added to the local contacts.
use super::*;
use rustmail_core::models::{ContactExtras, ContactRecord, MailProtocol};

/// Most accounts asked, hits asked of each, and rows shown.
const MAX_ACCOUNTS: usize = 4;
const HITS_PER_ACCOUNT: usize = 10;
const MAX_ROWS: usize = 5;

/// Merge the answers of several accounts: the first spelling of an address
/// wins (case does not matter) and at most `MAX_ROWS` people stay.
pub(crate) fn merge_hits(answers: Vec<Vec<(String, String)>>) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for (name, email) in answers.into_iter().flatten() {
        if merged
            .iter()
            .any(|(_, seen)| seen.eq_ignore_ascii_case(&email))
        {
            continue;
        }
        merged.push((name, email));
        if merged.len() == MAX_ROWS {
            break;
        }
    }
    merged
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<ContactDirectoryUi>();
    ui.on_clear({
        let weak = app.as_weak();
        move || {
            if let Some(app) = weak.upgrade() {
                let ui = app.global::<ContactDirectoryUi>();
                ui.set_rows(ModelRc::default());
                ui.set_status_code(0);
            }
        }
    });
    let (weak, search_state, search_runtime) =
        (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_search(move |query| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<ContactDirectoryUi>();
        if ui.get_busy() {
            return;
        }
        let Some(core) = search_state.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        ui.set_busy(true);
        ui.set_status_code(0);
        let query = query.to_string();
        let weak = weak.clone();
        search_runtime.spawn(async move {
            let accounts: Vec<i64> = core
                .list_account_configs()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|config| {
                    matches!(
                        config.mail_protocol,
                        MailProtocol::Exchange | MailProtocol::ActiveSync
                    )
                })
                .map(|config| config.id)
                .take(MAX_ACCOUNTS)
                .collect();
            let mut answers = Vec::new();
            let mut failed = 0;
            for id in &accounts {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    core.directory_search(*id, &query, HITS_PER_ACCOUNT),
                )
                .await
                {
                    Ok(Ok(hits)) => answers.push(hits),
                    _ => failed += 1,
                }
            }
            let hits = merge_hits(answers);
            let none = accounts.is_empty();
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<ContactDirectoryUi>();
                ui.set_busy(false);
                ui.set_status_code(if none {
                    1
                } else if hits.is_empty() && failed > 0 {
                    3
                } else if hits.is_empty() {
                    2
                } else {
                    4
                });
                ui.set_rows(ModelRc::new(VecModel::from(
                    hits.into_iter()
                        .map(|(name, email)| DirectoryHit {
                            name: name.into(),
                            email: email.into(),
                        })
                        .collect::<Vec<_>>(),
                )));
            });
        });
    });
    let (weak, add_state, add_runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_add(move |index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(hit) = usize::try_from(index)
            .ok()
            .and_then(|i| app.global::<ContactDirectoryUi>().get_rows().row_data(i))
        else {
            return;
        };
        let Some(core) = add_state.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let name = if hit.name == hit.email {
            String::new()
        } else {
            hit.name.to_string()
        };
        let record = ContactRecord {
            id: 0,
            name,
            email: hit.email.to_string(),
            phone: String::new(),
            company: String::new(),
            job_title: String::new(),
            website: String::new(),
            birthday: String::new(),
            postal_address: String::new(),
            notes: String::new(),
            tags: String::new(),
            is_favorite: false,
            interactions: 0,
            last_interacted: None,
            account_ids: Vec::new(),
            is_managed: true,
            extras: ContactExtras::default(),
            has_photo: false,
        };
        let weak = weak.clone();
        add_runtime.spawn(async move {
            let result = core.save_contact_in_book(record, None).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.global::<ContactDirectoryUi>()
                    .set_status_code(if result.is_ok() { 5 } else { 6 });
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(name: &str, email: &str) -> (String, String) {
        (name.to_owned(), email.to_owned())
    }

    #[test]
    fn answers_are_merged_without_repeating_an_address_and_stop_at_five() {
        let merged = merge_hits(vec![
            vec![hit("Ana", "ana@x.org"), hit("Bo", "bo@x.org")],
            vec![hit("ANA", "ANA@x.org"), hit("Cy", "cy@x.org")],
        ]);
        assert_eq!(
            merged.iter().map(|(_, e)| e.as_str()).collect::<Vec<_>>(),
            ["ana@x.org", "bo@x.org", "cy@x.org"]
        );
        assert_eq!(merged[0].0, "Ana");
        let many: Vec<_> = (0..9).map(|i| hit("N", &format!("n{i}@x.org"))).collect();
        assert_eq!(merge_hits(vec![many]).len(), 5);
        assert!(merge_hits(vec![]).is_empty());
    }
}
