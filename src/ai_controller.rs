//! The AI endpoint settings and the translation of a message (B6). Nothing
//! reaches the endpoint until the user asks to translate a message.
use super::*;

fn register_summary(app: &AppWindow, state: &Rc<RefCell<InboxState>>, runtime: &Rc<tokio::runtime::Runtime>) {
    let app_weak = app.as_weak();
    let state = Rc::clone(state);
    let runtime = Rc::clone(runtime);
    app.global::<AiUi>().on_summarize(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let ui = app.global::<AiUi>();
        let (core, thread_id) = {
            let state = state.borrow();
            let thread_id = state
                .selected_id
                .and_then(|id| state.messages.iter().find(|message| message.id == id))
                .and_then(|message| message.thread_id);
            (state.core.clone(), thread_id)
        };
        let (Some(core), Some(thread_id)) = (core, thread_id) else {
            ui.set_translate_error(ui.get_nothing_text());
            return;
        };
        ui.set_translate_busy(true);
        ui.set_translate_error("".into());
        ui.set_translation("".into());
        let weak = app.as_weak();
        runtime.spawn(async move {
            let result = core.summarize_thread(thread_id).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<AiUi>();
                ui.set_translate_busy(false);
                match result {
                    Ok(text) if text.is_empty() => ui.set_translate_error(ui.get_nothing_text()),
                    Ok(text) => ui.set_translation(text.into()),
                    Err(error) => ui.set_translate_error(shown_error(&ui, error).into()),
                }
            });
        });
    });
}

pub(super) fn register(app: &AppWindow, state: &Rc<RefCell<InboxState>>, runtime: &Rc<tokio::runtime::Runtime>) {
    register_summary(app, state, runtime);
    let app_weak = app.as_weak();
    let state_for_save = Rc::clone(state);
    let runtime_for_save = Rc::clone(runtime);
    app.global::<AiUi>().on_save_settings(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let ui = app.global::<AiUi>();
        let Some(core) = state_for_save.borrow().core.clone() else {
            ui.set_settings_status("Connect an account first.".into());
            return;
        };
        let result = runtime_for_save.block_on(core.save_ai_settings(
            ui.get_base_url().as_str(),
            ui.get_model().as_str(),
            ui.get_api_key().as_str(),
        ));
        match result {
            Ok(()) => {
                ui.set_api_key("".into());
                ui.set_settings_status(
                    app.global::<AiUi>().get_saved_text(),
                );
            }
            Err(error) => ui.set_settings_status(error.into()),
        }
    });

    let app_weak = app.as_weak();
    let state_for_translate = Rc::clone(state);
    let runtime_for_translate = Rc::clone(runtime);
    app.global::<AiUi>().on_translate(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let ui = app.global::<AiUi>();
        let Some(core) = state_for_translate.borrow().core.clone() else {
            ui.set_translate_error("Connect an account first.".into());
            return;
        };
        let languages: Vec<String> = ui.get_languages().iter().map(|l| l.to_string()).collect();
        let language = languages
            .get(usize::try_from(ui.get_language_index()).unwrap_or(0))
            .cloned()
            .unwrap_or_else(|| "English".into());
        // The reader's selection when the dialog was opened from it, else the
        // whole message.
        let source = ui.get_source_text().to_string();
        let text = if source.trim().is_empty() {
            app.get_selected_plain_text().to_string()
        } else {
            source
        };
        if text.trim().is_empty() {
            ui.set_translate_error(ui.get_nothing_text());
            return;
        }
        ui.set_translate_busy(true);
        ui.set_translate_error("".into());
        ui.set_translation("".into());
        let weak = app.as_weak();
        runtime_for_translate.spawn(async move {
            let result = core.translate_text(text, language).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<AiUi>();
                ui.set_translate_busy(false);
                match result {
                    Ok(translation) => ui.set_translation(translation.into()),
                    Err(error) => ui.set_translate_error(shown_error(&ui, error).into()),
                }
            });
        });
    });
}

/// The error as the dialog shows it: the not-set-up case in the interface's
/// own language, anything else as the endpoint or the core said it.
fn shown_error(ui: &AiUi<'_>, error: String) -> String {
    if error == crate::mail::AI_NOT_CONFIGURED {
        ui.get_not_configured_text().to_string()
    } else {
        error
    }
}

/// Fill the settings fields from what is saved.
pub(super) fn apply_settings(app: &AppWindow, settings: &rustmail_core::models::Settings) {
    let ui = app.global::<AiUi>();
    ui.set_base_url(settings.ai_base_url.clone().into());
    ui.set_model(settings.ai_model_instant.clone().into());
    // The translate dialog starts on the interface language.
    let wanted = match settings.language.split(['-', '_']).next().unwrap_or("") {
        "es" => "Spanish",
        "fr" => "French",
        "de" => "German",
        "tr" => "Turkish",
        _ => "English",
    };
    let index = ui
        .get_languages()
        .iter()
        .position(|name| name == wanted)
        .unwrap_or(0);
    ui.set_language_index(i32::try_from(index).unwrap_or(0));
}
