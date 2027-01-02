//! The composer's Sign and Encrypt switches and the keys chosen for one
//! message.

use std::cell::RefCell;
use std::rc::Rc;

use rustmail_core::compose_security::{KeyChoice, MessageSecurity};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::compose_controller::{self, ComposeIntent};
use crate::ui_message::AppWindowMessages as _;
use crate::{AppWindow, ComposeFile, ComposeSecurityUi, RecipientKeyRow, UiMessage};

/// Four characters at a time, to be compared by eye.
fn grouped(fingerprint: &str) -> String {
    fingerprint
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A key in a list: its name and the end of its fingerprint.
fn label(key: &KeyChoice) -> String {
    let end = &key.fingerprint[key.fingerprint.len().saturating_sub(16)..];
    format!("{} · {}", key.name, grouped(end))
}

fn strings(values: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        values
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

fn rows(ui: &ComposeSecurityUi<'_>) -> Vec<RecipientKeyRow> {
    let model = ui.get_recipients();
    (0..model.row_count())
        .filter_map(|at| model.row_data(at))
        .collect()
}

/// The fingerprint a row stands for; empty for "no key".
fn picked(row: &RecipientKeyRow) -> String {
    usize::try_from(row.index)
        .ok()
        .and_then(|at| row.fingerprints.row_data(at))
        .map(|key| key.replace(' ', ""))
        .unwrap_or_default()
}

/// What the writer chose, or `None` while the account's settings stand.
pub(super) fn choice(app: &AppWindow) -> Option<MessageSecurity> {
    let ui = app.global::<ComposeSecurityUi>();
    if !ui.get_available() || !ui.get_touched() {
        return None;
    }
    let own = usize::try_from(ui.get_own_index())
        .ok()
        .and_then(|at| ui.get_own_fingerprints().row_data(at))
        .map(|key| key.to_string())
        .unwrap_or_default();
    Some(MessageSecurity {
        sign: ui.get_sign(),
        encrypt: ui.get_encrypt(),
        signing_fingerprint: own,
        recipient_keys: rows(&ui)
            .iter()
            .map(|row| (row.address.to_lowercase(), picked(row)))
            .collect(),
    })
}

/// Forget what was shown for the previous message or account.
pub(super) fn reset(app: &AppWindow) {
    let ui = app.global::<ComposeSecurityUi>();
    ui.set_available(false);
    ui.set_touched(false);
    ui.set_open(false);
    ui.set_busy(false);
    ui.set_recipients(ModelRc::default());
}

/// The addresses of the message being written, once each.
fn addresses(app: &AppWindow) -> Vec<String> {
    let mut all = Vec::new();
    for field in [
        app.get_compose_to(),
        app.get_compose_cc(),
        app.get_compose_bcc(),
    ] {
        for part in field.split([',', ';']) {
            for address in crate::mail::parse_recipients(part).unwrap_or_default() {
                let address = address.email.to_lowercase();
                if !all.contains(&address) {
                    all.push(address);
                }
            }
        }
    }
    all
}

pub(super) struct Context {
    pub state: Rc<RefCell<crate::InboxState>>,
    pub runtime: Rc<tokio::runtime::Runtime>,
    pub files: Rc<RefCell<Vec<ComposeFile>>>,
    pub intent: Rc<RefCell<ComposeIntent>>,
    /// The account's bindings, for preselecting.
    bound: RefCell<std::collections::BTreeMap<String, String>>,
}

impl Context {
    pub fn new(
        state: Rc<RefCell<crate::InboxState>>,
        runtime: Rc<tokio::runtime::Runtime>,
        files: Rc<RefCell<Vec<ComposeFile>>>,
        intent: Rc<RefCell<ComposeIntent>>,
    ) -> Rc<Self> {
        Rc::new(Self {
            state,
            runtime,
            files,
            intent,
            bound: Default::default(),
        })
    }

    fn core(&self) -> Option<std::sync::Arc<rustmail_core::Core>> {
        self.state.borrow().core.as_ref().map(|core| core.file_core())
    }

    /// Show the account's settings, or the draft's own choice.
    fn load(&self, app: &AppWindow) {
        reset(app);
        let account = i64::from(app.get_compose_account_id());
        let (Some(core), true) = (self.core(), account > 0) else {
            return;
        };
        let (reply_to, draft) = {
            let intent = self.intent.borrow();
            (intent.in_reply_to_message_id, intent.draft_id)
        };
        let loaded = self.runtime.block_on(async {
            let shown = core.compose_security(account, reply_to).await?;
            let chosen = match draft {
                Some(draft) => core.draft_security(draft).await?,
                None => None,
            };
            Ok::<_, rustmail_core::error::CoreError>((shown, chosen))
        });
        let Ok((shown, chosen)) = loaded else {
            return;
        };
        let ui = app.global::<ComposeSecurityUi>();
        let policy = match &chosen {
            Some(chosen) => chosen.applied(&shown.policy),
            None => shown.policy.clone(),
        };
        ui.set_smime(policy.smime);
        ui.set_sign(policy.sign_by_default);
        ui.set_encrypt(policy.require_encryption);
        let own = shown.own_keys;
        ui.set_own_index(
            own.iter()
                .position(|key| key.fingerprint == policy.signing_fingerprint)
                .and_then(|at| i32::try_from(at).ok())
                .unwrap_or(-1),
        );
        ui.set_own_names(strings(own.iter().map(label)));
        ui.set_own_fingerprints(strings(own.into_iter().map(|key| key.fingerprint)));
        *self.bound.borrow_mut() = policy.recipient_keys;
        ui.set_touched(chosen.is_some());
        ui.set_available(cfg!(desktop));
        // A draft's keys for its recipients must not be dropped when it is
        // saved again without the key list having been opened.
        if chosen.is_some() {
            self.refresh(app);
        }
    }

    /// List, for each recipient, the keys that name the address.
    fn refresh(&self, app: &AppWindow) {
        let Some(core) = self.core() else {
            return;
        };
        let found = match self
            .runtime
            .block_on(core.recipient_key_choices(addresses(app)))
        {
            Ok(found) => found,
            Err(error) => {
                app.set_compose_notice(UiMessage::detail("Could not list the keys: {}", error));
                app.set_compose_notice_is_error(true);
                return;
            }
        };
        let ui = app.global::<ComposeSecurityUi>();
        let before = rows(&ui);
        let bound = self.bound.borrow();
        let rows = found
            .into_iter()
            .map(|(address, keys)| {
                let wanted = before
                    .iter()
                    .find(|row| row.address == address.as_str())
                    .map(picked)
                    .or_else(|| bound.get(&address).cloned())
                    .unwrap_or_default();
                let index = keys
                    .iter()
                    .position(|key| key.fingerprint == wanted)
                    .map_or(0, |at| at + 1);
                RecipientKeyRow {
                    address: address.into(),
                    choices: strings(
                        std::iter::once(ui.get_no_key_text().to_string())
                            .chain(keys.iter().map(label)),
                    ),
                    fingerprints: strings(
                        std::iter::once(String::new())
                            .chain(keys.iter().map(|key| grouped(&key.fingerprint))),
                    ),
                    index: i32::try_from(index).unwrap_or(0),
                }
            })
            .collect::<Vec<_>>();
        ui.set_recipients(ModelRc::new(VecModel::from(rows)));
    }

    fn find(&self, app: &AppWindow, address: &str) {
        let Some(core) = self.core() else {
            return;
        };
        app.global::<ComposeSecurityUi>().set_busy(true);
        let address = address.to_owned();
        let handle = self.runtime.handle().clone();
        let weak = app.as_weak();
        handle.spawn(async move {
            let found = core.find_recipient_key(&address).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<ComposeSecurityUi>();
                ui.set_busy(false);
                match found {
                    Ok(()) => {
                        ui.invoke_refresh_keys();
                        app.set_compose_notice(UiMessage::detail(
                            "Key search for {} finished. Check the fingerprint of any key found.",
                            address,
                        ));
                        app.set_compose_notice_is_error(false);
                    }
                    Err(error) => {
                        app.set_compose_notice(UiMessage::detail("No key was found: {}", error));
                        app.set_compose_notice_is_error(true);
                    }
                }
            });
        });
    }

    fn attach(&self, app: &AppWindow) {
        let ui = app.global::<ComposeSecurityUi>();
        let key = usize::try_from(ui.get_own_index())
            .ok()
            .and_then(|at| ui.get_own_fingerprints().row_data(at));
        let (Some(key), Some(core)) = (key, self.core()) else {
            app.set_compose_notice(UiMessage::plain("Choose your own key first."));
            app.set_compose_notice_is_error(true);
            return;
        };
        let attached = self
            .runtime
            .block_on(core.public_key_of(&key))
            .map_err(|error| error.to_string())
            .and_then(|data| {
                let name = format!(
                    "OpenPGP-0x{}.asc",
                    &key[key.len().saturating_sub(16)..]
                );
                compose_controller::attach_bytes(app, &self.files, &name, &data)
            });
        if let Err(error) = attached {
            app.set_compose_notice(UiMessage::detail("Could not attach the key: {}", error));
            app.set_compose_notice_is_error(true);
        }
    }
}

pub(super) fn register(app: &AppWindow, context: Rc<Context>) {
    let ui = app.global::<ComposeSecurityUi>();
    macro_rules! on {
        ($callback:ident, |$app:ident, $context:ident $(, $arg:ident)*| $body:expr) => {{
            let weak = app.as_weak();
            let $context = Rc::clone(&context);
            ui.$callback(move |$($arg),*| {
                if let Some($app) = weak.upgrade() {
                    $body;
                }
            });
        }};
    }
    on!(on_load, |app, context| context.load(&app));
    on!(on_refresh_keys, |app, context| context.refresh(&app));
    on!(on_find_key, |app, context, address| context.find(&app, &address));
    on!(on_attach_key, |app, context| context.attach(&app));
    on!(on_pick, |app, _context, row, index| {
        let ui = app.global::<ComposeSecurityUi>();
        let model = ui.get_recipients();
        if let Ok(row) = usize::try_from(row)
            && let Some(mut data) = model.row_data(row)
        {
            data.index = index;
            model.set_row_data(row, data);
            ui.set_touched(true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_named_with_the_end_of_its_fingerprint() {
        let key = KeyChoice {
            fingerprint: "0000111122223333AAAABBBBCCCCDDDDEEEEFFFF".into(),
            name: "Ann <ann@example.org>".into(),
        };
        assert_eq!(label(&key), "Ann <ann@example.org> · CCCC DDDD EEEE FFFF");
    }
}
