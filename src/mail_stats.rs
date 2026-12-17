//! "Mail activity" in Settings > Data: how much mail came in and went out.

use super::*;
use chrono::{Duration as Days, Local};

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<MailStatsUi>().on_refresh(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<MailStatsUi>();
        if ui.get_busy() {
            return;
        }
        let Some(core) = state.borrow().core.as_ref().map(|core| core.file_core()) else {
            return;
        };
        ui.set_busy(true);
        let weak = weak.clone();
        runtime.spawn(async move {
            let stats = core.email_stats().await.ok();
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<MailStatsUi>();
                ui.set_busy(false);
                let Some(stats) = stats else {
                    return;
                };
                let today = Local::now().date_naive();
                let (received, sent) = last_30_days(&stats, today);
                ui.set_busiest_day(
                    received
                        .iter()
                        .chain(sent.iter())
                        .copied()
                        .max()
                        .unwrap_or(1)
                        .max(1),
                );
                ui.set_received_days(slint::ModelRc::new(slint::VecModel::from(received)));
                ui.set_sent_days(slint::ModelRc::new(slint::VecModel::from(sent)));
                ui.set_today_received(stats.today_received.to_string().into());
                ui.set_today_sent(stats.today_sent.to_string().into());
                ui.set_week_received(stats.last_7_days_received.to_string().into());
                ui.set_week_sent(stats.last_7_days_sent.to_string().into());
                ui.set_month_received(stats.last_30_days_received.to_string().into());
                ui.set_month_sent(stats.last_30_days_sent.to_string().into());
                ui.set_total_received(stats.total_received.to_string().into());
                ui.set_total_sent(stats.total_sent.to_string().into());
                ui.set_loaded(true);
            });
        });
    });
}

/// Received and sent per day for the 30 days up to and including `today`,
/// oldest first; a day with no mail is 0.
fn last_30_days(
    stats: &rustmail_core::models::EmailStats,
    today: chrono::NaiveDate,
) -> (Vec<i32>, Vec<i32>) {
    let (mut received, mut sent) = (Vec::with_capacity(30), Vec::with_capacity(30));
    for back in (0..30).rev() {
        let day = (today - Days::days(back)).format("%Y-%m-%d").to_string();
        let found = stats.days.iter().find(|d| d.date == day);
        received.push(found.map_or(0, |d| d.received.clamp(0, i32::MAX as i64) as i32));
        sent.push(found.map_or(0, |d| d.sent.clamp(0, i32::MAX as i64) as i32));
    }
    (received, sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmail_core::models::{EmailActivityDay, EmailStats};

    #[test]
    fn thirty_days_are_filled_oldest_first_with_zero_for_quiet_days() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let day = |date: &str, sent, received| EmailActivityDay {
            date: date.into(),
            sent,
            received,
        };
        let stats = EmailStats {
            total_sent: 0,
            total_received: 0,
            today_sent: 0,
            today_received: 0,
            last_7_days_sent: 0,
            last_7_days_received: 0,
            last_30_days_sent: 0,
            last_30_days_received: 0,
            days: vec![
                day("2026-12-17", 2, 5),
                day("2026-12-16", 1, 0),
                day("2026-11-18", 7, 9),
                day("2026-11-17", 100, 100),
            ],
        };
        let (received, sent) = last_30_days(&stats, today);
        assert_eq!((received.len(), sent.len()), (30, 30));
        // 29 days back is November 18th, the first slot; today is the last.
        assert_eq!((received[0], sent[0]), (9, 7));
        assert_eq!((received[28], sent[28]), (0, 1));
        assert_eq!((received[29], sent[29]), (5, 2));
        // The day before the window is not in it.
        assert_eq!(received.iter().sum::<i32>(), 14);
        assert!(received[1..28].iter().all(|n| *n == 0));
    }
}
