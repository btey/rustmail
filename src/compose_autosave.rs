//! The message being written is saved as a draft every half minute, and when
//! the app quits, so a crash or a quit does not lose it. The copy is a draft
//! of its own: a draft the writer reopened is never written over, and the copy
//! goes away once the message is sent, saved or discarded.

use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustmail_core::models::DraftAttachmentIn;
use slint::ComponentHandle;

use crate::compose_controller::{self, ComposeIntent};
use crate::mail::{self, ComposeMessage};
use crate::rich_compose::{self, RichComposeDocument};
use crate::{
    AccountMailPreferences, AppWindow, ComposeFile, ComposeMode, ComposeNews, ComposeScheduleUi,
};

const EVERY: Duration = Duration::from_secs(30);

/// When to save: only what was changed since the composer was opened, and not
/// more often than every [`EVERY`].
#[derive(Default)]
pub(super) struct Pace {
    session: Option<u64>,
    /// What the composer held when it was first seen, or was last saved.
    kept: u64,
    saved_at: Option<Instant>,
}

impl Pace {
    /// Whether `content` of the composer `session` should be saved now. With
    /// `at_once` the wait since the last save is skipped.
    fn due(&mut self, session: u64, content: u64, now: Instant, at_once: bool) -> bool {
        if self.session != Some(session) {
            *self = Self {
                session: Some(session),
                kept: content,
                saved_at: Some(now),
            };
            return false;
        }
        content != self.kept
            && (at_once
                || self
                    .saved_at
                    .is_none_or(|at| now.duration_since(at) >= EVERY))
    }

    fn saved(&mut self, content: u64, now: Instant) {
        self.kept = content;
        self.saved_at = Some(now);
    }
}

/// The addresses of a field that can be read; one still being typed is left
/// out of this save.
fn readable(field: &str) -> String {
    field
        .split([',', ';'])
        .filter(|part| mail::parse_recipients(part).is_ok())
        .collect::<Vec<_>>()
        .join(",")
}

/// The draft to write the copy of `session` to. A copy left by an earlier
/// composer stays as it is.
fn own_copy(copy: Option<(u64, i64)>, session: u64) -> Option<i64> {
    copy.filter(|(made_for, _)| *made_for == session)
        .map(|(_, draft)| draft)
}

pub(super) struct Autosave {
    pub app: slint::Weak<AppWindow>,
    pub state: Rc<RefCell<crate::InboxState>>,
    pub runtime: Rc<tokio::runtime::Runtime>,
    pub files: Rc<RefCell<Vec<ComposeFile>>>,
    pub document: Rc<RefCell<RichComposeDocument>>,
    pub intent: Rc<RefCell<ComposeIntent>>,
    pub session: Rc<Cell<u64>>,
    pub sending: Rc<Cell<Option<i64>>>,
    pub pace: RefCell<Pace>,
    /// The copy made for a composer: its session and draft.
    pub copy: Cell<Option<(u64, i64)>>,
}

impl Autosave {
    pub fn save(&self, at_once: bool) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        if !app.get_compose_open() || app.get_compose_sending() || self.sending.get().is_some() {
            return;
        }
        let account_id = i64::from(app.get_compose_account_id());
        let Some(core) = self.state.borrow().core.clone() else {
            return;
        };
        if account_id <= 0 {
            return;
        }
        let (to, cc, bcc) = (
            app.get_compose_to(),
            app.get_compose_cc(),
            app.get_compose_bcc(),
        );
        let (subject, body) = (app.get_compose_subject(), app.get_compose_body());
        let attachments = self
            .files
            .borrow()
            .iter()
            .map(|file| DraftAttachmentIn {
                file_path: file.path.to_string_lossy().into_owned(),
                filename: file.filename.clone(),
            })
            .collect::<Vec<_>>();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (&*to, &*cc, &*bcc, &*subject, &*body).hash(&mut hasher);
        for file in &attachments {
            file.file_path.hash(&mut hasher);
        }
        let security = crate::compose_security::choice(&app);
        format!("{security:?}").hash(&mut hasher);
        let content = hasher.finish();
        let now = Instant::now();
        if !self
            .pace
            .borrow_mut()
            .due(self.session.get(), content, now, at_once)
        {
            return;
        }
        let body_html = {
            let mut document = self.document.borrow_mut();
            if document.text() != body.as_str() {
                document.synchronize(body.as_str(), body.len() as i32, body.len() as i32);
            }
            if app.global::<ComposeMode>().get_plain() {
                None
            } else {
                compose_controller::html_to_send(
                    &document,
                    &self.intent.borrow(),
                    app.global::<AccountMailPreferences>()
                        .get_composer_signature_picture()
                        .as_str(),
                )
            }
        };
        let mut to = readable(&to);
        let news = app.global::<ComposeNews>();
        if news.get_news_account()
            && let Ok(with_groups) =
                crate::composer_news::with_groups(&to, &news.get_newsgroups())
        {
            to = with_groups;
        }
        let intent = self.intent.borrow().clone();
        let plain =
            compose_controller::text_to_send(&rich_compose::plain_text_of(body.as_str()), &intent);
        let sender = app
            .global::<AccountMailPreferences>()
            .get_composer_sender_email();
        let importance = rustmail_core::mime::MailImportance::parse(
            app.global::<ComposeScheduleUi>().get_importance().as_str(),
        );
        let session = self.session.get();
        let result = self.runtime.block_on(core.save_new_draft(
            ComposeMessage {
                draft_id: own_copy(self.copy.get(), session),
                account_id,
                sender_email: (!sender.is_empty()).then_some(sender.as_str()),
                to: &to,
                cc: &readable(&cc),
                bcc: &readable(&bcc),
                subject: &subject,
                body: &plain,
                body_html: body_html.as_deref(),
                attachments: &attachments,
                mode: &intent.mode,
                in_reply_to_message_id: intent.in_reply_to_message_id,
            },
            importance,
            security,
        ));
        match result {
            Ok(draft_id) => {
                self.copy.set(Some((session, draft_id)));
                self.pace.borrow_mut().saved(content, now);
            }
            // Writing goes on; the next turn tries again.
            Err(error) => tracing::warn!(%error, "could not autosave the draft"),
        }
    }

    /// The message was sent, saved or discarded: remove the copy made for it.
    pub fn drop_copy(&self) {
        let Some(id) = own_copy(self.copy.get(), self.session.get()) else {
            return;
        };
        self.copy.set(None);
        let Some(core) = self.state.borrow().core.clone() else {
            return;
        };
        if let Err(error) = self.runtime.block_on(core.file_core().delete_draft(id)) {
            tracing::warn!(%error, "could not remove the autosaved copy");
        }
    }

    /// Look at the composer every few seconds for as long as the timer lives.
    pub fn watch(self: &Rc<Self>) -> slint::Timer {
        let timer = slint::Timer::default();
        let this = Rc::clone(self);
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(2),
            move || this.save(false),
        );
        timer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_are_saved_and_not_too_often() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut pace = Pace::default();
        // What the composer opened with is not a change.
        assert!(!pace.due(1, 10, start, false));
        assert!(!pace.due(1, 10, after(60), false));
        assert!(!pace.due(1, 11, after(20), false));
        assert!(pace.due(1, 11, after(20), true));
        assert!(pace.due(1, 11, after(30), false));
        pace.saved(11, after(30));
        assert!(!pace.due(1, 11, after(90), true));
        assert!(!pace.due(1, 12, after(40), false));
        // Another composer starts over.
        assert!(!pace.due(2, 12, after(90), true));
    }

    #[test]
    fn a_composer_only_writes_to_its_own_copy() {
        assert_eq!(own_copy(None, 1), None);
        assert_eq!(own_copy(Some((1, 7)), 1), Some(7));
        assert_eq!(own_copy(Some((1, 7)), 2), None);
    }

    #[test]
    fn a_half_typed_address_is_left_out_of_a_save() {
        assert_eq!(readable("a@example.org, bo"), "a@example.org");
    }
}
