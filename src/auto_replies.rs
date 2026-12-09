//! "Automatic replies" in an account's preferences: the out-of-office message
//! the account's server sends while the person is away (JMAP vacation
//! response; see `rustmail_core::auto_reply`). Adapted from Flectar Mail's
//! panel: a switch, a first and a last day, a subject and the message.
use super::*;
use chrono::{Duration as ChronoDuration, Local, NaiveDate, TimeZone};

/// `YYYY-MM-DD` (empty for none) as the first moment of that day, local time.
pub(crate) fn first_day_ms(text: &str) -> Result<Option<i64>, ()> {
    day(text).map(|day| day.map(start_of))
}

/// `YYYY-MM-DD` (empty for none) as the last millisecond of that day, local
/// time: the replies go out through that whole day.
pub(crate) fn last_day_ms(text: &str) -> Result<Option<i64>, ()> {
    day(text).map(|day| day.map(|day| start_of(day + ChronoDuration::days(1)) - 1))
}

fn day(text: &str) -> Result<Option<NaiveDate>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").map(Some).map_err(|_| ())
}

fn start_of(day: NaiveDate) -> i64 {
    let midnight = day.and_hms_opt(0, 0, 0).unwrap_or_default();
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map_or_else(|| midnight.and_utc().timestamp_millis(), |at| at.timestamp_millis())
}

/// A moment as the local day it falls on, `YYYY-MM-DD`.
pub(crate) fn day_text(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|at| at.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn show(app: &AppWindow, reply: &rustmail_core::models::AutoReply) {
    let ui = app.global::<AccountMailPreferences>();
    ui.set_auto_reply_on(reply.enabled);
    ui.set_auto_reply_first_day(reply.starts_at.map(day_text).unwrap_or_default().into());
    ui.set_auto_reply_last_day(reply.ends_at.map(day_text).unwrap_or_default().into());
    ui.set_auto_reply_subject(reply.subject.clone().into());
    ui.set_auto_reply_text(reply.text.clone().into());
    ui.set_auto_reply_contacts_only(reply.contacts_only);
    ui.set_auto_reply_domain_only(reply.domain_only);
}

/// Whether an error says Google still needs the person's permission.
fn needs_consent(error: &rustmail_core::error::CoreError) -> bool {
    error
        .to_string()
        .contains(rustmail_core::auto_reply_gmail::CONSENT_NEEDED)
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
    opener: ExternalUrlOpener,
) {
    let weak = app.as_weak();
    let state_for_load = Rc::clone(state);
    let runtime_for_load = Rc::clone(runtime);
    app.global::<AccountMailPreferences>().on_load_auto_reply(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<AccountMailPreferences>();
        let account_id = i64::from(ui.get_account_id());
        let Some(core) = state_for_load.borrow().core.clone() else {
            return;
        };
        ui.set_auto_reply_loading(true);
        ui.set_auto_reply_status("".into());
        let core = core.file_core();
        let weak = app.as_weak();
        runtime_for_load.spawn(async move {
            let supported = core.auto_reply_supported(account_id).await;
            let reply = if supported {
                Some(core.auto_reply(account_id).await)
            } else {
                None
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<AccountMailPreferences>();
                // The person moved to another account meanwhile.
                if i64::from(ui.get_account_id()) != account_id {
                    return;
                }
                ui.set_auto_reply_loading(false);
                ui.set_auto_reply_supported(supported);
                match reply {
                    Some(Ok(reply)) => show(&app, &reply),
                    Some(Err(error)) if needs_consent(&error) => {
                        ui.set_auto_reply_status(ui.get_auto_reply_permission_text());
                    }
                    Some(Err(error)) => ui.set_auto_reply_status(error.to_string().into()),
                    None => {}
                }
            });
        });
    });

    let weak = app.as_weak();
    let state_for_save = Rc::clone(state);
    let runtime_for_save = Rc::clone(runtime);
    app.global::<AccountMailPreferences>().on_save_auto_reply(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<AccountMailPreferences>();
        let account_id = i64::from(ui.get_account_id());
        let (Ok(starts_at), Ok(ends_at)) = (
            first_day_ms(ui.get_auto_reply_first_day().as_str()),
            last_day_ms(ui.get_auto_reply_last_day().as_str()),
        ) else {
            ui.set_auto_reply_status(ui.get_auto_reply_dates_text());
            return;
        };
        if starts_at.zip(ends_at).is_some_and(|(start, end)| end < start) {
            ui.set_auto_reply_status(ui.get_auto_reply_dates_text());
            return;
        }
        let reply = rustmail_core::models::AutoReply {
            enabled: ui.get_auto_reply_on(),
            subject: ui.get_auto_reply_subject().trim().to_owned(),
            text: ui.get_auto_reply_text().to_string(),
            starts_at,
            ends_at,
            contacts_only: ui.get_auto_reply_contacts_only(),
            domain_only: ui.get_auto_reply_domain_only(),
        };
        let Some(core) = state_for_save.borrow().core.clone() else {
            return;
        };
        ui.set_busy(true);
        ui.set_auto_reply_status("".into());
        let core = core.file_core();
        let weak = app.as_weak();
        let opener = opener.clone();
        runtime_for_save.spawn(async move {
            let mut result = core.set_auto_reply(account_id, reply.clone()).await;
            // Google asks for its permission here, in the browser, and only
            // because the person pressed Save.
            if matches!(&result, Err(error) if needs_consent(error)) {
                let browser = weak.clone();
                let _ = weak.upgrade_in_event_loop(|app| {
                    app.set_oauth_authorization_url("".into());
                    app.set_oauth_browser_error(false);
                    app.set_oauth_in_progress(true);
                });
                let granted = core
                    .auto_reply_grant_google(account_id, move |url| {
                        oauth_browser::begin(browser, url, opener)
                    })
                    .await;
                let _ = weak.upgrade_in_event_loop(|app| app.set_oauth_in_progress(false));
                result = match granted {
                    Ok(()) => core.set_auto_reply(account_id, reply).await,
                    Err(error) => Err(error),
                };
            }
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<AccountMailPreferences>();
                ui.set_busy(false);
                match result {
                    Ok(saved) => {
                        if i64::from(ui.get_account_id()) == account_id {
                            show(&app, &saved);
                            ui.set_auto_reply_status(ui.get_auto_reply_saved_text());
                        }
                    }
                    Err(error) => ui.set_auto_reply_status(error.to_string().into()),
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_the_whole_local_day_and_bad_text_is_refused() {
        let first = first_day_ms("2026-12-24").unwrap().unwrap();
        let last = last_day_ms("2026-12-24").unwrap().unwrap();
        // One day, to the millisecond (23 to 25 hours across a clock change).
        let span = last - first + 1;
        assert!((23 * 3_600_000..=25 * 3_600_000).contains(&span), "{span}");
        assert_eq!(day_text(first), "2026-12-24");
        assert_eq!(day_text(last), "2026-12-24");
        assert_eq!(first_day_ms("  ").unwrap(), None);
        assert_eq!(last_day_ms("").unwrap(), None);
        for bad in ["24/12/2026", "2026-13-01", "tomorrow", "2026-12-24 10:00"] {
            assert!(first_day_ms(bad).is_err(), "{bad}");
        }
    }
}
