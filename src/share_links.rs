//! "Share a large file as a link…" in the composer, and its options in
//! Settings > Data.

use super::*;
use rustmail_core::share_links::{ShareOptions, SharedLink};

/// Megabytes with one decimal, for the line in the message.
fn size_text(bytes: u64) -> String {
    let megabytes = bytes as f64 / (1024.0 * 1024.0);
    if megabytes >= 1024.0 {
        format!("{:.1} GB", megabytes / 1024.0)
    } else if megabytes >= 1.0 {
        format!("{megabytes:.1} MB")
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

/// The text put into the message for a link. It goes to the recipients, so it
/// is plain English whatever the interface language is.
pub(crate) fn link_text(link: &SharedLink) -> String {
    let mut text = format!("{} ({}): {}\n", link.name, size_text(link.size), link.url);
    match (&link.expires, &link.password) {
        (Some(day), Some(password)) => {
            text.push_str(&format!("The link works until {day}. Password: {password}\n"));
        }
        (Some(day), None) => text.push_str(&format!("The link works until {day}.\n")),
        (None, Some(password)) => text.push_str(&format!("Password: {password}\n")),
        (None, None) => {}
    }
    text
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    document: &Rc<RefCell<rich_compose::RichComposeDocument>>,
    editor: &Rc<RefCell<LazyComposeEditor>>,
) {
    let ui = app.global::<ShareLinkUi>();
    let (weak, state_save, runtime_save) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_save(move |days, password| {
        let Some(core) = state_save.borrow().core.clone() else {
            return;
        };
        let days = days.trim().parse::<u32>().unwrap_or(14);
        let _ = &weak;
        runtime_save.spawn(async move {
            let _ = core.set_share_link_options(days, password).await;
        });
    });
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    let (document, editor) = (Rc::clone(document), Rc::clone(editor));
    ui.on_share(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<ShareLinkUi>();
        if ui.get_busy() {
            return;
        }
        let Some(core) = state.borrow().core.as_ref().map(|core| core.file_core()) else {
            return;
        };
        let options = ShareOptions {
            expiry_days: ui.get_expiry_days().trim().parse().unwrap_or(14),
            password: ui.get_password(),
        };
        ui.set_busy(true);
        app.set_compose_notice(UiMessage::plain("Choose the file to share as a link."));
        app.set_compose_notice_is_error(false);
        let (weak, document, editor) = (weak.clone(), Rc::clone(&document), Rc::clone(&editor));
        let task = runtime.spawn(async move {
            let Some(file) = rfd::AsyncFileDialog::new()
                .set_title("Choose a file to share as a link")
                .pick_file()
                .await
            else {
                return Ok(None);
            };
            core.share_large_file(file.path().to_path_buf(), options)
                .await
                .map(Some)
                .map_err(|error| error.to_string())
        });
        let _ = slint::spawn_local(async move {
            let result = task.await.unwrap_or_else(|error| Err(error.to_string()));
            let Some(app) = weak.upgrade() else {
                return;
            };
            app.global::<ShareLinkUi>().set_busy(false);
            match result {
                Ok(None) => {
                    app.set_compose_notice(UiMessage::EMPTY);
                }
                Ok(Some(link)) => {
                    if app.get_compose_open() {
                        let mut document = document.borrow_mut();
                        let selection = document.insert_text(&link_text(&link));
                        apply_rich_compose(&app, &document, selection, &mut editor.borrow_mut());
                        app.set_compose_notice(UiMessage::plain(
                            "The link was written into the message.",
                        ));
                        app.set_compose_notice_is_error(false);
                    }
                }
                Err(error) => {
                    app.set_compose_notice(UiMessage::detail(
                        "Could not share the file: {}",
                        error,
                    ));
                    app.set_compose_notice_is_error(true);
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(expires: Option<&str>, password: Option<&str>) -> SharedLink {
        SharedLink {
            name: "Report.pdf".into(),
            size: 12 * 1024 * 1024 + 300 * 1024,
            url: "https://cloud.example.org/s/abc".into(),
            password: password.map(str::to_owned),
            expires: expires.map(str::to_owned),
        }
    }

    #[test]
    fn the_message_text_names_the_file_the_link_and_what_protects_it() {
        let text = link_text(&link(Some("2027-01-05"), Some("Xy7pqRt2mK4nVb")));
        assert!(text.starts_with("Report.pdf (12.3 MB): https://cloud.example.org/s/abc\n"));
        assert!(text.contains("works until 2027-01-05") && text.contains("Password: Xy7pqRt2mK4nVb"));
        assert_eq!(
            link_text(&link(None, None)),
            "Report.pdf (12.3 MB): https://cloud.example.org/s/abc\n"
        );
        assert!(link_text(&link(None, Some("pw"))).ends_with("Password: pw\n"));
        assert_eq!(size_text(2 * 1024 * 1024 * 1024), "2.0 GB");
        assert_eq!(size_text(100), "1 KB");
    }
}
