//! Settings > Preferences > Qubes OS features: the master switch and the
//! options (see `rustmail_core::qubes` and ROADMAP Phase 16). The card is only
//! shown in Qubes OS. Saving applies the options at once.
use super::*;

/// Shows the saved Qubes settings in the UI.
pub(super) fn show(ui: &QubesUi<'_>, settings: &rustmail_core::models::Settings) {
    ui.set_available(rustmail_core::qubes::is_qubes());
    ui.set_qube_name(if rustmail_core::qubes::is_qubes() {
        rustmail_core::qubes::this_qube().into()
    } else {
        Default::default()
    });
    ui.set_qube_kind(if rustmail_core::qubes::is_qubes() {
        rustmail_core::qubes::kind().code()
    } else {
        0
    });
    ui.set_enabled(settings.qubes_features);
    ui.set_neutral_hello(settings.qubes_neutral_hello);
    ui.set_link_mode(i32::from(settings.qubes_link_mode.min(1)));
    ui.set_link_qube(settings.qubes_link_qube.clone().into());
    ui.set_preview_disposable(settings.qubes_preview_disposable);
    ui.set_strip_metadata(settings.qubes_strip_metadata);
    ui.set_clear_clipboard(settings.qubes_clear_clipboard);
    ui.set_clipboard_choice(
        rustmail_core::qubes::CLIPBOARD_CHOICES
            .iter()
            .position(|&s| u64::from(s) == rustmail_core::qubes::allowed_clipboard_seconds(settings.qubes_clipboard_seconds))
            .unwrap_or(1) as i32,
    );
    ui.set_link_rules(settings.qubes_link_rules.clone().into());
    ui.set_copy_found(rustmail_core::qubes::tool_found("qvm-copy"));
    let mut notice = rustmail_core::qubes::kind_notice(rustmail_core::qubes::kind())
        .unwrap_or_default()
        .to_owned();
    if let Some(text) = rustmail_core::qubes::whonix_notice(rustmail_core::qubes::whonix()) {
        if !notice.is_empty() {
            notice.push(' ');
        }
        notice.push_str(text);
    }
    if rustmail_core::qubes::is_qubes() && !rustmail_core::qubes::has_network() {
        if !notice.is_empty() {
            notice.push(' ');
        }
        notice.push_str(rustmail_core::qubes::NO_NETWORK_NOTICE);
    }
    ui.set_notice(notice.into());
}

/// The qubes the features send things to, for the setup check: the link
/// qube, the attachment qube and the qubes of the per-type rules.
pub(super) fn targets(
    link_mode: i32,
    link_qube: &str,
    attach: &str,
    rules: &str,
    site_rules: &str,
) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        let name = name.trim();
        let name = if name.is_empty() { "@dispvm" } else { name };
        if rustmail_core::qubes::valid_qube(name) && !found.iter().any(|known| known == name) {
            found.push(name.to_owned());
        }
    };
    if link_mode == 1 {
        add(link_qube);
    }
    if !attach.trim().is_empty() {
        add(attach);
    }
    for (_, target) in crate::attachment_open::parse_rules(rules) {
        if let crate::attachment_open::Target::Qube(name) = target {
            add(&name);
        }
    }
    for (_, target) in rustmail_core::qubes::parse_link_rules(site_rules) {
        if let rustmail_core::qubes::LinkTarget::Qube(name) = target {
            add(&name);
        }
    }
    found
}

/// The qube name for links as it will be saved: empty or valid, else refused.
pub(super) fn checked_qube(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || rustmail_core::qubes::valid_qube(text) {
        Ok(text.to_owned())
    } else {
        Err("The qube name is not valid.".to_owned())
    }
}

/// Imports the `.vcf` files in `~/QubesIncoming/<qube>/`; `None` when there
/// are none. The files stay where they are.
fn import_incoming_contacts(
    core: &crate::mail::CoreMailSource,
    runtime: &tokio::runtime::Runtime,
) -> Result<Option<rustmail_core::contacts_io::ImportSummary>, String> {
    use rustmail_core::contacts_io::{ContactFormat, ImportSummary, MAX_IMPORT_BYTES};
    let home = std::env::var_os("HOME").ok_or_else(|| "there is no home folder".to_owned())?;
    let root = std::path::Path::new(&home).join("QubesIncoming");
    let files =
        rustmail_core::qubes::incoming_files(&root, &["vcf", "vcard"], MAX_IMPORT_BYTES as u64);
    if files.is_empty() {
        return Ok(None);
    }
    let mut total = ImportSummary::default();
    for file in files {
        let Ok(bytes) = std::fs::read(&file.path) else {
            total.invalid += 1;
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            total.invalid += 1;
            continue;
        };
        let summary = runtime.block_on(core.import_contacts(text, ContactFormat::VCard))?;
        total.added += summary.added;
        total.skipped += summary.skipped;
        total.invalid += summary.invalid;
        total.over_limit += summary.over_limit;
    }
    Ok(Some(total))
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<QubesUi>();
    ui.set_available(rustmail_core::qubes::is_qubes());
    let check_weak = app.as_weak();
    ui.on_check(move || {
        let Some(app) = check_weak.upgrade() else {
            return;
        };
        let ui = app.global::<QubesUi>();
        let open = app.global::<AttachmentOpenUi>();
        let attach = if open.get_mode() == 1 {
            open.get_qube().to_string()
        } else {
            String::new()
        };
        let targets = targets(
            ui.get_link_mode(),
            ui.get_link_qube().as_str(),
            &attach,
            open.get_rules().as_str(),
            ui.get_link_rules().as_str(),
        );
        use rustmail_core::mail_security::split_gpg::{self, Role};
        let report = rustmail_core::qubes::setup_report(&rustmail_core::qubes::SetupFacts {
            this_qube: &rustmail_core::qubes::this_qube(),
            kind: rustmail_core::qubes::kind(),
            open_in_vm: rustmail_core::qubes::tool_found("qvm-open-in-vm"),
            copy: rustmail_core::qubes::tool_found("qvm-copy"),
            convert_pdf: rustmail_core::qubes::tool_found("qvm-convert-pdf"),
            list: rustmail_core::qubes::tool_found("qvm-ls"),
            split_gpg: match split_gpg::role() {
                Role::None => "not used",
                Role::Client => "client",
                Role::Backend => "backend",
            },
            targets: &targets,
        });
        let report = match rustmail_core::qubes::whonix_notice(rustmail_core::qubes::whonix()) {
            Some(text) => format!("{text}\n\n{report}"),
            None => report,
        };
        let report = if rustmail_core::qubes::has_network() {
            report
        } else {
            format!("{}\n\n{report}", rustmail_core::qubes::NO_NETWORK_NOTICE)
        };
        ui.set_report(report.into());
    });
    let (weak, state_in, runtime_in) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_import_incoming(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(core) = state_in.borrow().core.clone() else {
            return;
        };
        if !rustmail_core::qubes::is_qubes() {
            return;
        }
        let result = import_incoming_contacts(&core, &runtime_in);
        app.set_sync_status(match result {
            Ok(None) => UiMessage::plain("No contact files (.vcf) were found in QubesIncoming."),
            Ok(Some(summary)) => UiMessage::three_arguments(
                "Imported {} contacts; {} were already saved and {} could not be used.",
                summary.added,
                summary.skipped,
                summary.invalid + summary.over_limit,
            ),
            Err(error) => UiMessage::detail("Could not import contacts: {}", error),
        });
    });
    let (weak, state_msg, runtime_msg) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_send_message(move |message_id| {
        if message_id <= 0 || !rustmail_core::qubes::features_on() {
            return;
        }
        let Some(core) = state_msg.borrow().core.clone() else {
            return;
        };
        let weak = weak.clone();
        runtime_msg.spawn(crate::attachment_open::send_message_to_qube(
            core.file_core(),
            i64::from(message_id),
            move |error| {
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.set_sync_status(UiMessage::detail(
                        "Could not send the message to a qube: {}",
                        error,
                    ));
                });
            },
        ));
    });
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_save(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<QubesUi>();
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        let qube = match checked_qube(ui.get_link_qube().as_str()) {
            Ok(qube) => qube,
            Err(message) => {
                app.set_sync_status(UiMessage::detail(
                    "Could not save the Qubes OS settings: {}",
                    message,
                ));
                return;
            }
        };
        let choices = crate::mail::QubesChoices {
            enabled: ui.get_enabled(),
            neutral_hello: ui.get_neutral_hello(),
            link_mode: u8::try_from(ui.get_link_mode()).unwrap_or(0).min(1),
            link_qube: qube,
            preview_disposable: ui.get_preview_disposable(),
            strip_metadata: ui.get_strip_metadata(),
            clear_clipboard: ui.get_clear_clipboard(),
            clipboard_seconds: usize::try_from(ui.get_clipboard_choice())
                .ok()
                .and_then(|i| rustmail_core::qubes::CLIPBOARD_CHOICES.get(i).copied())
                .unwrap_or(30),
            link_rules: ui.get_link_rules().to_string(),
        };
        // Saved before the next link or preview, so the choice applies at once.
        if let Err(error) = runtime.block_on(core.set_qubes_features(choices))
        {
            app.set_sync_status(UiMessage::detail(
                "Could not save the Qubes OS settings: {}",
                error,
            ));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::checked_qube;

    #[test]
    fn the_setup_check_covers_each_qube_once_and_skips_bad_names() {
        use super::targets;
        assert_eq!(
            targets(1, "viewer", "", "pdf=viewer; doc=office; png=system; x=-bad", ""),
            ["viewer", "office"]
        );
        assert_eq!(targets(0, "viewer", "", "", ""), Vec::<String>::new());
        assert_eq!(targets(1, "", "work", "", "bank.example=banking; a.example=here"),
            ["@dispvm", "work", "banking"]
        );
        assert!(targets(1, "a b", "", "", "").is_empty());
    }

    #[test]
    fn a_link_qube_is_empty_or_a_valid_name() {
        assert_eq!(checked_qube("  work ").unwrap(), "work");
        assert_eq!(checked_qube("").unwrap(), "");
        assert_eq!(checked_qube("@dispvm:viewer").unwrap(), "@dispvm:viewer");
        assert!(checked_qube("-x").is_err());
        assert!(checked_qube("a b").is_err());
        assert!(checked_qube(&"a".repeat(65)).is_err());
    }
}
