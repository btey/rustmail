//! Feeds the reader's "why this message looks risky" banner from
//! [`rustmail_core::risk`].
use super::*;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustmail_core::risk::{RiskKind, RiskSignal};

fn row(signal: RiskSignal) -> RiskRow {
    RiskRow {
        kind: match signal.kind {
            RiskKind::LookalikeDomain => 1,
            RiskKind::MixedScriptDomain => 2,
            RiskKind::NameShowsOtherAddress => 3,
            RiskKind::ContactNameOtherAddress => 4,
            RiskKind::LinkMismatch => 5,
            RiskKind::ReplyToElsewhere => 6,
            RiskKind::FirstTimeSender => 7,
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
    app.global::<RiskUi>().on_check(move |id, whole_thread| {
        if shown.replace((id, whole_thread)) != (id, whole_thread)
            && let Some(app) = weak.upgrade()
        {
            app.global::<RiskUi>().set_rows(Default::default());
        }
        let request = latest.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(core) = state.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let (weak, latest) = (weak.clone(), Arc::clone(&latest));
        runtime.spawn(async move {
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
                    app.global::<RiskUi>()
                        .set_rows(ModelRc::new(VecModel::from(rows)));
                }
            });
        });
    });
}
