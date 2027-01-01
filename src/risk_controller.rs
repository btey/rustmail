//! Feeds the reader's "why this message looks risky" banner from
//! [`rustmail_core::risk`].
use super::*;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rustmail_core::risk::{RiskKind, RiskSignal};

static CLEAN_LINKS: AtomicBool = AtomicBool::new(true);

/// `url` as it should be opened or copied.
pub(crate) fn cleaned_link(url: &str) -> String {
    clean_links()
        .then(|| rustmail_core::privacy::strip_tracking(url))
        .flatten()
        .unwrap_or_else(|| url.to_owned())
}

pub(crate) fn clean_links() -> bool {
    CLEAN_LINKS.load(Ordering::Relaxed)
}

pub(crate) fn show_settings(app: &AppWindow, clean_links: bool, send_guard: bool) {
    CLEAN_LINKS.store(clean_links, Ordering::Relaxed);
    let ui = app.global::<crate::SafetyUi>();
    ui.set_clean_links(clean_links);
    ui.set_send_guard(send_guard);
}

pub(crate) fn row(signal: RiskSignal) -> RiskRow {
    RiskRow {
        kind: match signal.kind {
            RiskKind::LookalikeDomain => 1,
            RiskKind::MixedScriptDomain => 2,
            RiskKind::NameShowsOtherAddress => 3,
            RiskKind::ContactNameOtherAddress => 4,
            RiskKind::LinkMismatch => 5,
            RiskKind::ReplyToElsewhere => 6,
            RiskKind::FirstTimeSender => 7,
            RiskKind::AliasLeak => 8,
            RiskKind::KeyChanged => 9,
        },
        detail: signal.detail.into(),
        other: signal.other.into(),
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    let shown = Cell::new((0, false));
    // Answers that arrive after another message was opened are dropped.
    let latest = Arc::new(AtomicU64::new(0));
    let safety = app.global::<crate::SafetyUi>();
    safety.on_clean_link(|url| cleaned_link(&url).into());
    let (safety_weak, safety_state, safety_runtime) =
        (app.as_weak(), Rc::clone(&state), Rc::clone(&runtime));
    safety.on_changed(move || {
        let Some(app) = safety_weak.upgrade() else {
            return;
        };
        let ui = app.global::<crate::SafetyUi>();
        let (clean_links, send_guard) = (ui.get_clean_links(), ui.get_send_guard());
        show_settings(&app, clean_links, send_guard);
        let Some(core) = safety_state.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let saved = safety_runtime.block_on(async {
            let mut settings = core.get_settings().await?;
            settings.clean_links = clean_links;
            settings.send_guard = send_guard;
            core.set_settings(settings).await
        });
        if let Err(error) = saved {
            app.set_sync_status(UiMessage::detail("Could not save this setting: {}", error));
        }
    });

    app.global::<RiskUi>().on_check(move |id, whole_thread| {
        if shown.replace((id, whole_thread)) != (id, whole_thread)
            && let Some(app) = weak.upgrade()
        {
            let ui = app.global::<RiskUi>();
            ui.set_rows(Default::default());
            ui.set_hidden_images(0);
            ui.set_tracked_links(0);
        }
        let request = latest.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(core) = state.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let (weak, latest) = (weak.clone(), Arc::clone(&latest));
        runtime.spawn(async move {
            let privacy = core
                .message_privacy(i64::from(id), whole_thread)
                .await
                .unwrap_or_default();
            let signals = match core.message_risks(i64::from(id), whole_thread).await {
                Ok(signals) => signals,
                Err(error) => {
                    tracing::debug!(%error, "risk check failed");
                    return;
                }
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                if latest.load(Ordering::Relaxed) == request {
                    let rows: Vec<RiskRow> = signals.into_iter().map(row).collect();
                    let ui = app.global::<RiskUi>();
                    ui.set_rows(ModelRc::new(VecModel::from(rows)));
                    ui.set_hidden_images(i32::try_from(privacy.hidden_images).unwrap_or(i32::MAX));
                    ui.set_tracked_links(i32::try_from(privacy.tracked_links).unwrap_or(i32::MAX));
                }
            });
        });
    });
}
