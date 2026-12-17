//! "Import Claws Mail templates…" in Settings > Data.

use super::*;

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<ClawsImportUi>().on_import_templates(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<ClawsImportUi>();
        if ui.get_busy() {
            return;
        }
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        ui.set_busy(true);
        ui.set_status("".into());
        let weak = weak.clone();
        runtime.spawn(async move {
            let text = match rfd::AsyncFileDialog::new()
                .set_title("Choose the templates folder of Claws Mail")
                .pick_folder()
                .await
            {
                None => String::new(),
                Some(folder) => match core
                    .file_core()
                    .import_claws_templates(folder.path().to_path_buf())
                    .await
                {
                    Ok((added, left_out)) => {
                        let mut text = format!("{added} templates added.");
                        if !left_out.is_empty() {
                            text.push_str(&format!(
                                " {} left out because they would not do the same here: {}",
                                left_out.len(),
                                left_out.iter().take(3).cloned().collect::<Vec<_>>().join("; ")
                            ));
                        }
                        text
                    }
                    Err(error) => error.to_string(),
                },
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<ClawsImportUi>();
                ui.set_busy(false);
                ui.set_status(text.into());
            });
        });
    });
}
