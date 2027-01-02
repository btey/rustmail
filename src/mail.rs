use crate::favicon::domain_from_address;
use crate::mail_scope::{LabelKind, Scope, StandardMailbox, TaskFolder};
use chrono::{DateTime, Datelike, Local, Utc};
use rustmail_core::{
    compose_cache,
    Core,
    config::Paths,
    events::CoreEvent,
    models::{
        Account, AccountConfig, ActionKind, ActionParams, AddPasswordAccountArgs, Address,
        CalendarConnection, CalendarEvent, CardDavConnection, ConnectCalendarArgs,
        ConnectCardDavArgs, ContactRecordCursor, ContactRecordPage, CreateEventArgs, CustomTheme,
        DraftAttachmentIn, FolderInfo, Label, MailGrouping, MailHistory, MailProfile, MailboxBadgeCounts,
        MessageCursor, MessageDetail, MessageSearchCursor, MessageSummary, PerformActionArgs,
        PortableAccountConfig, Provider, QueueSendArgs,
        QueueSendResult, SaveDraftArgs, SearchCursor, Settings, Snippet, ThreadCursor,
        ThreadSummary, View, normalized_workspace_list_pane_width,
    },
};
use std::sync::Arc;

#[cfg(test)]
#[derive(serde::Deserialize)]
pub struct EmailFixture {
    pub id: i32,
    pub account: String,
    pub folder: String,
    pub sender: String,
    pub address: String,
    pub initials: String,
    pub subject: String,
    pub preview: String,
    pub time: String,
    #[serde(default)]
    pub to: String,
    #[serde(rename = "label_summary")]
    pub label: String,
    pub unread: bool,
    pub starred: bool,
    pub has_attachments: bool,
    #[serde(default)]
    pub has_replied: bool,
    #[serde(default)]
    pub is_important: bool,
    #[serde(default)]
    pub server_missing: bool,
    #[serde(skip)]
    pub html: String,
}

/// A meeting invitation in a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invitation {
    pub event_id: i64,
    pub title: String,
    /// The time, in the local time zone, as text.
    pub when: String,
    pub place: String,
    pub organizer: String,
    /// "", "accepted", "tentative" or "declined": what was answered.
    pub answer: String,
}

impl Invitation {
    pub fn from_event(event: &rustmail_core::models::CalendarEvent) -> Self {
        use chrono::{Local, TimeZone};
        use crate::date_style::{full_date, time};
        let at = |millis: i64| Local.timestamp_millis_opt(millis).single();
        // Written the way the person chose in Settings (date order, clock).
        let when = match (at(event.starts_at), event.ends_at.and_then(at)) {
            (Some(start), _) if event.all_day => full_date(&start),
            (Some(start), Some(end)) if start.date_naive() == end.date_naive() => {
                format!("{} {} – {}", full_date(&start), time(&start), time(&end))
            }
            (Some(start), Some(end)) => format!(
                "{} {} – {} {}",
                full_date(&start),
                time(&start),
                full_date(&end),
                time(&end)
            ),
            (Some(start), None) => format!("{} {}", full_date(&start), time(&start)),
            _ => String::new(),
        };
        Self {
            event_id: event.id,
            title: event.summary.clone().unwrap_or_default(),
            when,
            place: event.location.clone().unwrap_or_default(),
            organizer: event.organizer.clone().unwrap_or_default(),
            answer: match event.rsvp_status.as_deref() {
                Some("ACCEPTED") => "accepted",
                Some("TENTATIVE") => "tentative",
                Some("DECLINED") => "declined",
                _ => "",
            }
            .into(),
        }
    }
}

/// Owned view data used by the Slint shell.
#[derive(Clone, Debug)]
pub struct MailMessage {
    pub id: i32,
    /// The stored message this entry shows, when it is a single message of an
    /// open conversation; 0 for a conversation row, whose `id` is the thread's.
    pub message_id: i64,
    pub thread_id: Option<i64>,
    pub account_id: i64,
    pub account: String,
    pub folder: String,
    pub sender: String,
    pub address: String,
    pub domain: String,
    pub initials: String,
    pub subject: String,
    pub preview: String,
    pub time: String,
    /// Milliseconds since the Unix epoch, used for local-date list sections.
    pub date_ms: i64,
    /// Short "a, b, c …" summary of the recipients for the header line.
    pub to: String,
    /// Full To/Cc/Bcc lists of the message, shown in the recipients popup.
    pub recipients: Vec<RecipientList>,
    pub label: String,
    pub unread: bool,
    pub starred: bool,
    pub has_attachments: bool,
    pub message_count: i64,
    pub attachments: Vec<rustmail_core::models::AttachmentMeta>,
    pub has_replied: bool,
    /// The sender marked it high importance.
    pub is_important: bool,
    /// Only kept on this computer: the server no longer has the message.
    pub server_missing: bool,
    /// Address the sender asked a read receipt for, when it may be sent.
    pub receipt_to: String,
    /// For a message the user sent: the people whose read receipts came back,
    /// separated by commas.
    pub receipts_back: String,
    /// The meeting invitation the message carries, to answer from the reader.
    pub invitation: Option<Invitation>,
    pub is_outgoing: bool,
    pub labels: Vec<i64>,
    pub html: Option<String>,
    pub text: Option<String>,
    /// The row is showing its snippet while the core fetches the real MIME
    /// body. The shell uses this to retry a missed/late MailUpdated event.
    pub body_pending: bool,
    /// Empty, or the strongest receiver-reported authentication kind:
    /// domain, microsoft, bimi, or brand.
    pub sender_verification: String,
}

/// One of the To (0), Cc (1) or Bcc (2) lists of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientList {
    pub kind: i32,
    pub addresses: Vec<Address>,
}

/// Recipients shown in the header line before it ends in an ellipsis.
const RECIPIENT_SUMMARY_LIMIT: usize = 3;

fn recipient_lists(message: &MessageDetail) -> Vec<RecipientList> {
    [(0, &message.to), (1, &message.cc), (2, &message.bcc)]
        .into_iter()
        .filter(|(_, addresses)| !addresses.is_empty())
        .map(|(kind, addresses)| RecipientList {
            kind,
            addresses: addresses.clone(),
        })
        .collect()
}

fn recipient_summary(message: &MessageDetail) -> String {
    let primary = if message.to.is_empty() {
        &message.cc
    } else {
        &message.to
    };
    let mut summary = primary
        .iter()
        .take(RECIPIENT_SUMMARY_LIMIT)
        .map(|address| address.email.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let total = message.to.len() + message.cc.len() + message.bcc.len();
    if total > primary.len().min(RECIPIENT_SUMMARY_LIMIT) {
        summary.push_str(" …");
    }
    summary
}

impl MailMessage {
    #[cfg(test)]
    pub fn from_fixture(email: EmailFixture) -> Self {
        Self {
            id: email.id,
            message_id: 0,
            thread_id: None,
            account_id: -1,
            account: email.account.to_owned(),
            folder: email.folder.to_owned(),
            sender: email.sender.to_owned(),
            address: email.address.to_owned(),
            domain: domain_from_address(&email.address).unwrap_or_default(),
            initials: email.initials.to_owned(),
            subject: email.subject.to_owned(),
            preview: email.preview.to_owned(),
            time: email.time.to_owned(),
            date_ms: (Local::now() - chrono::Duration::days(i64::from(email.id - 1)))
                .timestamp_millis(),
            to: email.to.to_owned(),
            label: email.label.to_owned(),
            unread: email.unread,
            starred: email.starred,
            has_attachments: email.has_attachments,
            message_count: 1,
            attachments: Vec::new(),
            has_replied: email.has_replied,
            is_important: email.is_important,
            server_missing: email.server_missing,
            receipt_to: String::new(),
            receipts_back: String::new(),
            invitation: None,
            is_outgoing: false,
            labels: Vec::new(),
            html: Some(email.html.to_owned()),
            text: None,
            body_pending: false,
            sender_verification: String::new(),
            recipients: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MailboxEntry {
    pub account_id: i64,
    pub folder_id: i64,
    pub parent_folder_id: i64,
    pub depth: usize,
    pub has_children: bool,
    pub is_standard: bool,
    pub is_selectable: bool,
    pub can_create_children: bool,
    pub can_rename: bool,
    pub can_delete: bool,
    pub label: String,
    /// Absent for account headings, which are not navigation targets.
    pub scope: Option<Scope>,
    pub context: String,
    pub detail: String,
    pub avatar: String,
    pub is_account: bool,
    pub count: String,
}

/// Borrowed compose fields passed together so draft and send operations share
/// one validated input shape without a long, error-prone positional argument
/// list.
pub struct ComposeMessage<'a> {
    pub draft_id: Option<i64>,
    pub account_id: i64,
    pub sender_email: Option<&'a str>,
    pub to: &'a str,
    pub cc: &'a str,
    pub bcc: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub body_html: Option<&'a str>,
    pub attachments: &'a [DraftAttachmentIn],
    pub mode: &'a str,
    pub in_reply_to_message_id: Option<i64>,
}

/// The latest concrete message in a selected thread, with the addressing data
/// needed to start a reply or forward without teaching the Slint view about
/// provider/thread internals.
#[derive(Clone, Debug)]
pub struct ComposeSource {
    pub message_id: i64,
    pub account_id: i64,
    pub account_email: String,
    pub sender_identities: Vec<rustmail_core::models::SenderIdentity>,
    pub default_sender_email: String,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    /// Where the sender wants answers, when not `from`.
    pub reply_to: Vec<Address>,
    pub subject: String,
    pub date: i64,
    pub text_body: String,
    /// The message's own HTML, for quoting it in a reply with its formatting.
    pub html_body: Option<String>,
    /// Its attachments (not the pictures inside the text), for a forward.
    pub attachments: Vec<rustmail_core::models::AttachmentMeta>,
}

/// The text a reply or forward quotes. A text made from HTML has lost where
/// the links go, so it is made again with the addresses.
fn quotable_text(text: Option<&str>, html: Option<&str>) -> Option<String> {
    let text = text.filter(|text| !text.trim().is_empty());
    let linked = html
        .filter(|_| text.is_none_or(|text| !text.contains("http")))
        .and_then(rustmail_core::mime::text_with_links);
    linked
        .or_else(|| text.map(str::to_owned))
        .or_else(|| {
            html.map(crate::email_document::fallback)
                .filter(|text| !text.trim().is_empty())
        })
        .map(crate::email_document::layout_safe)
}

/// The text shown for an AI error. "ai_not_configured" is a token the screen
/// replaces with its own translated explanation.
fn ai_error_text(error: rustmail_core::error::CoreError) -> String {
    match error {
        rustmail_core::error::CoreError::AiNotConfigured => AI_NOT_CONFIGURED.to_owned(),
        other => other.to_string(),
    }
}

pub(crate) const AI_NOT_CONFIGURED: &str = "ai_not_configured";

/// A conversation summary as plain text for the dialog.
pub(crate) fn format_summary(summary: &rustmail_core::models::AiThreadSummary) -> String {
    let mut out = String::new();
    for point in &summary.key_points {
        out.push_str("• ");
        out.push_str(point.trim());
        out.push('\n');
    }
    if !summary.timeline.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        for entry in &summary.timeline {
            out.push_str(entry.actor.trim());
            out.push_str(": ");
            out.push_str(entry.event.trim());
            out.push('\n');
        }
    }
    for (label, text) in [
        ("Next", summary.next_action.as_deref()),
        ("Reply", summary.proposed_reply.as_deref()),
    ] {
        if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
            out.push('\n');
            out.push_str(label);
            out.push_str(": ");
            out.push_str(text);
            out.push('\n');
        }
    }
    out.trim_end().to_owned()
}

#[derive(Clone, Debug)]
pub struct MailPage {
    pub account_revision: u64,
    pub messages: Vec<MailMessage>,
    pub labels: Vec<Label>,
    pub mailboxes: Vec<MailboxEntry>,
    pub next_cursor: Option<MailCursor>,
    pub account_count: usize,
    pub unified_mailboxes: Vec<MailboxEntry>,
}

/// What a mail action applies to: a whole conversation, or one message of a
/// list that shows messages on their own. Carried with each queued action, so
/// switching the list's grouping while it waits cannot change what it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailTarget {
    Thread(i64),
    Message(i64),
}

impl MailMessage {
    /// What an action on this list row applies to: the row's own message in
    /// a list of messages, otherwise its conversation.
    pub fn target(&self) -> Option<MailTarget> {
        if self.message_id != 0 {
            Some(MailTarget::Message(self.message_id))
        } else {
            self.thread_id.map(MailTarget::Thread)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailCursor {
    Thread(ThreadCursor),
    Search(SearchCursor),
    /// The message timeline of a list without conversations.
    Message(MessageCursor),
    MessageSearch(MessageSearchCursor),
}

#[derive(Clone, Debug)]
pub struct MailConversation {
    pub messages: Vec<MailMessage>,
}

#[derive(Clone, Debug)]
pub struct MailMetadata {
    pub account_revision: u64,
    pub scope: Scope,
    pub inbox_count: usize,
    pub mailboxes: Vec<MailboxEntry>,
    pub unified_mailboxes: Vec<MailboxEntry>,
}

struct PageLoadContext<'a> {
    scope: Scope,
    query: &'a str,
    cursor: Option<MailCursor>,
    limit: i64,
    include_counts: bool,
    accounts: &'a [Account],
    folders: &'a [FolderInfo],
}

/// Keep empty snippets explicit in both the mailbox row and the temporary
/// body shown while a message has no readable MIME content.
pub fn display_preview(preview: &str) -> String {
    if preview.trim().is_empty() {
        "(No content)".to_owned()
    } else {
        preview.to_owned()
    }
}

/// Thin native host adapter over the existing offline-first mail core.
/// Authentication, synchronization, persistence, folder discovery, draft
/// saving, and sending remain owned by rustmail-core rather than being
/// copied
/// into the Slint application.
#[derive(Clone)]
pub struct CoreMailSource {
    core: Arc<Core>,
    account_revision: Arc<std::sync::atomic::AtomicU64>,
    /// Whether lists show conversations or single messages. Read when a page
    /// is loaded, so the list and its cursors always agree.
    grouping: Arc<std::sync::Mutex<MailGrouping>>,
}

pub struct AccountSnapshot {
    pub revision: u64,
    pub accounts: Vec<Account>,
    pub configs: Vec<AccountConfig>,
}

impl CoreMailSource {
    pub fn account_revision(&self) -> u64 {
        self.account_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn load_account_snapshot(&self) -> Result<AccountSnapshot, String> {
        let revision = self.account_revision();
        let (accounts, configs) =
            tokio::try_join!(self.load_accounts(), self.load_account_configs())?;
        Ok(AccountSnapshot {
            revision,
            accounts,
            configs,
        })
    }

    pub(crate) fn account_preferences_core(&self) -> Arc<Core> {
        Arc::clone(&self.core)
    }

    pub(crate) fn file_core(&self) -> Arc<Core> {
        Arc::clone(&self.core)
    }
    pub async fn start(
        paths: Paths,
        credentials: rustmail_core::accounts::secrets::CredentialStoreHandle,
        oauth_redirects: rustmail_core::oauth::redirect::OAuthRedirectBrokerHandle,
    ) -> Result<Self, String> {
        let core = Core::start_mail_ui_with_platform(paths, credentials, oauth_redirects)
            .await
            .map_err(|error| error.to_string())?;
        let grouping = core
            .get_settings()
            .await
            .map_or(MailGrouping::Conversations, |settings| {
                settings.mail_grouping()
            });
        Ok(Self {
            core: Arc::new(core),
            account_revision: Arc::default(),
            grouping: Arc::new(std::sync::Mutex::new(grouping)),
        })
    }

    /// What lists show: conversations, or each message on its own.
    pub fn grouping(&self) -> MailGrouping {
        *self.grouping.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Switch what lists show. Returns whether it changed.
    pub fn set_grouping(&self, grouping: MailGrouping) -> bool {
        let mut current = self.grouping.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *current, grouping) != grouping
    }

    /// Save the "Conversation view" setting and switch the lists to it.
    pub async fn set_conversation_view(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self
            .core
            .get_settings()
            .await
            .map_err(|error| error.to_string())?;
        settings.conversation_view = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())?;
        self.set_grouping(if enabled {
            MailGrouping::Conversations
        } else {
            MailGrouping::Messages
        });
        Ok(())
    }

    /// Release background synchronization only after Slint has accepted the
    /// startup snapshot. This keeps migrations and sync from competing with
    /// the first visible frame.
    pub fn notify_ui_ready(&self) {
        self.core.notify_ui_ready();
    }

    pub async fn load_page(
        &self,
        scope: Scope,
        query: &str,
        cursor: Option<MailCursor>,
        limit: i64,
        include_counts: bool,
    ) -> Result<MailPage, String> {
        let revision = self.account_revision();
        let accounts = self
            .core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())?;
        let folders = self
            .core
            .list_folders(None)
            .await
            .map_err(|error| error.to_string())?;
        self.load_page_with_context(PageLoadContext {
            scope,
            query,
            cursor,
            limit,
            include_counts,
            accounts: &accounts,
            folders: &folders,
        })
        .await
        .map(|mut page| {
            page.account_revision = revision;
            page
        })
    }

    /// Startup needs the account list and first page together. Loading them in
    /// one adapter call avoids querying accounts a second time while retaining
    /// the account list if folder/page projection happens to fail.
    pub async fn load_startup_page(
        &self,
        preferred_scope: Scope,
        limit: i64,
    ) -> Result<(Vec<Account>, Scope, Option<MailPage>), String> {
        let accounts = self
            .core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())?;
        let (scope, page) = match self.core.list_folders(None).await {
            Ok(folders) => {
                let labels = self.core.list_labels().await.unwrap_or_default();
                let scope = validated_startup_scope(preferred_scope, &accounts, &folders, &labels);
                let page = self
                    .load_page_with_context(PageLoadContext {
                        scope,
                        query: "",
                        cursor: None,
                        limit,
                        include_counts: false,
                        accounts: &accounts,
                        folders: &folders,
                    })
                    .await
                    .ok();
                (scope, page)
            }
            Err(_) => (Scope::UNIFIED_INBOX.visible_for(&accounts), None),
        };
        Ok((accounts, scope, page))
    }

    /// Load exact sidebar badges independently of the latency-sensitive message
    /// page. Core events can therefore update counters live without delaying
    /// list rendering.
    pub async fn load_mail_metadata(&self, scope: Scope) -> Result<MailMetadata, String> {
        let revision = self.account_revision();
        let accounts = self
            .core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())?;
        let folders = self
            .core
            .list_folders(None)
            .await
            .map_err(|error| error.to_string())?;
        self.load_mail_metadata_with_context(scope, &accounts, &folders)
            .await
            .map(|mut metadata| {
                metadata.account_revision = revision;
                metadata
            })
    }

    async fn load_mail_metadata_with_context(
        &self,
        scope: Scope,
        accounts: &[Account],
        folders: &[FolderInfo],
    ) -> Result<MailMetadata, String> {
        let badges = self
            .core
            .mailbox_badge_counts_for(self.grouping())
            .await
            .map_err(|error| error.to_string())?;
        let mut task_counts = [0usize; 2];
        for (slot, view) in task_counts
            .iter_mut()
            .zip([View::WithTasks, View::WaitingOnReply])
        {
            // A count that cannot be read leaves the row without a badge.
            *slot = if self.grouping() == MailGrouping::Messages {
                self.core
                    .count_messages(view, None, None, None, None)
                    .await
            } else {
                self.core.count_threads(view, None, None).await
            }
            .unwrap_or_default();
        }
        Ok(MailMetadata {
            account_revision: self.account_revision(),
            scope,
            inbox_count: badges
                .iter()
                .map(|counts| counts.inbox.max(0) as usize)
                .sum(),
            mailboxes: mailbox_entries_with_counts(accounts, folders, &badges),
            unified_mailboxes: unified_mailbox_entries(&badges, task_counts),
        })
    }

    async fn load_page_with_context(
        &self,
        context: PageLoadContext<'_>,
    ) -> Result<MailPage, String> {
        let PageLoadContext {
            scope,
            query,
            cursor,
            limit,
            include_counts,
            accounts,
            folders,
        } = context;
        let labels = self
            .core
            .list_labels()
            .await
            .map_err(|error| error.to_string())?;
        let metadata = if include_counts {
            Some(
                self.load_mail_metadata_with_context(scope, accounts, folders)
                    .await?,
            )
        } else {
            None
        };
        let mailboxes = metadata
            .as_ref()
            .map(|metadata| metadata.mailboxes.clone())
            .unwrap_or_else(|| mailbox_entries(accounts, folders));
        let resolved = resolve_scope(scope, folders, &labels);

        let (messages, next_cursor): (Vec<MailMessage>, Option<MailCursor>) =
            if self.grouping() == MailGrouping::Messages {
                // One row per message: the row's id is the message id.
                if query.trim().is_empty() {
                    let cursor = match cursor {
                        None => None,
                        Some(MailCursor::Message(cursor)) => Some(cursor),
                        Some(_) => return Err("conversation cursor used for a message list".into()),
                    };
                    let page = self
                        .core
                        .list_messages(
                            resolved.view,
                            resolved.split_id,
                            resolved.account_id,
                            resolved.label_id,
                            resolved.folder_id,
                            (cursor, limit),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    (
                        page.messages
                            .into_iter()
                            .filter_map(|message| {
                                message_summary_to_message(message, accounts, resolved.title.as_str())
                            })
                            .collect(),
                        page.next_cursor.map(MailCursor::Message),
                    )
                } else {
                    let cursor = match cursor {
                        None => None,
                        Some(MailCursor::MessageSearch(cursor)) => Some(cursor),
                        Some(_) => return Err("mailbox cursor used for search".into()),
                    };
                    let page = self
                        .core
                        .search_chronological_messages(
                            query.trim().to_owned(),
                            resolved.account_id,
                            cursor,
                            limit,
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    (
                        page.messages
                            .into_iter()
                            .filter_map(|message| {
                                message_summary_to_message(message, accounts, resolved.title.as_str())
                            })
                            .collect(),
                        page.next_cursor.map(MailCursor::MessageSearch),
                    )
                }
            } else {
            let (threads, next_cursor) = if query.trim().is_empty() {
                let cursor = match cursor {
                    None => None,
                    Some(MailCursor::Thread(cursor)) => Some(cursor),
                    Some(_) => {
                        return Err("search cursor used for a mailbox".into());
                    }
                };
                let page = self
                    .core
                    .list_threads(
                        resolved.view,
                        resolved.split_id,
                        resolved.account_id,
                        resolved.label_id,
                        resolved.folder_id,
                        (cursor, limit),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                (page.threads, page.next_cursor.map(MailCursor::Thread))
            } else {
                // The mail list is a timeline: search narrows it, then presents
                // the newest matching threads first. Relevance-ranked retrieval
                // remains available to non-UI core consumers.
                let cursor = match cursor {
                    None => None,
                    Some(MailCursor::Search(cursor)) => Some(cursor),
                    Some(_) => return Err("mailbox cursor used for search".into()),
                };
                let page = self
                    .core
                    .search_chronological_page(
                        query.trim().to_owned(),
                        resolved.account_id,
                        cursor,
                        limit,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                (page.threads, page.next_cursor.map(MailCursor::Search))
            };
                let messages = threads
                    .into_iter()
                    .filter_map(|thread| summary_to_message(thread, accounts, resolved.title.as_str()))
                    .collect();
                (messages, next_cursor)
            };

        Ok(MailPage {
            account_revision: self.account_revision(),
            messages,
            labels,
            mailboxes,
            next_cursor,
            account_count: accounts.len(),
            unified_mailboxes: metadata
                .map(|metadata| metadata.unified_mailboxes)
                .unwrap_or_default(),
        })
    }

    /// Load the selected thread as independent messages. Bodies are still
    /// fetched lazily by the core and the UI expands only one message at a
    /// time, so opening a long conversation does not create a renderer per
    /// message.
    pub async fn load_conversation(
        &self,
        row: &MailMessage,
        selected_message_id: Option<i64>,
    ) -> Result<MailConversation, String> {
        let thread_id = row
            .thread_id
            .ok_or_else(|| "message is not backed by a core thread".to_owned())?;
        let mut thread = self
            .core
            .get_thread_outline(thread_id)
            .await
            .map_err(|error| error.to_string())?;
        // A row of the list without conversations is one message: the reader
        // shows that message alone, not the rest of its conversation.
        let single = row.message_id != 0;
        let selected_message_id = if single {
            Some(row.message_id)
        } else {
            selected_message_id
        }
        .filter(|id| thread.messages.iter().any(|message| message.id == *id))
        .or_else(|| thread.messages.last().map(|message| message.id))
        .ok_or_else(|| "thread has no messages".to_owned())?;
        let selected = self
            .core
            .get_body(selected_message_id)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(message) = thread
            .messages
            .iter_mut()
            .find(|message| message.id == selected_message_id)
        {
            *message = selected;
        }
        let mut messages = thread
            .messages
            .iter()
            .filter(|message| !single || message.id == selected_message_id)
            .filter_map(|message| {
                detail_to_conversation_message(row, message, message.id == selected_message_id)
            })
            .collect::<Vec<_>>();
        if messages.is_empty() {
            return Err("thread has no messages".to_owned());
        }
        // The invitations the messages carry (a lookup in the calendar
        // database, so only for the messages of a conversation that fit).
        for message in messages.iter_mut().take(50) {
            if message.message_id > 0
                && let Ok(Some(event)) = self.core.invitation_for_message(message.message_id).await
            {
                message.invitation = Some(Invitation::from_event(&event));
            }
        }
        Ok(MailConversation { messages })
    }

    /// Keep with this message the remote pictures the reader is about to
    /// download for it, so a reply or forward can carry them. Call only when
    /// the user allows remote images.
    pub fn keep_remote_images(&self, message_id: i64, html: &str) {
        let urls = compose_cache::remote_image_urls(html);
        if urls.is_empty() {
            return;
        }
        let core = Arc::clone(&self.core);
        crate::remote::keep_downloads(
            urls,
            Arc::new(move |url, bytes| {
                let core = Arc::clone(&core);
                tokio::spawn(async move {
                    if let Err(error) = core.keep_remote_image(message_id, url, bytes).await {
                        tracing::warn!("could not keep a remote image: {error}");
                    }
                });
            }),
        );
    }

    pub async fn load_compose_source(
        &self,
        row: &MailMessage,
        message_id: Option<i64>,
    ) -> Result<ComposeSource, String> {
        let thread_id = row
            .thread_id
            .ok_or_else(|| "message is not backed by a core thread".to_owned())?;
        let thread = self
            .core
            .get_thread(thread_id)
            .await
            .map_err(|error| error.to_string())?;
        let message = thread
            .messages
            .iter()
            .find(|message| Some(message.id) == message_id)
            .or_else(|| thread.messages.last())
            .ok_or_else(|| "thread has no messages".to_owned())?;
        let account_email = self
            .core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|account| account.id == message.account_id)
            .map(|account| account.email)
            .ok_or_else(|| "message account is no longer connected".to_owned())?;

        let sender_identities = self
            .core
            .list_sender_identities(message.account_id)
            .await
            .map_err(|error| error.to_string())?;
        let default_sender_email = self
            .core
            .default_sender_identity(message.account_id)
            .await
            .map_err(|error| error.to_string())?
            .email;

        let reply_to = self
            .core
            .message_reply_to(message.id)
            .await
            .map_err(|error| error.to_string())?;
        // Pictures downloaded while remote images were allowed travel with the
        // quote; any other remote picture is left out of it.
        let kept = self
            .core
            .kept_remote_images(message.id)
            .await
            .map_err(|error| error.to_string())?;
        let mut html_body = message
            .html_body
            .as_deref()
            .map(|html| compose_cache::embed_images(html, &kept));
        let mut text_body = quotable_text(
            message.text_body.as_deref(),
            message.html_body.as_deref(),
        )
        .unwrap_or_else(|| message.snippet.clone());
        // The quote does not pass the sender's tracking on to others.
        if crate::risk_controller::clean_links() {
            html_body = html_body.map(|html| rustmail_core::privacy::clean_html_links(&html));
            text_body = rustmail_core::privacy::clean_text_links(&text_body);
        }

        Ok(ComposeSource {
            reply_to,
            message_id: message.id,
            account_id: message.account_id,
            account_email,
            sender_identities,
            default_sender_email,
            from: message.from.clone(),
            to: message.to.clone(),
            cc: message.cc.clone(),
            subject: message.subject.clone(),
            date: message.date,
            text_body,
            html_body,
            attachments: message
                .attachments
                .iter()
                .filter(|attachment| !attachment.is_inline)
                .cloned()
                .collect(),
        })
    }

    /// The list row of one conversation, for showing it where the list being
    /// shown does not have it.
    pub async fn thread_row(&self, thread_id: i32) -> Result<Option<MailMessage>, String> {
        let summary = self
            .core
            .thread_summary(i64::from(thread_id))
            .await
            .map_err(|error| error.to_string())?;
        let accounts = self
            .core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())?;
        Ok(summary.and_then(|summary| summary_to_message(summary, &accounts, "Inbox")))
    }

    pub async fn load_draft(&self, row: &MailMessage) -> Result<SaveDraftArgs, String> {
        let thread_id = row
            .thread_id
            .ok_or_else(|| "draft is not backed by a core thread".to_owned())?;
        let thread = self
            .core
            .get_thread(thread_id)
            .await
            .map_err(|error| error.to_string())?;
        let draft_id = thread
            .messages
            .iter()
            .rev()
            .find(|message| message.is_draft)
            .map(|message| message.id)
            .ok_or_else(|| "thread has no editable draft".to_owned())?;
        self.core
            .get_draft(draft_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Subscribe before opening a message so the native shell can replace the
    /// temporary header/snippet view as soon as the asynchronously fetched
    /// body is committed by the sync engine.
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<CoreEvent> {
        self.core.bus.subscribe()
    }

    pub async fn set_load_remote_images(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self
            .core
            .get_settings()
            .await
            .map_err(|error| error.to_string())?;
        settings.load_remote_images = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn load_accounts(&self) -> Result<Vec<Account>, String> {
        self.core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn create_folder(
        &self,
        account_id: i64,
        parent_folder_id: Option<i64>,
        name: String,
    ) -> Result<(), String> {
        self.core
            .create_folder(account_id, parent_folder_id, name)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn rename_folder(&self, folder_id: i64, name: String) -> Result<(), String> {
        self.core
            .rename_folder(folder_id, name)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_folder(&self, folder_id: i64) -> Result<(), String> {
        self.core
            .delete_folder(folder_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn load_account_configs(&self) -> Result<Vec<AccountConfig>, String> {
        self.core
            .list_account_configs()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn import_account_configs(
        &self,
        configs: Vec<PortableAccountConfig>,
    ) -> Result<usize, String> {
        self.core
            .import_account_configs(configs)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn save_settings(&self, settings: Settings) -> Result<(), String> {
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_all_local_data(&self) -> Result<(), String> {
        self.core
            .delete_all_local_data()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn create_database_snapshot(
        &self,
        destination: std::path::PathBuf,
    ) -> Result<rustmail_core::DatabaseSnapshotManifest, String> {
        self.core
            .create_database_snapshot(destination)
            .await
            .map_err(|error| error.to_string())
    }

    /// Check a database snapshot folder without changing anything.
    pub async fn inspect_database_snapshot(
        &self,
        snapshot: std::path::PathBuf,
        secret: Option<zeroize::Zeroizing<String>>,
    ) -> Result<rustmail_core::SnapshotSummary, String> {
        self.core
            .inspect_database_snapshot(snapshot, secret)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn database_snapshot_is_encrypted(
        &self,
        snapshot: std::path::PathBuf,
    ) -> Result<bool, String> {
        self.core
            .database_snapshot_is_encrypted(snapshot)
            .await
            .map_err(|error| error.to_string())
    }

    /// Stage a snapshot so the next start restores it.
    pub async fn stage_database_restore(
        &self,
        snapshot: std::path::PathBuf,
        secret: Option<zeroize::Zeroizing<String>>,
    ) -> Result<rustmail_core::SnapshotSummary, String> {
        self.core
            .stage_database_restore(snapshot, secret)
            .await
            .map_err(|error| error.to_string())
    }

    /// What the start did about a staged restore (read once).
    pub fn take_restore_outcome(&self) -> Option<rustmail_core::RestoreOutcome> {
        self.core.take_restore_outcome()
    }

    pub async fn load_settings(&self) -> Result<Settings, String> {
        self.core
            .get_settings()
            .await
            .map_err(|error| error.to_string())
    }

    /// What to announce for fresh inbox mail: nothing when notifications are
    /// off, otherwise one notice per conversation (people only, unless the
    /// setting asks for all mail).
    pub async fn new_mail_notices(
        &self,
        thread_ids: Vec<i64>,
    ) -> Vec<rustmail_core::new_mail::NewMailNotice> {
        let Ok(settings) = self.load_settings().await else {
            return Vec::new();
        };
        if !settings.notifications_enabled {
            return Vec::new();
        }
        self.core
            .new_mail_notices(thread_ids, settings.notification_scope != "all")
            .await
            .unwrap_or_default()
    }

    pub async fn set_notification_settings(
        &self,
        notifications_enabled: bool,
        sound_enabled: bool,
        notification_scope: &str,
    ) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.notifications_enabled = notifications_enabled;
        settings.sound_enabled = sound_enabled;
        settings.notification_scope = match notification_scope {
            "all" => "all",
            _ => "important",
        }
        .to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_work_offline(&self, offline: bool) -> Result<(), String> {
        self.core
            .set_work_offline(offline)
            .await
            .map_err(|error| error.to_string())
    }

    /// Directory entries an earlier lookup found (name, address).
    pub fn directory_suggestions(
        &self,
        account_id: Option<i64>,
        query: &str,
        limit: usize,
    ) -> Vec<(String, String)> {
        self.core.directory_suggestions(account_id, query, limit)
    }

    /// Whether the account has an organization directory to ask (Microsoft
    /// 365 or ActiveSync).
    pub async fn has_directory_search(&self, account_id: i64) -> bool {
        self.core.has_directory_search(account_id).await
    }

    /// Ask the organization directory of a Microsoft 365 or ActiveSync
    /// account.
    pub async fn directory_search(
        &self,
        account_id: i64,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        self.core
            .directory_search(account_id, query, limit)
            .await
            .map_err(|error| error.to_string())
    }

    /// (offline, changes waiting) of the Microsoft 365 accounts.
    pub async fn offline_status(&self) -> Result<(bool, usize), String> {
        self.core
            .offline_status()
            .await
            .map_err(|error| error.to_string())
    }

    /// Mail changes the server refused that wait for retry or discard.
    pub async fn failed_changes(&self) -> Result<usize, String> {
        self.core
            .failed_changes(None)
            .await
            .map_err(|error| error.to_string())
    }

    /// Why the latest failed change failed (empty when nothing failed).
    pub async fn failed_change_reason(&self) -> String {
        self.core
            .failed_change_reason(None)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// The failed changes one by one (newest first, at most 50).
    pub async fn failed_change_rows(&self) -> Vec<rustmail_core::db::repo::actions::FailedChange> {
        self.core
            .failed_change_list(None, 500)
            .await
            .unwrap_or_default()
    }

    /// Retry (`true`) or discard (`false`) one failed change. For a discard the
    /// answer says whether the local change was undone.
    pub async fn decide_failed_change(&self, id: i64, retry: bool) -> Result<bool, String> {
        if retry {
            self.core.retry_failed_change(id).await
        } else {
            self.core
                .discard_failed_change_reverting(id)
                .await
                .map(|outcome| outcome == Some(true))
        }
        .map_err(|error| error.to_string())
    }

    pub async fn retry_failed_changes(&self) -> Result<usize, String> {
        self.core
            .retry_failed_changes(None)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn discard_failed_changes(&self) -> Result<usize, String> {
        self.core
            .discard_failed_changes(None)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_sync_interval_minutes(&self, minutes: i64) -> Result<(), String> {
        self.core
            .set_sync_interval_minutes(minutes)
            .await
            .map_err(|error| error.to_string())
    }

    /// Search a Microsoft 365 mailbox on the server; the hits are cached and
    /// announced as a mail update. Returns how many messages were added.
    pub async fn exchange_search(&self, account_id: i64, query: &str) -> Result<usize, String> {
        self.core
            .exchange_search(account_id, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn exchange_search_folder(
        &self,
        folder_id: i64,
        query: &str,
    ) -> Result<usize, String> {
        self.core
            .exchange_search_folder(folder_id, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn exchange_search_role(
        &self,
        account_id: i64,
        role: &str,
        query: &str,
    ) -> Result<usize, String> {
        self.core
            .exchange_search_role(account_id, role, query)
            .await
            .map_err(|error| error.to_string())
    }

    /// Asks a plain IMAP account's server to search (see `Core::imap_search`).
    pub async fn imap_search(&self, account_id: i64, query: &str) -> Result<usize, String> {
        self.core
            .imap_search(account_id, None, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn imap_search_folder(&self, folder_id: i64, query: &str) -> Result<usize, String> {
        self.core
            .imap_search_folder(folder_id, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn imap_search_role(
        &self,
        account_id: i64,
        role: &str,
        query: &str,
    ) -> Result<usize, String> {
        self.core
            .imap_search_role(account_id, role, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_account_mail_history(
        &self,
        account_id: i64,
        value: &str,
    ) -> Result<(), String> {
        let mail_history = MailHistory::from_storage(value)
            .ok_or_else(|| format!("unsupported mail history window: {value}"))?;
        self.core
            .set_account_mail_history(account_id, mail_history)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_account_sent_copy_policy(&self, account_id: i64, value: &str) -> Result<(), String> {
        let policy = rustmail_core::models::SentCopyPolicy::from_storage(value)
            .ok_or_else(|| format!("unsupported Sent copy policy: {value}"))?;
        self.core.set_account_sent_copy_policy(account_id, policy).await.map_err(|e| e.to_string())
    }

    pub async fn set_account_keep_missing(&self, account_id: i64, keep: bool) -> Result<(), String> {
        self.core.set_account_keep_missing(account_id, keep).await.map_err(|e| e.to_string())
    }

    pub async fn set_account_search_server(&self, account_id: i64, search: bool) -> Result<(), String> {
        self.core.set_account_search_server(account_id, search).await.map_err(|e| e.to_string())
    }

    pub async fn set_task_settings(
        &self,
        follow_up_default: i64,
        archive_on_create: bool,
    ) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.task_follow_up_default = follow_up_default.clamp(0, 3);
        settings.task_archive_on_create = archive_on_create;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Remember the widths of the task table's columns (status, due,
    /// priority, context, assignee), in pixels.
    pub async fn set_task_table_widths(&self, widths: Vec<i32>) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.task_table_widths = widths;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_task_display(
        &self,
        hide_completed: bool,
        compact_cards: bool,
        table_view: bool,
    ) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.task_hide_completed = hide_completed;
        settings.task_compact_cards = compact_cards;
        settings.task_table_view = table_view;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_task_shortcut(&self, shortcut: String) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.task_shortcut = match shortcut.as_str() {
            "t" | "off" => shortcut,
            _ => String::new(),
        };
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_task_defaults(
        &self,
        defaults: TaskDefaults,
    ) -> Result<(), String> {
        let TaskDefaults { project, context, status, columns, wip_limit, calendar, activity_group_minutes } = defaults;
        let mut settings = self.load_settings().await?;
        settings.task_activity_group_minutes = activity_group_minutes;
        // `<account id>:<calendar id>`, or empty for the local calendar.
        settings.task_default_calendar = match calendar.split_once(':') {
            Some((account, id))
                if account.parse::<i64>().is_ok() && id.parse::<i64>().is_ok() =>
            {
                calendar
            }
            _ => String::new(),
        };
        settings.task_default_wip_limit = match wip_limit {
            3 | 5 | 10 => wip_limit,
            _ => 0,
        };
        settings.task_project_columns = match columns.as_str() {
            "simple" => columns,
            _ => "full".into(),
        };
        settings.task_default_project = project;
        settings.task_default_context = context;
        settings.task_default_status = match status.as_str() {
            "next" | "waiting" | "scheduled" => status,
            _ => "inbox".into(),
        };
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_undo_send_seconds(&self, seconds: i64) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.undo_send_seconds = seconds;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_hide_read_receipt_requests(&self, hide: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.hide_read_receipt_requests = hide;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Days a shared link works (0 = for ever) and whether it has a password.
    pub async fn set_share_link_options(&self, days: u32, password: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.share_link_expiry_days = days.min(3650);
        settings.share_link_password = password;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_skip_mark_all_read_question(&self, skip: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.skip_mark_all_read_question = skip;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_corner_style(&self, style: u8) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.corner_style = style.min(2);
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_attachment_open(&self, mode: u8, qube: String) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.attachment_open_mode = mode.min(1);
        settings.attachment_open_qube = qube.chars().take(64).collect();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_attachment_open_rules(&self, rules: String) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.attachment_open_rules = rules.chars().take(2000).collect();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_gpg_keyserver(&self, server: String) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.gpg_keyserver = server.chars().take(300).collect();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_qubes_features(&self, choices: QubesChoices) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.qubes_features = choices.enabled;
        settings.qubes_neutral_hello = choices.neutral_hello;
        settings.qubes_link_mode = choices.link_mode.min(1);
        settings.qubes_link_qube = choices.link_qube.trim().chars().take(64).collect();
        settings.qubes_preview_disposable = choices.preview_disposable;
        settings.qubes_strip_metadata = choices.strip_metadata;
        settings.qubes_clear_clipboard = choices.clear_clipboard;
        settings.qubes_clipboard_seconds =
            rustmail_core::qubes::allowed_clipboard_seconds(choices.clipboard_seconds) as u32;
        settings.qubes_link_rules = choices.link_rules.trim().chars().take(2000).collect();
        settings.qubes_sender_rules = choices.sender_rules.trim().chars().take(2000).collect();
        settings.qubes_vault_qube = choices.vault_qube.trim().chars().take(64).collect();
        settings.qubes_tor_mode = choices.tor_mode;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_mail_oldest_first(&self, oldest_first: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.mail_oldest_first = oldest_first;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_mail_sidebar_width(&self, width: u32) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.mail_sidebar_width = width.min(480);
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_mail_list_comfortable(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.mail_list_comfortable = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_mark_read_delay(&self, seconds: u32) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.mark_read_delay_seconds = seconds.min(60);
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_mark_read_on_open(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.mark_read_on_open = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_contact_discovery_settings(
        &self,
        collect_outgoing: bool,
        collect_incoming: bool,
        suggest_all_accounts: bool,
        suggest_learned: bool,
    ) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.collect_outgoing_contacts = collect_outgoing;
        settings.collect_incoming_contacts = collect_incoming;
        settings.contact_suggest_all_accounts = suggest_all_accounts;
        settings.suggest_learned_contacts = suggest_learned;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn clear_contact_suggestions(&self) -> Result<usize, String> {
        self.core
            .clear_contact_suggestions()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_theme(&self, theme: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.theme = match theme {
            "dark" => "carbon",
            "light" => "snow",
            _ => "system",
        }
        .to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_theme_preset(&self, preset: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.theme_preset = match preset {
            "teal" | "green" | "purple" | "custom" => preset,
            _ => "default",
        }
        .to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_message_appearance(&self, preference: &str) -> Result<(), String> {
        let preference = rustmail_core::models::MessageAppearance::parse(preference)
            .ok_or("Unknown message appearance")?;
        let mut settings = self.load_settings().await?;
        settings.message_appearance = preference;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_custom_theme(&self, custom_theme: CustomTheme) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.custom_theme = custom_theme;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_language(&self, language: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.language = crate::normalized_language_preference(language).to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_monochrome_sidebar_icons(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.monochrome_sidebar_icons = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_date_style(&self, order: &str, clock_format: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.date_order = order.to_owned();
        settings.clock_format = clock_format.to_owned();
        // The older yes/no is kept in step, and cleared by "System" so it
        // cannot keep a 12-hour clock the person has since given up.
        settings.clock_12h = clock_format == "12h";
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_text_size(&self, size: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.text_size = size.to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Answer a meeting invitation: "accepted", "tentative" or "declined".
    pub async fn answer_invitation(&self, event_id: i64, response: &str) -> Result<(), String> {
        self.core
            .rsvp_event(rustmail_core::models::RsvpEventArgs {
                event_id,
                response: response.to_owned(),
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn set_empty_trash_on_exit(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.empty_trash_on_exit = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Empty the trash folders if the user asked for that when quitting. The
    /// wait is bounded, so an unreachable server cannot keep the app running.
    pub async fn empty_trash_on_exit(&self) -> Result<(), String> {
        if !self.load_settings().await?.empty_trash_on_exit {
            return Ok(());
        }
        let emptied = self
            .core
            .empty_trash_before_exit(std::time::Duration::from_secs(10))
            .await
            .map_err(|error| error.to_string())?;
        if !emptied {
            tracing::warn!("the trash could not be emptied before quitting");
        }
        Ok(())
    }

    /// Send what is only waiting out the undo-send delay, before quitting.
    pub async fn send_held_before_exit(&self) -> Result<(), String> {
        let unsent = self
            .core
            .send_held_before_exit(std::time::Duration::from_secs(20))
            .await
            .map_err(|error| error.to_string())?;
        if unsent > 0 {
            tracing::warn!(unsent, "messages stay queued for the next start");
        }
        Ok(())
    }

    pub async fn add_sender_contact(
        &self,
        sender: &rustmail_core::models::Address,
        account_id: i64,
    ) -> Result<bool, String> {
        self.core
            .add_sender_contact(
                sender.name.as_deref().unwrap_or_default(),
                &sender.email,
                account_id,
            )
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn redirect_warnings(
        &self,
        message_id: i64,
        to: &str,
    ) -> Vec<rustmail_core::send_guard::GuardWarning> {
        let to = parse_recipients(to)
            .unwrap_or_default()
            .into_iter()
            .map(|address| address.email)
            .collect();
        self.core
            .redirect_warnings(message_id, to)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "recipient check failed");
                Vec::new()
            })
    }

    pub async fn redirect_message(&self, message_id: i64, to: &str) -> Result<(), String> {
        let to = parse_recipients(to)?
            .into_iter()
            .map(|address| address.email)
            .collect();
        self.core
            .redirect_message(message_id, to)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_send_plain_text(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.send_plain_text = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Save the AI endpoint and model (one model for every tier) and, when
    /// `key` is not empty, the API key. The address must be http:// or https://.
    pub async fn save_ai_settings(
        &self,
        base_url: &str,
        model: &str,
        key: &str,
    ) -> Result<(), String> {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        let model = model.trim().to_owned();
        if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
            return Err("the address must start with https:// or http://".into());
        }
        if model.is_empty() || model.chars().count() > 200 || model.contains(char::is_whitespace) {
            return Err("enter the model name".into());
        }
        let mut settings = self.load_settings().await?;
        settings.ai_base_url = base_url;
        settings.ai_model_instant = model.clone();
        settings.ai_model_cheap = model.clone();
        settings.ai_model_intelligent = model;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())?;
        if !key.trim().is_empty() {
            self.core
                .set_ai_key(key.to_owned())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub async fn translate_text(&self, text: String, language: String) -> Result<String, String> {
        self.core
            .ai_translate(text, language)
            .await
            .map_err(ai_error_text)
    }

    /// The AI summary of a conversation as text: key points, what happened,
    /// the next thing owed and a possible reply.
    pub async fn summarize_thread(&self, thread_id: i64) -> Result<String, String> {
        self.core
            .ai_summarize(thread_id)
            .await
            .map(|summary| format_summary(&summary))
            .map_err(ai_error_text)
    }

    pub async fn set_spelling_languages(&self, languages: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.spelling_languages = languages.trim().to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_spelling_enabled(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.spelling_enabled = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_reduce_motion(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.reduce_motion = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_reverse_scroll(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.reverse_scroll = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Back every Local folders account up into its own folder below
    /// `destination`. Returns how many accounts and files were saved.
    pub async fn backup_local_accounts(
        &self,
        destination: std::path::PathBuf,
    ) -> Result<(usize, u64), String> {
        let accounts: Vec<_> = self
            .core
            .list_accounts()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|account| account.mail_protocol == rustmail_core::models::MailProtocol::Local)
            .collect();
        if accounts.is_empty() {
            return Err("none".into());
        }
        let mut files = 0;
        for account in &accounts {
            let name: String = account
                .email
                .chars()
                .map(|c| if c.is_alphanumeric() || "@.-_".contains(c) { c } else { '_' })
                .collect();
            let report = self
                .core
                .backup_local_account(account.id, destination.join(name))
                .await
                .map_err(|error| format!("{}: {error}", account.email))?;
            files += report.files;
        }
        Ok((accounts.len(), files))
    }

    /// Restore a local-account backup into a new or empty folder.
    pub async fn restore_local_account(
        &self,
        backup: std::path::PathBuf,
        target: std::path::PathBuf,
    ) -> Result<String, String> {
        self.core
            .restore_local_account(backup, target)
            .await
            .map(|account| account.email)
            .map_err(|error| error.to_string())
    }

    /// The groups a news server offers (name, description), for choosing
    /// subscriptions before the account exists.
    pub async fn list_news_groups(
        &self,
        args: AddPasswordAccountArgs,
        pattern: Option<String>,
    ) -> Result<Vec<(String, String)>, String> {
        self.core
            .list_news_groups(&args, pattern.as_deref())
            .await
            .map_err(|error| error.to_string())
    }

    /// The subscriptions of all news accounts as `.newsrc` text, if any.
    pub async fn export_newsrc(&self) -> Result<Option<String>, String> {
        self.core.export_newsrc().await.map_err(|error| error.to_string())
    }

    pub async fn set_cross_account_drop_moves(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.cross_account_drop_moves = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    /// Copy, or move when the preference says so, a conversation into a folder
    /// of a Local folders account. Anything that was not copied is an error,
    /// so the list restores the row and says why. A finished move returns
    /// what `undo_move` needs.
    pub async fn copy_thread_to_folder(
        &self,
        thread_id: i64,
        target_folder_id: i64,
    ) -> Result<Option<rustmail_core::MoveUndo>, String> {
        let moves = self.load_settings().await?.cross_account_drop_moves;
        self.copy_thread(thread_id, target_folder_id, moves).await
    }

    /// Copy or move a conversation into a folder of a Local folders account;
    /// the choice is the caller's (the menu says which). A finished move
    /// returns what `undo_move` needs.
    pub async fn copy_thread(
        &self,
        thread_id: i64,
        target_folder_id: i64,
        moves: bool,
    ) -> Result<Option<rustmail_core::MoveUndo>, String> {
        self.copy_threads(vec![thread_id], target_folder_id, moves)
            .await
    }

    /// The same for several conversations at once (the checked messages).
    pub async fn copy_threads(
        &self,
        thread_ids: Vec<i64>,
        target_folder_id: i64,
        moves: bool,
    ) -> Result<Option<rustmail_core::MoveUndo>, String> {
        let report = self
            .core
            .copy_threads_to_folder(thread_ids, target_folder_id, moves)
            .await
            .map_err(|error| error.to_string())?;
        match report.problem() {
            Some(problem) => Err(problem),
            None => Ok(report.undo),
        }
    }

    /// Put a move across accounts back.
    /// Puts back the last trash, archive, spam, read, star or label action
    /// (within 30 seconds); `false` when there is none.
    pub async fn undo_last_action(&self) -> Result<bool, String> {
        self.core
            .undo_last()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn undo_move(&self, undo: rustmail_core::MoveUndo) -> Result<(), String> {
        self.core
            .undo_move(undo)
            .await
            .map_err(|error| error.to_string())
    }

    /// The folders of Local accounts, for the "copy to" list.
    pub async fn local_copy_targets(&self) -> Vec<rustmail_core::LocalCopyTarget> {
        self.core.local_copy_targets().await.unwrap_or_default()
    }

    pub async fn set_show_avatars(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.show_avatars = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_group_mail_by_date(&self, enabled: bool) -> Result<(), String> {
        self.core
            .set_group_mail_by_date(enabled)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_workspace_layout(&self, layout: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.workspace_layout = match layout {
            "minimal" => "minimal",
            _ => "default",
        }
        .to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_workspace_list_pane_width(&self, width: i64) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.workspace_list_pane_width = normalized_workspace_list_pane_width(width);
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn save_mail_profile(
        &self,
        profile_id: Option<String>,
        name: String,
        color: String,
    ) -> Result<(Settings, MailProfile), String> {
        self.core
            .save_mail_profile(profile_id, name, color)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn assign_account_profile(
        &self,
        account_id: i64,
        profile_id: Option<String>,
    ) -> Result<Settings, String> {
        self.core
            .assign_account_profile(account_id, profile_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_mail_profile(&self, profile_id: String) -> Result<Settings, String> {
        self.core
            .delete_mail_profile(profile_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_show_account_badges(&self, enabled: bool) -> Result<Settings, String> {
        self.core
            .set_show_account_badges(enabled)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_account_color(
        &self,
        account_id: i64,
        color: Option<String>,
    ) -> Result<Settings, String> {
        self.core
            .set_account_color(account_id, color)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_close_to_tray(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.close_to_tray = enabled;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_lock_after_minutes(&self, minutes: u32) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.lock_after_minutes = minutes;
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_window_frame(&self, frame: &str) -> Result<(), String> {
        let mut settings = self.load_settings().await?;
        settings.window_frame = frame.to_owned();
        self.core
            .set_settings(settings)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn reorder_account(
        &self,
        source_id: i64,
        target_id: i64,
        after: bool,
    ) -> Result<(), String> {
        self.core
            .reorder_account(source_id, target_id, after)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn remove_account(&self, account_id: i64) -> Result<(), String> {
        let result = self
            .core
            .remove_account(account_id)
            .await
            .map_err(|error| error.to_string());
        // Includes partial failures: snapshots read before the cross-store
        // operation finished must never restore deleted account data.
        self.account_revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        result
    }

    pub async fn list_contacts(
        &self,
        prefix: String,
        account_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Address>, String> {
        self.core
            .list_contacts(prefix, account_id, limit)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn list_email_templates(&self) -> Result<Vec<Snippet>, String> {
        self.core
            .list_snippets()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn save_email_template(
        &self,
        id: Option<i64>,
        name: String,
        shortcut: Option<String>,
        subject: Option<String>,
        body: String,
    ) -> Result<Snippet, String> {
        self.core
            .save_snippet(id, name, shortcut, subject, body)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_email_template(&self, id: i64) -> Result<(), String> {
        self.core
            .delete_snippet(id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn use_email_template(&self, id: i64) -> Result<(), String> {
        self.core
            .use_snippet(id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn load_contact_page(
        &self,
        scope: String,
        query: String,
        cursor: Option<ContactRecordCursor>,
        limit: i64,
    ) -> Result<ContactRecordPage, String> {
        let favorites_only = scope == "Favorites";
        let suggestions_only = scope == "Suggestions";
        let account_id = scope
            .strip_prefix("Account:")
            .and_then(|value| value.parse().ok());
        self.core
            .list_contact_record_page(
                query,
                account_id,
                favorites_only,
                suggestions_only,
                cursor,
                limit,
            )
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn save_contact_in_book(
        &self,
        contact: rustmail_core::models::ContactRecord,
        address_book: Option<i64>,
    ) -> Result<rustmail_core::models::ContactRecord, String> {
        self.core
            .save_contact_in_book(contact, address_book)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn list_addressbooks(
        &self,
        account_id: Option<i64>,
    ) -> Result<Vec<rustmail_core::models::AddressBook>, String> {
        self.core
            .list_addressbooks(account_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn contact_photo(&self, id: i64) -> Result<Option<Vec<u8>>, String> {
        self.core
            .contact_photo(id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_contact_photo(
        &self,
        id: i64,
        photo: Option<Vec<u8>>,
    ) -> Result<(), String> {
        self.core
            .set_contact_photo(id, photo)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_contact(&self, id: i64) -> Result<(), String> {
        self.core
            .delete_contact(id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn connect_carddav(
        &self,
        account_id: i64,
        url: String,
        username: String,
        password: String,
    ) -> Result<(), String> {
        self.core
            .connect_carddav(ConnectCardDavArgs {
                account_id,
                url,
                username,
                password,
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn load_carddav_connections(&self) -> Result<Vec<CardDavConnection>, String> {
        self.core
            .list_carddav_connections()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_account_carddav_enabled(
        &self,
        account_id: i64,
        enabled: bool,
    ) -> Result<(), String> {
        self.core
            .set_account_carddav_enabled(account_id, enabled)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn disconnect_carddav(&self, account_id: i64) -> Result<(), String> {
        self.core
            .disconnect_carddav(account_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Archive, delete, star and so on, for a conversation or one message.
    pub async fn perform_target_action(
        &self,
        target: MailTarget,
        action: &str,
    ) -> Result<(), String> {
        match target {
            MailTarget::Thread(thread_id) => self.perform_message_action(thread_id, action).await,
            MailTarget::Message(message_id) => {
                let kind = ActionKind::parse(action)
                    .ok_or_else(|| format!("unsupported message action: {action}"))?;
                self.core
                    .perform_message_action(kind, vec![message_id], None)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
        }
    }

    pub async fn perform_target_label(
        &self,
        target: MailTarget,
        label_id: i64,
        add: bool,
    ) -> Result<(), String> {
        match target {
            MailTarget::Thread(thread_id) => self.perform_label_action(thread_id, label_id, add).await,
            MailTarget::Message(message_id) => self
                .core
                .perform_message_action(
                    if add {
                        ActionKind::AddLabel
                    } else {
                        ActionKind::RemoveLabel
                    },
                    vec![message_id],
                    Some(ActionParams {
                        wake_at: None,
                        target_folder_id: None,
                        label_id: Some(label_id),
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
        }
    }

    pub async fn move_target_to_folder(
        &self,
        target: MailTarget,
        target_folder_id: i64,
    ) -> Result<(), String> {
        match target {
            MailTarget::Thread(thread_id) => {
                self.move_thread_to_folder(thread_id, target_folder_id).await
            }
            MailTarget::Message(message_id) => self
                .core
                .perform_message_action(
                    ActionKind::Move,
                    vec![message_id],
                    Some(ActionParams {
                        wake_at: None,
                        target_folder_id: Some(target_folder_id),
                        label_id: None,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
        }
    }

    /// Tab routing belongs to the conversation, so a message routes its own.
    pub async fn route_target_to_tab(&self, target: MailTarget, tab: String) -> Result<(), String> {
        let thread_id = match target {
            MailTarget::Thread(thread_id) => thread_id,
            MailTarget::Message(message_id) => self
                .core
                .db
                .read(move |conn| rustmail_core::db::repo::messages::ids_by_thread(conn, &[message_id]))
                .await
                .map_err(|error| error.to_string())?
                .first()
                .map(|(thread_id, _)| *thread_id)
                .ok_or_else(|| "message is no longer available".to_owned())?,
        };
        self.route_thread_to_tab(thread_id, tab).await
    }

    pub async fn perform_message_action(&self, thread_id: i64, action: &str) -> Result<(), String> {
        let kind = ActionKind::parse(action)
            .ok_or_else(|| format!("unsupported message action: {action}"))?;
        self.core
            .perform_action(PerformActionArgs {
                kind,
                thread_ids: vec![thread_id],
                params: None,
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// The original of a message (downloaded when the app does not keep it),
    /// for "Forward as attachment".
    pub async fn forwardable_original(&self, message_id: i64) -> Result<Vec<u8>, String> {
        self.core
            .forwardable_original(message_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Block the sender of a message: their mail goes to Spam from now on.
    /// Asks the sender's list to stop writing (RFC 8058 one-click, the list's
    /// mailto, or the page to finish in a browser).
    pub async fn unsubscribe_message(
        &self,
        message_id: i64,
    ) -> Result<rustmail_core::models::UnsubscribeOutcome, String> {
        self.core
            .unsubscribe_message(message_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn block_sender(&self, message_id: i64) -> Result<String, String> {
        self.core
            .block_sender(message_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Whether the conversation of `message_id` is ignored.
    pub async fn conversation_ignored(&self, message_id: i64) -> bool {
        self.core
            .conversation_ignored(message_id)
            .await
            .unwrap_or(false)
    }

    pub async fn set_conversation_ignored(
        &self,
        message_id: i64,
        ignored: bool,
    ) -> Result<(), String> {
        self.core
            .set_conversation_ignored(message_id, ignored)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn import_attached_keys(&self, message_id: i64) -> Result<Vec<String>, String> {
        self.core
            .import_attached_keys(message_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Add the contacts of a vCard or CSV file to the address book.
    pub async fn import_contacts(
        &self,
        text: String,
        format: rustmail_core::contacts_io::ContactFormat,
    ) -> Result<rustmail_core::contacts_io::ImportSummary, String> {
        self.core
            .import_contacts(text, format)
            .await
            .map_err(|error| error.to_string())
    }

    /// The saved address book as vCard or CSV text.
    pub async fn export_contacts(
        &self,
        format: rustmail_core::contacts_io::ContactFormat,
    ) -> Result<String, String> {
        self.core
            .export_contacts(format)
            .await
            .map_err(|error| error.to_string())
    }

    /// Mark every unread message in one folder as read.
    pub async fn mark_folder_read(&self, folder_id: i64) -> Result<usize, String> {
        self.core
            .mark_folder_read(folder_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Leave a folder of an IMAP account out of the background sync.
    pub async fn set_folder_synced(&self, folder_id: i64, synced: bool) -> Result<(), String> {
        self.core
            .set_folder_synced(folder_id, synced)
            .await
            .map_err(|error| error.to_string())
    }

    /// Mark every unread conversation of a standard list (the Inbox, Starred,
    /// Archive, Spam or Trash of one account or of all) as read. A scope that
    /// is not one of those marks nothing.
    pub async fn mark_scope_read(&self, scope: Scope) -> Result<usize, String> {
        let (view, account_id) = match scope {
            Scope::Unified(mailbox) => (standard_mailbox_view(mailbox), None),
            Scope::Account {
                account_id,
                mailbox,
            } => (standard_mailbox_view(mailbox), Some(account_id)),
            _ => return Ok(0),
        };
        self.core
            .mark_view_read(view, account_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn list_saved_searches(
        &self,
    ) -> Result<Vec<rustmail_core::saved_searches::SavedSearch>, String> {
        self.core
            .list_saved_searches()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn save_search(
        &self,
        name: String,
        query: String,
    ) -> Result<rustmail_core::saved_searches::SavedSearch, String> {
        self.core
            .save_search(name, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn rename_saved_search(
        &self,
        id: i64,
        name: String,
    ) -> Result<rustmail_core::saved_searches::SavedSearch, String> {
        self.core
            .rename_saved_search(id, name)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn update_saved_search_query(
        &self,
        id: i64,
        query: String,
    ) -> Result<rustmail_core::saved_searches::SavedSearch, String> {
        self.core
            .update_saved_search_query(id, query)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_saved_search(&self, id: i64) -> Result<(), String> {
        self.core
            .delete_saved_search(id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn empty_trash(&self, account_id: Option<i64>) -> Result<(), String> {
        self.core
            .empty_trash(account_id)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn perform_label_action(
        &self,
        thread_id: i64,
        label_id: i64,
        add: bool,
    ) -> Result<(), String> {
        self.core
            .perform_action(PerformActionArgs {
                kind: if add {
                    ActionKind::AddLabel
                } else {
                    ActionKind::RemoveLabel
                },
                thread_ids: vec![thread_id],
                params: Some(ActionParams {
                    wake_at: None,
                    target_folder_id: None,
                    label_id: Some(label_id),
                }),
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn move_thread_to_folder(
        &self,
        thread_id: i64,
        target_folder_id: i64,
    ) -> Result<(), String> {
        self.core
            .perform_action(PerformActionArgs {
                kind: ActionKind::Move,
                thread_ids: vec![thread_id],
                params: Some(ActionParams {
                    wake_at: None,
                    target_folder_id: Some(target_folder_id),
                    label_id: None,
                }),
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn route_thread_to_tab(&self, thread_id: i64, target: String) -> Result<(), String> {
        self.core
            .route_thread_to_tab(thread_id, target)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn save_label(
        &self,
        id: Option<i64>,
        name: &str,
        color: &str,
        owner_account_id: Option<i64>,
    ) -> Result<Label, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("enter a label name".to_owned());
        }
        let labels = self
            .core
            .list_labels()
            .await
            .map_err(|error| error.to_string())?;
        let position = match id {
            Some(id) => labels
                .iter()
                .find(|label| label.id == id)
                .map(|label| label.position)
                .ok_or_else(|| "label no longer exists".to_owned())?,
            None => labels
                .iter()
                .filter(|label| !label.is_auto && label.owner_account_id == owner_account_id)
                .map(|label| label.position)
                .max()
                .unwrap_or(-1)
                .saturating_add(1),
        };
        self.core
            .save_label(
                id,
                name.to_owned(),
                color.to_owned(),
                position,
                owner_account_id,
            )
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_label(&self, id: i64) -> Result<(), String> {
        self.core
            .delete_label(id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn sync_now(&self, account_id: Option<i64>) -> Result<(), String> {
        self.core
            .sync_now(account_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn add_password_account(
        &self,
        args: AddPasswordAccountArgs,
    ) -> Result<Account, String> {
        self.core
            .add_account_password(args)
            .await
            .map_err(|error| error.to_string())
    }

    /// Starts the OAuth sign-in with the proxy chosen in the account form.
    pub async fn start_oauth_with_calendar_via<F>(
        &self,
        provider: Provider,
        connect_calendar: bool,
        proxy: Option<rustmail_core::exchange::ExchangeProxy>,
        open_url: F,
    ) -> Result<Account, String>
    where
        F: Fn(String) -> Result<(), String> + Clone + Send + 'static,
    {
        self.core
            .start_oauth_with_calendar_via(provider, connect_calendar, proxy, open_url)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_network_proxy(
        &self,
        value: &str,
    ) -> Result<rustmail_core::models::Settings, String> {
        self.core
            .set_network_proxy(value)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn load_events(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<CalendarEvent>, String> {
        self.core
            .list_events(start_ms, end_ms)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn create_event(&self, args: CreateEventArgs) -> Result<CalendarEvent, String> {
        self.core
            .create_event(args)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn update_event(
        &self,
        args: rustmail_core::models::UpdateEventArgs,
    ) -> Result<CalendarEvent, String> {
        self.core
            .update_event(args)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn delete_event(&self, event_id: i64) -> Result<(), String> {
        self.core
            .delete_event(event_id, false)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn load_calendar_connections(&self) -> Result<Vec<CalendarConnection>, String> {
        self.core
            .list_calendar_connections()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn load_calendars(
        &self,
        account_id: Option<i64>,
    ) -> Result<Vec<rustmail_core::models::Calendar>, String> {
        self.core
            .list_calendars(account_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn connect_provider_calendar<F>(
        &self,
        account_id: i64,
        provider: Provider,
        open_url: F,
    ) -> Result<(), String>
    where
        F: FnOnce(String) -> Result<(), String> + Send + 'static,
    {
        match provider {
            Provider::Gmail => self
                .core
                .connect_google_calendar(account_id, open_url)
                .await
                .map_err(|error| error.to_string())?,
            Provider::Microsoft => self
                .core
                .connect_microsoft_calendar(account_id, open_url)
                .await
                .map_err(|error| error.to_string())?,
            Provider::Imap => return Err("use CalDAV for an IMAP account".into()),
        };
        Ok(())
    }

    /// Connects a Gmail account's Google contacts (browser consent).
    pub async fn connect_google_contacts<F>(&self, account_id: i64, open_url: F) -> Result<(), String>
    where
        F: FnOnce(String) -> Result<(), String> + Send + 'static,
    {
        self.core
            .connect_google_contacts(account_id, open_url)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Connects the calendars of a Microsoft 365 account (its own sign-in).
    pub async fn connect_exchange_calendar(&self, account_id: i64) -> Result<(), String> {
        self.core
            .connect_exchange_calendar(account_id)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn connect_caldav(
        &self,
        account_id: i64,
        url: String,
        username: String,
        password: String,
    ) -> Result<(), String> {
        self.core
            .connect_calendar(ConnectCalendarArgs {
                account_id,
                kind: "generic".into(),
                url: Some(url),
                username: Some(username),
                password: Some(password),
            })
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub async fn set_account_calendar_enabled(
        &self,
        account_id: i64,
        enabled: bool,
    ) -> Result<(), String> {
        self.core
            .set_account_calendar_enabled(account_id, enabled)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_calendar_enabled(
        &self,
        calendar_id: i64,
        enabled: bool,
    ) -> Result<(), String> {
        self.core
            .set_calendar_enabled(calendar_id, enabled)
            .await
            .map_err(|error| error.to_string())
    }

    pub fn cancel_oauth(&self) {
        self.core.cancel_oauth();
    }

    pub async fn set_oauth_apps(
        &self,
        google: Option<(String, String)>,
        microsoft: Option<String>,
        sign_in_proxy: Option<String>,
    ) -> Result<rustmail_core::models::Settings, String> {
        self.core
            .set_oauth_apps_with_proxy(google, microsoft, sign_in_proxy)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn reauth_account<F>(&self, account_id: i64, open_url: F) -> Result<Account, String>
    where
        F: FnOnce(String) -> Result<(), String> + Send + 'static,
    {
        self.core
            .reauth_account(account_id, open_url)
            .await
            .map_err(|error| error.to_string())
    }

    /// Whether the account reads and posts newsgroups.
    async fn is_news_account(&self, account_id: i64) -> bool {
        self.core
            .list_account_configs()
            .await
            .map(|configs| {
                configs.iter().any(|config| {
                    config.id == account_id
                        && config.mail_protocol == rustmail_core::models::MailProtocol::News
                })
            })
            .unwrap_or(false)
    }

    pub async fn save_new_draft(
        &self,
        message: ComposeMessage<'_>,
        importance: rustmail_core::mime::MailImportance,
        security: Option<rustmail_core::compose_security::MessageSecurity>,
    ) -> Result<i64, String> {
        let news = self.is_news_account(message.account_id).await;
        let draft_id = self
            .core
            .save_draft_with_security(compose_args_for(message, false, news)?, security)
            .await
            .map_err(|error| error.to_string())?;
        self.core
            .set_draft_importance(draft_id, importance)
            .await
            .map_err(|error| error.to_string())?;
        Ok(draft_id)
    }

    /// The importance saved with a draft (normal when the lookup fails).
    pub async fn draft_importance(&self, draft_id: i64) -> rustmail_core::mime::MailImportance {
        self.core.draft_importance(draft_id).await.unwrap_or_default()
    }

    /// Save the draft and queue it. `send_at` (Unix ms) holds the message
    /// until then; `None` holds it for the undo-send window.
    pub async fn send_new_message_at(
        &self,
        message: ComposeMessage<'_>,
        send_at: Option<i64>,
        importance: rustmail_core::mime::MailImportance,
        security: Option<rustmail_core::compose_security::MessageSecurity>,
    ) -> Result<QueueSendResult, String> {
        let news = self.is_news_account(message.account_id).await;
        let draft_id = self
            .core
            .save_draft_with_security(compose_args_for(message, true, news)?, security)
            .await
            .map_err(|error| error.to_string())?;
        let queued = self
            .core
            .queue_send_with_importance(QueueSendArgs { draft_id, send_at }, importance)
            .await
            .map_err(|error| error.to_string())?;
        // The queue holds the message for the undo-send window (a setting; 0
        // sends at once) and fires it when it comes due.
        Ok(queued)
    }

    pub async fn wait_for_send(&self, action_id: i64) -> Result<(), String> {
        self.core
            .wait_for_send(action_id)
            .await
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
fn compose_args(
    message: ComposeMessage<'_>,
    require_recipient: bool,
) -> Result<SaveDraftArgs, String> {
    compose_args_for(message, require_recipient, false)
}

/// `news`: the account is a news account, so a bare group name in the To
/// field (`comp.lang.rust`) means the group, written `comp.lang.rust@news`.
fn compose_args_for(
    message: ComposeMessage<'_>,
    require_recipient: bool,
    news: bool,
) -> Result<SaveDraftArgs, String> {
    let recipients = parse_recipients_for(message.to, news)?;
    if require_recipient && recipients.is_empty() {
        return Err("enter at least one recipient".to_owned());
    }
    let body_text = message.body.to_owned();
    // No HTML means the writer chose plain text: send the text alone, never
    // HTML made up from it.
    let body_html = message.body_html.map(str::to_owned);
    Ok(SaveDraftArgs {
        draft_id: message.draft_id,
        account_id: message.account_id,
        from: message.sender_email.map(|email| Address {
            name: None,
            email: email.to_owned(),
        }),
        to: recipients,
        cc: parse_recipients(message.cc)?,
        bcc: parse_recipients(message.bcc)?,
        subject: message.subject.trim().to_owned(),
        body_text,
        body_html,
        mode: message.mode.to_owned(),
        in_reply_to_message_id: message.in_reply_to_message_id,
        attachments: message.attachments.to_vec(),
    })
}

pub(crate) fn parse_recipients(value: &str) -> Result<Vec<Address>, String> {
    parse_recipients_for(value, false)
}

/// With `news`, a bare newsgroup name (letters, digits and `+-_.`, no `@`) is
/// taken as that group: `comp.lang.rust` becomes `comp.lang.rust@news`.
fn parse_recipients_for(value: &str, news: bool) -> Result<Vec<Address>, String> {
    value
        .split([',', ';'])
        .map(str::trim)
        .filter(|recipient| !recipient.is_empty())
        .map(|recipient| {
            if news
                && !recipient.contains('@')
                && recipient.contains('.')
                && rustmail_core::nntp::client::valid_group_name(recipient)
            {
                Ok(Address {
                    name: None,
                    email: format!("{recipient}@news"),
                })
            } else {
                parse_address(recipient)
            }
        })
        .collect()
}

fn parse_address(value: &str) -> Result<Address, String> {
    let (name, email) = value
        .rsplit_once('<')
        .and_then(|(name, email)| email.strip_suffix('>').map(|email| (Some(name), email)))
        .unwrap_or((None, value));
    let email = email.trim();
    if !email.contains('@') {
        return Err(format!("invalid recipient: {value}"));
    }
    Ok(Address {
        name: name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        email: email.to_owned(),
    })
}

const fn standard_mailbox_view(mailbox: StandardMailbox) -> View {
    match mailbox {
        StandardMailbox::Inbox => View::Inbox,
        StandardMailbox::Starred => View::Starred,
        StandardMailbox::Sent => View::Sent,
        StandardMailbox::Archive => View::Done,
        StandardMailbox::Spam => View::Spam,
        StandardMailbox::Trash => View::Trash,
        StandardMailbox::Drafts => View::Drafts,
    }
}

/// Provider folder role backing a standard mailbox. Starred is a flag, not a
/// folder.
const fn standard_mailbox_role(mailbox: StandardMailbox) -> Option<&'static str> {
    match mailbox {
        StandardMailbox::Inbox => Some("inbox"),
        StandardMailbox::Starred => None,
        StandardMailbox::Sent => Some("sent"),
        StandardMailbox::Archive => Some("archive"),
        StandardMailbox::Spam => Some("spam"),
        StandardMailbox::Trash => Some("trash"),
        StandardMailbox::Drafts => Some("drafts"),
    }
}

fn is_standard_folder(folder: &FolderInfo) -> bool {
    matches!(
        folder.role.as_deref(),
        Some("inbox" | "sent" | "archive" | "spam" | "trash" | "drafts")
    )
}

#[derive(Clone, Copy)]
struct FolderTreeRoot<'a> {
    folder: &'a FolderInfo,
    depth: usize,
    parent_folder_id: i64,
    standard_mailbox: Option<StandardMailbox>,
}

fn append_folder_tree<'a>(
    entries: &mut Vec<MailboxEntry>,
    root: FolderTreeRoot<'a>,
    account_label: &str,
    children: &std::collections::HashMap<i64, Vec<&'a FolderInfo>>,
    visited: &mut std::collections::HashSet<i64>,
) {
    let mut pending = vec![root];
    while let Some(FolderTreeRoot {
        folder,
        depth,
        parent_folder_id,
        standard_mailbox,
    }) = pending.pop()
    {
        if !visited.insert(folder.id) {
            continue;
        }
        let descendants = children.get(&folder.id);
        let has_children = descendants.is_some_and(|descendants| {
            descendants
                .iter()
                .any(|descendant| !visited.contains(&descendant.id))
        });
        let is_standard = standard_mailbox.is_some();
        let label = standard_mailbox
            .map(|mailbox| mailbox.label().to_owned())
            .unwrap_or_else(|| folder_label(folder));
        entries.push(MailboxEntry {
            account_id: folder.account_id,
            folder_id: folder.id,
            parent_folder_id,
            depth,
            has_children,
            is_standard,
            is_selectable: folder.selectable,
            can_create_children: folder.can_create_children,
            can_rename: folder.can_rename,
            can_delete: folder.can_delete,
            label,
            scope: Some(standard_mailbox.map_or(Scope::Folder(folder.id), |mailbox| {
                Scope::Account {
                    account_id: folder.account_id,
                    mailbox,
                }
            })),
            context: account_label.to_owned(),
            detail: String::new(),
            avatar: String::new(),
            is_account: false,
            count: String::new(),
        });

        if let Some(descendants) = descendants {
            for descendant in descendants.iter().rev() {
                if !visited.contains(&descendant.id) {
                    pending.push(FolderTreeRoot {
                        folder: descendant,
                        depth: depth + 1,
                        parent_folder_id: folder.id,
                        standard_mailbox: None,
                    });
                }
            }
        }
    }
}

fn mailbox_entries(accounts: &[Account], folders: &[FolderInfo]) -> Vec<MailboxEntry> {
    let mut entries = Vec::new();
    for account in accounts {
        let account_label = account_label(account);
        entries.push(MailboxEntry {
            account_id: account.id,
            folder_id: -1,
            parent_folder_id: -1,
            depth: 0,
            has_children: false,
            is_standard: false,
            is_selectable: false,
            can_create_children: account.can_create_top_level_mailbox,
            can_rename: false,
            can_delete: false,
            label: account_label.clone(),
            scope: None,
            context: account_label.clone(),
            detail: account.email.clone(),
            avatar: avatar_initials(&account_label),
            is_account: true,
            count: String::new(),
        });

        let account_folders = folders
            .iter()
            .filter(|folder| folder.account_id == account.id)
            .collect::<Vec<_>>();
        let role_folders = StandardMailbox::ALL
            .into_iter()
            .filter_map(|mailbox| {
                let role = standard_mailbox_role(mailbox)?;
                account_folders
                    .iter()
                    .copied()
                    .find(|folder| folder.role.as_deref() == Some(role))
                    .map(|folder| (mailbox, folder))
            })
            .collect::<std::collections::HashMap<_, _>>();
        let role_folder_ids = role_folders
            .values()
            .map(|folder| folder.id)
            .collect::<std::collections::HashSet<_>>();
        let mut tree_folders = account_folders
            .into_iter()
            .filter(|folder| {
                role_folder_ids.contains(&folder.id)
                    || (account.provider != Provider::Gmail && !is_standard_folder(folder))
            })
            .collect::<Vec<_>>();
        tree_folders.sort_by_key(|folder| (folder.display_name.to_lowercase(), folder.id));

        // Fresh discovery provides explicit local parent ids. Path inference
        // preserves an upgraded database's existing hierarchy until its first
        // authoritative provider discovery populates those new ids.
        let ids_by_name = tree_folders
            .iter()
            .map(|folder| (folder.imap_name.as_str(), folder.id))
            .collect::<std::collections::HashMap<_, _>>();
        let folder_ids = tree_folders
            .iter()
            .map(|folder| folder.id)
            .collect::<std::collections::HashSet<_>>();
        let parent_ids = tree_folders
            .iter()
            .map(|folder| {
                let path_parent_id = folder
                    .is_jmap
                    .then_some(" / ")
                    .or(folder.delimiter.as_deref())
                    .filter(|delimiter| !delimiter.is_empty())
                    .and_then(|delimiter| folder.imap_name.rsplit_once(delimiter))
                    .and_then(|(parent, _)| ids_by_name.get(parent).copied());
                let parent_id = folder
                    .parent_id
                    .filter(|parent| *parent != folder.id && folder_ids.contains(parent))
                    .or(path_parent_id)
                    .unwrap_or(-1);
                // Special-use mailboxes remain pinned roots, matching the
                // standard ordering used by major desktop mail clients.
                (
                    folder.id,
                    if role_folder_ids.contains(&folder.id) {
                        -1
                    } else {
                        parent_id
                    },
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        let mut children = std::collections::HashMap::<i64, Vec<&FolderInfo>>::new();
        for folder in &tree_folders {
            let parent_id = parent_ids.get(&folder.id).copied().unwrap_or(-1);
            if parent_id >= 0 {
                children.entry(parent_id).or_default().push(folder);
            }
        }
        for descendants in children.values_mut() {
            descendants.sort_by_key(|folder| (folder.display_name.to_lowercase(), folder.id));
        }

        let mut visited = std::collections::HashSet::new();
        for mailbox in StandardMailbox::ALL {
            if let Some(folder) = role_folders.get(&mailbox).copied() {
                append_folder_tree(
                    &mut entries,
                    FolderTreeRoot {
                        folder,
                        depth: 0,
                        parent_folder_id: -1,
                        standard_mailbox: Some(mailbox),
                    },
                    &account_label,
                    &children,
                    &mut visited,
                );
                continue;
            }
            entries.push(MailboxEntry {
                account_id: account.id,
                folder_id: -1,
                parent_folder_id: -1,
                depth: 0,
                has_children: false,
                is_standard: true,
                is_selectable: true,
                can_create_children: false,
                can_rename: false,
                can_delete: false,
                label: mailbox.label().to_owned(),
                scope: Some(Scope::Account {
                    account_id: account.id,
                    mailbox,
                }),
                context: account_label.clone(),
                detail: String::new(),
                avatar: String::new(),
                is_account: false,
                count: String::new(),
            });
        }

        let roots = tree_folders
            .iter()
            .copied()
            .filter(|folder| {
                !role_folder_ids.contains(&folder.id)
                    && parent_ids.get(&folder.id).copied().unwrap_or(-1) < 0
            })
            .collect::<Vec<_>>();
        for root in roots {
            append_folder_tree(
                &mut entries,
                FolderTreeRoot {
                    folder: root,
                    depth: 0,
                    parent_folder_id: -1,
                    standard_mailbox: None,
                },
                &account_label,
                &children,
                &mut visited,
            );
        }

        // Broken or cyclic provider data must not make a mailbox disappear.
        // Promote one unvisited node at a time to a safe root; the visited set
        // then bounds traversal and prevents duplicates.
        for folder in tree_folders {
            if !visited.contains(&folder.id) {
                append_folder_tree(
                    &mut entries,
                    FolderTreeRoot {
                        folder,
                        depth: 0,
                        parent_folder_id: -1,
                        standard_mailbox: None,
                    },
                    &account_label,
                    &children,
                    &mut visited,
                );
            }
        }
    }
    entries
}

fn mailbox_entries_with_counts(
    accounts: &[Account],
    folders: &[FolderInfo],
    badges: &[MailboxBadgeCounts],
) -> Vec<MailboxEntry> {
    let mut entries = mailbox_entries(accounts, folders);
    for entry in &mut entries {
        // Badges belong to the standard mailboxes, not to custom folders that
        // merely share a name with one.
        let Some(Scope::Account { mailbox, .. }) = entry.scope else {
            continue;
        };
        let Some(counts) = badges
            .iter()
            .find(|counts| counts.account_id == entry.account_id)
        else {
            continue;
        };
        entry.count = mailbox_badge(mailbox, counts);
    }
    entries
}

/// The unified shortcuts, then the task folders (`task_counts` is in
/// `TaskFolder::ALL` order). The sidebar shows the task folders in every
/// layout.
fn unified_mailbox_entries(
    badges: &[MailboxBadgeCounts],
    task_counts: [usize; 2],
) -> Vec<MailboxEntry> {
    let total = MailboxBadgeCounts {
        account_id: 0,
        inbox: badges.iter().map(|counts| counts.inbox).sum(),
        starred: badges.iter().map(|counts| counts.starred).sum(),
        drafts: badges.iter().map(|counts| counts.drafts).sum(),
    };
    // The unified inbox has a dedicated sidebar row.
    let mailboxes = StandardMailbox::ALL
        .into_iter()
        .filter(|mailbox| *mailbox != StandardMailbox::Inbox);
    let mut entries = Vec::with_capacity(StandardMailbox::ALL.len() - 1);
    for mailbox in mailboxes {
        entries.push(MailboxEntry {
            account_id: 0,
            folder_id: -1,
            parent_folder_id: -1,
            depth: 0,
            has_children: false,
            is_standard: true,
            is_selectable: true,
            can_create_children: false,
            can_rename: false,
            can_delete: false,
            label: mailbox.label().to_owned(),
            scope: Some(Scope::Unified(mailbox)),
            context: "Unified".to_owned(),
            detail: String::new(),
            avatar: String::new(),
            is_account: false,
            count: mailbox_badge(mailbox, &total),
        });
    }
    for (folder, count) in TaskFolder::ALL.into_iter().zip(task_counts) {
        entries.push(MailboxEntry {
            account_id: 0,
            folder_id: -1,
            parent_folder_id: -1,
            depth: 0,
            has_children: false,
            is_standard: true,
            is_selectable: true,
            can_create_children: false,
            can_rename: false,
            can_delete: false,
            label: folder.label().to_owned(),
            scope: Some(Scope::Tasks(folder)),
            context: "Tasks".to_owned(),
            detail: String::new(),
            avatar: String::new(),
            is_account: false,
            count: if count > 0 {
                count.to_string()
            } else {
                String::new()
            },
        });
    }
    entries
}

fn mailbox_badge(mailbox: StandardMailbox, counts: &MailboxBadgeCounts) -> String {
    let count = match mailbox {
        StandardMailbox::Inbox => counts.inbox,
        StandardMailbox::Starred => counts.starred,
        StandardMailbox::Drafts => counts.drafts,
        StandardMailbox::Sent
        | StandardMailbox::Archive
        | StandardMailbox::Spam
        | StandardMailbox::Trash => return String::new(),
    };
    if count > 0 {
        count.to_string()
    } else {
        String::new()
    }
}

struct ScopeResolution {
    account_id: Option<i64>,
    folder_id: Option<i64>,
    split_id: Option<i64>,
    label_id: Option<i64>,
    view: View,
    title: String,
}

fn resolve_scope(scope: Scope, folders: &[FolderInfo], labels: &[Label]) -> ScopeResolution {
    let unfiltered = |view, title: &str| ScopeResolution {
        account_id: None,
        folder_id: None,
        split_id: None,
        label_id: None,
        view,
        title: title.to_owned(),
    };
    match scope {
        Scope::Unified(mailbox) => unfiltered(standard_mailbox_view(mailbox), mailbox.label()),
        Scope::Important => ScopeResolution {
            split_id: Some(-1),
            ..unfiltered(View::Inbox, "Important")
        },
        Scope::Other => ScopeResolution {
            split_id: Some(-2),
            ..unfiltered(View::Inbox, "Other")
        },
        Scope::Tasks(folder) => unfiltered(
            match folder {
                TaskFolder::WithTasks => View::WithTasks,
                TaskFolder::WaitingOnReply => View::WaitingOnReply,
            },
            folder.label(),
        ),
        Scope::Label { id, .. } => match labels.iter().find(|label| label.id == id) {
            Some(label) => ScopeResolution {
                account_id: label.owner_account_id,
                label_id: Some(id),
                ..unfiltered(
                    if label.is_auto {
                        View::Inbox
                    } else {
                        View::All
                    },
                    &label.name,
                )
            },
            None => resolve_scope(Scope::UNIFIED_INBOX, folders, labels),
        },
        Scope::Folder(id) => match folders.iter().find(|folder| folder.id == id) {
            Some(folder) => ScopeResolution {
                account_id: Some(folder.account_id),
                folder_id: Some(folder.id),
                ..unfiltered(view_for_folder(folder), &folder_label(folder))
            },
            None => resolve_scope(Scope::UNIFIED_INBOX, folders, labels),
        },
        Scope::Account {
            account_id,
            mailbox,
        } => ScopeResolution {
            account_id: Some(account_id),
            ..unfiltered(standard_mailbox_view(mailbox), mailbox.label())
        },
    }
}

/// A warm-start scope is presentation data and can outlive an account,
/// folder or label. Accept only scopes represented by the current local
/// database; otherwise fall back to the visible inbox before querying its
/// first page.
fn validated_startup_scope(
    preferred: Scope,
    accounts: &[Account],
    folders: &[FolderInfo],
    labels: &[Label],
) -> Scope {
    let scope = match preferred {
        Scope::Unified(_) | Scope::Important | Scope::Other | Scope::Tasks(_) => Some(preferred),
        // A label can move between sections, e.g. when it becomes automatic.
        Scope::Label { id, .. } => labels
            .iter()
            .find(|label| label.id == id)
            .map(|label| Scope::Label {
                kind: LabelKind::of(label.is_auto, label.owner_account_id),
                id,
            }),
        Scope::Folder(_) => mailbox_entries(accounts, folders)
            .iter()
            .any(|mailbox| mailbox.scope == Some(preferred))
            .then_some(preferred),
        Scope::Account { account_id, .. } => accounts
            .iter()
            .any(|account| account.id == account_id)
            .then_some(preferred),
    };
    scope.unwrap_or(Scope::UNIFIED_INBOX).visible_for(accounts)
}

fn summary_to_message(
    thread: ThreadSummary,
    accounts: &[Account],
    folder: &str,
) -> Option<MailMessage> {
    let id = i32::try_from(thread.id).ok()?;
    // A conversation can be visible in Inbox and Sent at the same time. Keep
    // the row identified by the people on the other side of the exchange so a
    // newly sent reply does not make an Inbox row look like mail from oneself.
    let mut display_participants = thread
        .participants
        .iter()
        .filter(|person| {
            !thread
                .account_addresses
                .iter()
                .any(|own| own.eq_ignore_ascii_case(&person.email))
        })
        .collect::<Vec<_>>();
    if display_participants.is_empty() {
        display_participants.extend(thread.participants.iter());
    }
    let participant = display_participants.first().copied();
    let address = participant
        .map(|person| person.email.clone())
        .unwrap_or_default();
    fn display_name(person: &Address) -> &str {
        person
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&person.email)
    }
    let sender = match display_participants.as_slice() {
        [] => address.clone(),
        [only] => display_name(only).to_owned(),
        [first, second] => format!("{}, {}", display_name(first), display_name(second)),
        [first, second, rest @ ..] => format!(
            "{}, {} +{}",
            display_name(first),
            display_name(second),
            rest.len()
        ),
    };
    let account = accounts
        .iter()
        .find(|account| account.id == thread.account_id)
        .map(account_label)
        .unwrap_or_else(|| thread.account_email.clone());
    let domain = domain_from_address(&address).unwrap_or_default();

    let initials = initials(&sender);
    Some(MailMessage {
        id,
        message_id: 0,
        thread_id: Some(thread.id),
        account_id: thread.account_id,
        account,
        folder: folder.to_owned(),
        sender,
        address,
        domain,
        initials,
        subject: display_thread_subject(&thread.subject),
        preview: thread.snippet,
        time: relative_time(thread.last_message_at),
        date_ms: thread.last_message_at,
        to: String::new(),
        label: if thread.unread_count > 0 {
            "UNREAD".to_owned()
        } else {
            "MAIL".to_owned()
        },
        unread: thread.unread_count > 0,
        starred: thread.is_starred,
        has_attachments: thread.has_attachments,
        message_count: thread.message_count.max(1),
        attachments: Vec::new(),
        has_replied: thread.has_replied,
        is_important: thread.is_important,
        server_missing: thread.server_missing,
        receipt_to: String::new(),
        receipts_back: String::new(),
            invitation: None,
        is_outgoing: false,
        labels: thread.labels,
        html: None,
        text: None,
        body_pending: true,
        sender_verification: String::new(),
        recipients: Vec::new(),
    })
}

/// A message as a list row (the list without conversations). The row's `id`
/// and `message_id` are the message id and `thread_id` is its conversation.
fn message_summary_to_message(
    message: MessageSummary,
    accounts: &[Account],
    folder: &str,
) -> Option<MailMessage> {
    let id = i32::try_from(message.id).ok()?;
    let own = |address: &str| {
        message
            .account_addresses
            .iter()
            .any(|own| own.eq_ignore_ascii_case(address))
    };
    // A message the person sent shows who it went to, as a conversation row
    // does for the people on the other side.
    let people: Vec<&Address> = if message.is_outgoing || own(&message.from.email) {
        message.to.iter().collect()
    } else {
        vec![&message.from]
    };
    let shown = people.first().copied().unwrap_or(&message.from);
    let name = |person: &Address| {
        person
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&person.email)
            .to_owned()
    };
    let address = shown.email.clone();
    let sender = match people.as_slice() {
        [] => address.clone(),
        [only] => name(only),
        [first, rest @ ..] => format!("{} +{}", name(first), rest.len()),
    };
    let account = accounts
        .iter()
        .find(|account| account.id == message.account_id)
        .map(account_label)
        .unwrap_or_else(|| message.account_email.clone());
    let domain = domain_from_address(&address).unwrap_or_default();
    let initials = initials(&sender);
    let unread = !message.is_read;
    Some(MailMessage {
        id,
        message_id: message.id,
        thread_id: Some(message.thread_id),
        account_id: message.account_id,
        account,
        folder: folder.to_owned(),
        sender,
        address,
        domain,
        initials,
        subject: display_thread_subject(&message.subject),
        preview: message.snippet,
        time: relative_time(message.date),
        date_ms: message.date,
        to: String::new(),
        label: if unread { "UNREAD" } else { "MAIL" }.to_owned(),
        unread,
        starred: message.is_starred,
        has_attachments: message.has_attachments,
        message_count: 1,
        attachments: Vec::new(),
        has_replied: message.has_replied,
        is_important: message.is_important,
        server_missing: message.server_missing,
        receipt_to: String::new(),
        receipts_back: String::new(),
            invitation: None,
        is_outgoing: message.is_outgoing,
        labels: message.labels,
        html: None,
        text: None,
        body_pending: true,
        sender_verification: String::new(),
        recipients: Vec::new(),
    })
}

/// Keep the newest message's display casing and local prefixes while removing
/// transport reply prefixes that belong to individual messages, not the
/// conversation title.
fn display_thread_subject(subject: &str) -> String {
    let mut remaining = subject.trim();
    let mut leading_tags = String::new();
    while let Some(tag_end) = remaining
        .strip_prefix('[')
        .and_then(|rest| rest.find(']').map(|index| index + 1))
    {
        let (tag, rest) = remaining.split_at(tag_end + 1);
        if !leading_tags.is_empty() {
            leading_tags.push(' ');
        }
        leading_tags.push_str(tag.trim());
        remaining = rest.trim_start();
    }
    while let Some(colon) = remaining.find(':') {
        let prefix = remaining[..colon].trim();
        let token = prefix
            .split_once('[')
            .map_or(prefix, |(token, _)| token)
            .trim();
        if !matches!(
            token.to_ascii_lowercase().as_str(),
            "re" | "fw" | "fwd" | "aw" | "sv"
        ) {
            break;
        }
        remaining = remaining[colon + 1..].trim_start();
    }
    match (leading_tags.is_empty(), remaining.is_empty()) {
        (true, _) => remaining.to_owned(),
        (false, true) => leading_tags,
        (false, false) => format!("{leading_tags} {remaining}"),
    }
}

fn detail_to_message(row: &MailMessage, message: &MessageDetail, body_loaded: bool) -> MailMessage {
    let sender = message
        .from
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| message.from.email.clone());
    let html = body_loaded.then(|| {
        readable_message_html(
            message.html_body.as_deref(),
            message.text_body.as_deref(),
            &message.snippet,
        )
    });

    let initials = initials(&sender);
    MailMessage {
        id: row.id,
        message_id: message.id,
        thread_id: row.thread_id,
        account_id: row.account_id,
        account: row.account.clone(),
        folder: row.folder.clone(),
        sender,
        address: message.from.email.clone(),
        domain: domain_from_address(&message.from.email).unwrap_or_default(),
        initials,
        subject: message.subject.clone(),
        preview: message.snippet.clone(),
        time: relative_time(message.date),
        date_ms: message.date,
        to: recipient_summary(message),
        recipients: recipient_lists(message),
        label: if message.is_draft {
            "DRAFT".to_owned()
        } else if message.is_outgoing {
            "SENT".to_owned()
        } else if message.is_read {
            "MAIL".to_owned()
        } else {
            "UNREAD".to_owned()
        },
        unread: !message.is_read,
        starred: row.starred,
        has_attachments: !message.attachments.is_empty(),
        message_count: row.message_count,
        attachments: if body_loaded {
            message.attachments.clone()
        } else {
            Vec::new()
        },
        has_replied: row.has_replied,
        is_important: message.importance == 1,
        server_missing: message.server_missing,
        receipt_to: message.receipt_to.clone().unwrap_or_default(),
        receipts_back: message.returned_receipts.join(", "),
        invitation: None,
        is_outgoing: message.is_outgoing,
        labels: row.labels.clone(),
        html,
        text: if body_loaded {
            message.text_body.clone()
        } else {
            None
        },
        body_pending: message.body_state != "cached",
        sender_verification: message.sender_verification.as_str().to_owned(),
    }
}

fn detail_to_conversation_message(
    row: &MailMessage,
    message: &MessageDetail,
    body_loaded: bool,
) -> Option<MailMessage> {
    let mut projected = detail_to_message(row, message, body_loaded);
    projected.id = i32::try_from(message.id).ok()?;
    projected.thread_id = Some(message.thread_id);
    projected.account_id = message.account_id;
    projected.message_count = 1;
    projected.is_outgoing = message.is_outgoing;
    Some(projected)
}

fn readable_message_html(html: Option<&str>, text: Option<&str>, snippet: &str) -> String {
    html.filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            text.filter(|value| !value.trim().is_empty())
                .map(text_to_html)
        })
        // A newly opened message can have an allocated, but still empty,
        // body row while its MIME sections are in flight. Never turn that
        // transient state into a completely white reading pane.
        .unwrap_or_else(|| text_to_html(&display_preview(snippet)))
}

fn account_label(account: &Account) -> String {
    account
        .display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| account.email.clone())
}

fn avatar_initials(label: &str) -> String {
    let mut words = label
        .split_whitespace()
        .filter_map(|word| word.chars().next());
    let Some(first) = words.next() else {
        return "?".to_owned();
    };
    let second = words.next();
    second.map_or_else(
        || first.to_uppercase().collect(),
        |second| format!("{}{}", first.to_uppercase(), second.to_uppercase()),
    )
}

fn folder_label(folder: &FolderInfo) -> String {
    match folder.role.as_deref() {
        Some("inbox") => "Inbox".to_owned(),
        Some("sent") => "Sent".to_owned(),
        Some("archive") => "Archive".to_owned(),
        Some("drafts") => "Drafts".to_owned(),
        Some("trash") => "Trash".to_owned(),
        Some("spam") => "Spam".to_owned(),
        _ => folder
            .is_jmap
            .then_some(" / ")
            .or(folder.delimiter.as_deref())
            .filter(|delimiter| !delimiter.is_empty())
            .and_then(|delimiter| folder.display_name.rsplit_once(delimiter))
            .map(|(_, leaf)| leaf.trim().to_owned())
            .unwrap_or_else(|| folder.display_name.clone()),
    }
}

fn view_for_folder(folder: &FolderInfo) -> View {
    match folder.role.as_deref() {
        Some("inbox") => View::Inbox,
        Some("sent") => View::Sent,
        Some("drafts") => View::Drafts,
        Some("archive") => View::Done,
        Some("trash") => View::Trash,
        Some("spam") => View::Spam,
        _ => View::All,
    }
}

fn initials(name: &str) -> String {
    let mut letters = name
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if letters.is_empty() {
        letters.push('?');
    }
    letters
}

/// Exact local date and time for the detail views ("Nov 9, 2026, 14:32").
pub(crate) fn detail_time(timestamp_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
        .filter(|_| timestamp_ms > 0)
        .map(|date| crate::date_style::detail(&date.with_timezone(&Local)))
        .unwrap_or_else(|| relative_time(timestamp_ms))
}

fn relative_time(timestamp_ms: i64) -> String {
    relative_time_at(timestamp_ms, Local::now())
}

fn relative_time_at(timestamp_ms: i64, now: DateTime<Local>) -> String {
    let Some(date) = DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
        .map(|timestamp| timestamp.with_timezone(&Local))
    else {
        return "Unknown date".to_owned();
    };
    let days = now
        .date_naive()
        .signed_duration_since(date.date_naive())
        .num_days()
        .max(0);
    match days {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        _ if date.year() == now.year() => date.format("%b %-d").to_string(),
        _ => date.format("%b %-d, %Y").to_string(),
    }
}

/// Longest address turned into a link.
const MAX_LINK_BYTES: usize = 2_000;

/// Where the web address that starts `text` ends, or `None` when `text` does
/// not start one. `http://`, `https://` and `www.` start one; the address
/// ends at white space, a control character or `<`, `>` or `"`, without the
/// punctuation that closes a sentence or a bracket the address did not open.
fn web_address_len(text: &str) -> Option<usize> {
    let lower = |len: usize| {
        text.get(..len)
            .map(str::to_ascii_lowercase)
            .unwrap_or_default()
    };
    let head = if lower(8) == "https://" {
        8
    } else if lower(7) == "http://" {
        7
    } else if lower(4) == "www." {
        4
    } else {
        return None;
    };
    let mut end = text
        .char_indices()
        .find(|&(_, c)| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"'))
        .map_or(text.len(), |(i, _)| i)
        .min(MAX_LINK_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    loop {
        let candidate = &text[..end];
        let Some(last) = candidate.chars().next_back() else {
            break;
        };
        let opens = |open: char| candidate.matches(open).count();
        let closes = |close: char| candidate.matches(close).count();
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => true,
            ')' => closes(')') > opens('('),
            ']' => closes(']') > opens('['),
            '}' => closes('}') > opens('{'),
            _ => false,
        };
        if !drop {
            break;
        }
        end -= last.len_utf8();
    }
    // Something real has to follow the scheme or `www.`.
    text[head..end]
        .chars()
        .any(char::is_alphanumeric)
        .then_some(end)
}

/// Escape `text` for HTML, turning web addresses into links. Only `http` and
/// `https` links are made (`www.` ones are `https`), so a `javascript:` or
/// `file:` address in a message stays plain text.
fn append_text_with_links(html: &mut String, text: &str) {
    let mut previous: Option<char> = None;
    let mut plain_from = 0;
    let mut offset = 0;
    while offset < text.len() {
        let rest = &text[offset..];
        let Some(c) = rest.chars().next() else { break };
        let boundary = previous.is_none_or(|p| !p.is_alphanumeric());
        if boundary
            && matches!(c, 'h' | 'H' | 'w' | 'W')
            && let Some(len) = web_address_len(rest)
        {
            crate::email_document::append_escaped(html, &text[plain_from..offset]);
            let address = &rest[..len];
            html.push_str("<a href=\"");
            if address.len() >= 4 && address[..4].eq_ignore_ascii_case("www.") {
                html.push_str("https://");
            }
            crate::email_document::append_escaped(html, address);
            html.push_str("\">");
            crate::email_document::append_escaped(html, address);
            html.push_str("</a>");
            offset += len;
            plain_from = offset;
            previous = address.chars().next_back();
            continue;
        }
        previous = Some(c);
        offset += c.len_utf8();
    }
    crate::email_document::append_escaped(html, &text[plain_from..]);
}

fn text_to_html(text: &str) -> String {
    const PREFIX: &str = "<html><body style=\"font-family:'JetBrains Mono NL',monospace;padding:32px;line-height:1.6;color:#303348\"><pre style=\"margin:0;font:inherit;white-space:pre-wrap;overflow-wrap:anywhere\">";
    const SUFFIX: &str = "</pre></body></html>";
    let mut html = String::with_capacity(PREFIX.len() + text.len() + SUFFIX.len());
    html.push_str(PREFIX);
    append_text_with_links(&mut html, text);
    html.push_str(SUFFIX);
    html
}

/// Fixture rows with one stable id per fixture account, in first-seen order.
#[cfg(test)]
pub fn fixture_messages() -> Vec<MailMessage> {
    let mut accounts = Vec::new();
    fixtures()
        .into_iter()
        .map(|fixture| {
            let mut message = MailMessage::from_fixture(fixture);
            let index = accounts
                .iter()
                .position(|account| *account == message.account)
                .unwrap_or_else(|| {
                    accounts.push(message.account.clone());
                    accounts.len() - 1
                });
            message.account_id = index as i64 + 1;
            message
        })
        .collect()
}

#[cfg(test)]
pub fn fixtures() -> Vec<EmailFixture> {
    #[derive(serde::Deserialize)]
    struct DemoData {
        emails: Vec<EmailFixture>,
        selected_to: String,
    }
    let mut data: DemoData =
        serde_json::from_str(include_str!("../resources/screenshots/demo-data.json"))
            .expect("valid shared screenshot fixture");
    for email in &mut data.emails {
        email.to.clone_from(&data.selected_to);
        // Renderer tests need an HTML document; screenshots render the shared
        // demo-email.html instead. Build test HTML from the same rows.
        email.html = format!(
            "<h1>{}</h1><p>{}</p><p><a href=\"https://{}\">Open message</a> · <a href=\"https://rustmail.org\">Rustmail</a></p>",
            email.subject,
            email.preview,
            domain_from_address(&email.address).unwrap_or_default()
        );
    }
    data.emails
}

#[cfg(test)]
mod tests {
    use super::{
        ComposeMessage, MAX_LINK_BYTES, append_text_with_links, compose_args, display_thread_subject, mailbox_entries,
        readable_message_html, relative_time_at, resolve_scope,
        summary_to_message, validated_startup_scope,
    };
    use crate::mail_scope::{LabelKind, Scope, StandardMailbox};
    use chrono::{Local, TimeZone};
    use rustmail_core::models::{
        Account, Address, AuthKind, FolderInfo, Label, MailProtocol, Provider, ThreadSummary, View,
    };

    fn test_account() -> Account {
        Account {
            id: 1,
            email: "person@example.com".into(),
            display_name: Some("Person".into()),
            avatar_url: None,
            provider: Provider::Imap,
            auth_kind: AuthKind::Password,
            mail_protocol: MailProtocol::Imap,
            sync_state: "idle".into(),
            sync_error: None,
            can_create_top_level_mailbox: true,
        }
    }

    #[test]
    fn single_account_scopes_preserve_every_standard_view() {
        for provider in [Provider::Imap, Provider::Gmail, Provider::Microsoft] {
            let mut account = test_account();
            account.provider = provider;
            account.display_name = Some("Work / Personal".into());
            let accounts = [account];
            let entries = mailbox_entries(&accounts, &[]);
            for mailbox in StandardMailbox::ALL {
                let unified = Scope::Unified(mailbox);
                let scope = unified.visible_for(&accounts);
                assert!(entries.iter().any(|entry| entry.scope == Some(scope)));
                assert_eq!(
                    validated_startup_scope(unified, &accounts, &[], &[]),
                    scope
                );
                let before = resolve_scope(unified, &[], &[]);
                let after = resolve_scope(scope, &[], &[]);
                assert_eq!(after.view, before.view);
                assert_eq!(after.account_id, Some(1));
                assert_eq!(after.folder_id, None);
                assert_eq!(after.title, mailbox.label());
            }
            let removed = Scope::Account {
                account_id: 2,
                mailbox: StandardMailbox::Sent,
            };
            assert_eq!(
                validated_startup_scope(removed, &accounts, &[], &[]),
                Scope::Account {
                    account_id: 1,
                    mailbox: StandardMailbox::Inbox
                }
            );
        }
    }

    #[test]
    fn startup_keeps_known_navigation_and_drops_stale_targets() {
        let mut second = test_account();
        second.id = 2;
        let accounts = [test_account(), second];
        let folders = [FolderInfo {
            id: 42,
            account_id: 2,
            parent_id: None,
            display_name: "Receipts".into(),
            is_jmap: false,
            imap_name: "Receipts".into(),
            delimiter: Some("/".into()),
            role: None,
            selectable: true,
            can_create_children: true,
            can_rename: true,
            can_delete: true,
        }];
        let kept = [
            Scope::Unified(StandardMailbox::Drafts),
            Scope::Important,
            Scope::Other,
            Scope::Folder(42),
            Scope::Account {
                account_id: 2,
                mailbox: StandardMailbox::Spam,
            },
        ];
        for scope in kept {
            assert_eq!(
                validated_startup_scope(scope, &accounts, &folders, &[]),
                scope
            );
        }
        let stale = [
            Scope::Folder(43),
            Scope::Account {
                account_id: 3,
                mailbox: StandardMailbox::Inbox,
            },
            Scope::Label {
                kind: LabelKind::Global,
                id: 9,
            },
        ];
        for scope in stale {
            assert_eq!(
                validated_startup_scope(scope, &accounts, &folders, &[]),
                Scope::UNIFIED_INBOX
            );
        }
    }

    #[test]
    fn empty_in_flight_body_falls_back_to_the_message_snippet() {
        let html = readable_message_html(Some("  \n"), Some(""), "Instagram message preview");

        assert!(html.contains("Instagram message preview"));
        assert!(!html.trim().is_empty());
    }

    #[test]
    fn rich_body_wins_when_it_is_available() {
        let html = readable_message_html(
            Some("<main><strong>Rich message</strong></main>"),
            Some("plain message"),
            "preview",
        );

        assert_eq!(html, "<main><strong>Rich message</strong></main>");
    }

    #[test]
    fn plain_text_body_preserves_reply_lines_and_quote_depth() {
        let text = "Hi Tomas,\n\n> Earlier reply\n>> Older reply";
        let html = readable_message_html(None, Some(text), "preview");
        let prepared = crate::renderer::prepare_email_html(&html).unwrap();

        assert!(html.contains("white-space:pre-wrap"));
        assert!(html.contains("&gt; Earlier reply\n&gt;&gt; Older reply"));
        assert_eq!(prepared.plain_text, text);
    }

    #[test]
    fn old_mail_uses_a_calendar_date_instead_of_elapsed_days() {
        let now = Local.with_ymd_and_hms(2026, 8, 23, 12, 0, 0).unwrap();
        let old = Local.with_ymd_and_hms(2021, 6, 15, 9, 0, 0).unwrap();

        assert_eq!(
            relative_time_at(old.timestamp_millis(), now),
            "Jun 15, 2021"
        );
    }

    #[test]
    fn recent_mail_keeps_friendly_labels() {
        let now = Local.with_ymd_and_hms(2026, 8, 23, 12, 0, 0).unwrap();
        let today = Local.with_ymd_and_hms(2026, 8, 23, 8, 0, 0).unwrap();
        let yesterday = Local.with_ymd_and_hms(2026, 8, 22, 23, 0, 0).unwrap();

        assert_eq!(relative_time_at(today.timestamp_millis(), now), "Today");
        assert_eq!(
            relative_time_at(yesterday.timestamp_millis(), now),
            "Yesterday"
        );
    }

    #[test]
    fn thread_summary_projects_participants_and_message_count() {
        let row = summary_to_message(
            ThreadSummary {
                id: 22,
                account_id: 1,
                account_email: "person@example.com".into(),
                account_addresses: vec!["PERSON@EXAMPLE.COM".into()],
                subject: "Re: Launch review".into(),
                snippet: "Tuesday works for everyone.".into(),
                participants: vec![
                    Address {
                        name: Some("Me".into()),
                        email: "person@example.com".into(),
                    },
                    Address {
                        name: Some("Maya".into()),
                        email: "maya@example.com".into(),
                    },
                    Address {
                        name: Some("Alex".into()),
                        email: "alex@example.com".into(),
                    },
                    Address {
                        name: None,
                        email: "lee@example.com".into(),
                    },
                ],
                last_message_at: 0,
                message_count: 4,
                unread_count: 1,
                is_starred: false,
                has_attachments: false,
                has_replied: true,
                is_important: false,
                snoozed_until: None,
                labels: Vec::new(),
                server_missing: false,
            },
            &[test_account()],
            "Inbox",
        )
        .unwrap();

        assert_eq!(row.sender, "Maya, Alex +1");
        assert_eq!(row.address, "maya@example.com");
        assert_eq!(row.subject, "Launch review");
        assert_eq!(row.message_count, 4);
        assert_eq!(row.id, 22);
    }

    #[test]
    fn conversation_subject_drops_reply_prefixes_and_keeps_local_tags() {
        assert_eq!(display_thread_subject("Re: Re[2]: Launch"), "Launch");
        assert_eq!(
            display_thread_subject("[INVOICE] Re: Payment"),
            "[INVOICE] Payment"
        );
        assert_eq!(
            display_thread_subject("Re: [team] Standup"),
            "[team] Standup"
        );
    }

    fn linked(text: &str) -> String {
        let mut html = String::new();
        append_text_with_links(&mut html, text);
        html
    }

    #[test]
    fn plain_text_addresses_become_links_without_the_punctuation_around_them() {
        assert_eq!(
            linked("See https://example.com/a?b=1&c=2, then (http://x.test/y)."),
            "See <a href=\"https://example.com/a?b=1&amp;c=2\">https://example.com/a?b=1&amp;c=2</a>, then (<a href=\"http://x.test/y\">http://x.test/y</a>)."
        );
        assert_eq!(
            linked("go to www.example.org!"),
            "go to <a href=\"https://www.example.org\">www.example.org</a>!"
        );
        // A bracket the address opened stays with it.
        assert_eq!(
            linked("https://en.wikipedia.org/wiki/Rust_(language)."),
            "<a href=\"https://en.wikipedia.org/wiki/Rust_(language)\">https://en.wikipedia.org/wiki/Rust_(language)</a>."
        );
    }

    #[test]
    fn only_web_addresses_at_a_word_start_are_linked_and_text_stays_escaped() {
        for text in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ftp://example.com",
            "https://",
            "https:// ",
            "awww.example.com",
            "xhttps://example.com",
            "a < b && c > \"d\"",
        ] {
            let html = linked(text);
            assert!(!html.contains("<a "), "{text}: {html}");
        }
        assert_eq!(
            linked("a < b && c > \"d\""),
            "a &lt; b &amp;&amp; c &gt; &quot;d&quot;"
        );
        // A quote or angle bracket ends the address; it cannot leave the attribute.
        let html = linked("https://x.test/\"onmouseover=\"alert(1)");
        assert_eq!(
            html,
            "<a href=\"https://x.test/\">https://x.test/</a>&quot;onmouseover=&quot;alert(1)"
        );
        let html = linked("<https://x.test/a>");
        assert_eq!(
            html,
            "&lt;<a href=\"https://x.test/a\">https://x.test/a</a>&gt;"
        );
    }

    #[test]
    fn long_and_non_ascii_addresses_are_cut_on_a_character_boundary() {
        let long = format!("https://x.test/{}", "é".repeat(MAX_LINK_BYTES));
        let html = linked(&long);
        assert!(html.starts_with("<a href=\"https://x.test/"));
        let text = html
            .split_once("\">")
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map(|(text, _)| text)
            .unwrap();
        assert!(text.len() <= MAX_LINK_BYTES, "{}", text.len());
        assert!(text.len() >= MAX_LINK_BYTES - 1);
        // The rest of the long address is still shown, as plain text.
        assert!(html.ends_with('é'));
        let text = linked("Ünï https://x.test/ä ok");
        assert_eq!(
            text,
            "Ünï <a href=\"https://x.test/ä\">https://x.test/ä</a> ok"
        );
    }

    #[test]
    fn a_plain_text_message_is_not_given_html() {
        let typed = "Hello,\n    indented\nline one\nline two\n\n> quoted\n> more\n-- \nSig";
        let draft = compose_args(
            ComposeMessage {
                draft_id: None,
                account_id: 7,
                sender_email: None,
                to: "maya@example.com",
                cc: "",
                bcc: "",
                subject: "s",
                body: typed,
                body_html: None,
                attachments: &[],
                mode: "reply",
                in_reply_to_message_id: None,
            },
            true,
        )
        .unwrap();

        assert_eq!(draft.body_html, None);
        assert_eq!(draft.body_text, typed);
    }

    #[test]
    fn incomplete_drafts_do_not_require_a_recipient() {
        let message = || ComposeMessage {
            draft_id: None,
            account_id: 7,
            sender_email: None,
            to: "",
            cc: "",
            bcc: "",
            subject: "",
            body: "notes",
            body_html: None,
            attachments: &[],
            mode: "new",
            in_reply_to_message_id: None,
        };
        let draft = compose_args(message(), false).unwrap();

        assert!(draft.to.is_empty());
        assert_eq!(draft.account_id, 7);
        assert_eq!(draft.body_text, "notes");
        assert!(compose_args(message(), true).is_err());
    }

    #[test]
    fn a_bare_group_name_is_a_recipient_only_for_a_news_account() {
        use crate::mail::parse_recipients_for;
        let groups = parse_recipients_for("comp.lang.rust, Me <me@example.org>", true).unwrap();
        assert_eq!(groups[0].email, "comp.lang.rust@news");
        assert_eq!(groups[1].email, "me@example.org");
        // Without a dot it is not taken for a group, and mail accounts keep
        // refusing anything that is not an address.
        assert!(parse_recipients_for("comp", true).is_err());
        assert!(parse_recipients_for("comp.lang.rust", false).is_err());
        assert!(parse_recipients_for("bad name.x", true).is_err());
    }

    #[test]
    fn compose_uses_selected_account_and_direct_rich_html() {
        let draft = compose_args(
            ComposeMessage {
                draft_id: Some(17),
                account_id: 42,
                sender_email: Some("work@example.com"),
                to: "maya@example.com",
                cc: "",
                bcc: "",
                subject: "Update",
                body: "Hello Maya",
                body_html: Some("<div>Hello <strong>Maya</strong></div>"),
                attachments: &[],
                mode: "reply",
                in_reply_to_message_id: Some(99),
            },
            true,
        )
        .unwrap();

        assert_eq!(draft.account_id, 42);
        assert_eq!(draft.draft_id, Some(17));
        assert_eq!(draft.body_text, "Hello Maya");
        assert_eq!(draft.mode, "reply");
        assert_eq!(draft.in_reply_to_message_id, Some(99));
        assert_eq!(
            draft.body_html.as_deref(),
            Some("<div>Hello <strong>Maya</strong></div>")
        );
    }

    #[test]
    fn mailbox_entries_preserve_unicode_hierarchy_and_stable_ids() {
        let folders = vec![
            FolderInfo {
                id: 10,
                account_id: 1,
                parent_id: None,
                display_name: "☺ Projects".into(),
                is_jmap: false,
                imap_name: "&Jjo- Projects".into(),
                delimiter: Some("/".into()),
                role: None,
                selectable: true,
                can_create_children: true,
                can_rename: true,
                can_delete: true,
            },
            FolderInfo {
                id: 11,
                account_id: 1,
                parent_id: Some(10),
                display_name: "☺ Projects/2026".into(),
                is_jmap: false,
                imap_name: "&Jjo- Projects/2026".into(),
                delimiter: Some("/".into()),
                role: None,
                selectable: true,
                can_create_children: true,
                can_rename: true,
                can_delete: true,
            },
            FolderInfo {
                id: 12,
                account_id: 1,
                parent_id: None,
                display_name: "Archive copy/2026".into(),
                is_jmap: false,
                imap_name: "Archive copy/2026".into(),
                delimiter: Some("/".into()),
                role: None,
                selectable: true,
                can_create_children: true,
                can_rename: true,
                can_delete: true,
            },
            FolderInfo {
                id: 13,
                account_id: 1,
                parent_id: None,
                display_name: "Inbox".into(),
                is_jmap: false,
                imap_name: "Inbox".into(),
                delimiter: Some("/".into()),
                role: None,
                selectable: true,
                can_create_children: true,
                can_rename: true,
                can_delete: true,
            },
        ];

        let entries = mailbox_entries(&[test_account()], &folders);
        let parent = entries.iter().find(|entry| entry.folder_id == 10).unwrap();
        let child = entries.iter().find(|entry| entry.folder_id == 11).unwrap();
        let duplicate_leaf = entries.iter().find(|entry| entry.folder_id == 12).unwrap();
        let custom_inbox = entries.iter().find(|entry| entry.folder_id == 13).unwrap();
        assert_eq!(parent.label, "☺ Projects");
        assert!(parent.has_children);
        assert_eq!(child.label, "2026");
        assert_eq!(child.parent_folder_id, parent.folder_id);
        assert_eq!(child.depth, 1);
        assert_eq!(child.scope, Some(Scope::Folder(11)));
        assert_eq!(duplicate_leaf.scope, Some(Scope::Folder(12)));
        assert_eq!(custom_inbox.scope, Some(Scope::Folder(13)));
        assert!(custom_inbox.count.is_empty());
    }

    #[test]
    fn gmail_user_labels_are_not_duplicated_as_account_folders() {
        let mut account = test_account();
        account.provider = Provider::Gmail;
        let folders = vec![FolderInfo {
            id: 10,
            account_id: account.id,
            parent_id: None,
            display_name: "Travel".into(),
            is_jmap: false,
            imap_name: "Travel".into(),
            delimiter: Some("/".into()),
            role: None,
            selectable: true,
            can_create_children: true,
            can_rename: true,
            can_delete: true,
        }];

        let entries = mailbox_entries(&[account], &folders);

        assert!(entries.iter().all(|entry| entry.folder_id != 10));
        assert_eq!(
            entries.iter().filter(|entry| !entry.is_account).count(),
            StandardMailbox::ALL.len()
        );
    }

    #[test]
    fn standard_archive_is_the_parent_of_its_complete_folder_tree() {
        let folder = |id, parent_id, name: &str, role: Option<String>, selectable| FolderInfo {
            id,
            account_id: 1,
            parent_id,
            display_name: name.into(),
            is_jmap: false,
            imap_name: name.into(),
            delimiter: Some("/".into()),
            role: role.clone(),
            selectable,
            can_create_children: true,
            can_rename: role.is_none(),
            can_delete: role.is_none(),
        };
        let folders = vec![
            folder(10, None, "Archive", Some("archive".into()), true),
            folder(11, Some(10), "Archive/2025", None, false),
            folder(12, Some(11), "Archive/2025/GitHub", None, true),
            folder(13, Some(10), "Archive/2026", None, false),
            folder(14, Some(13), "Archive/2026/GitHub", None, true),
        ];

        let entries = mailbox_entries(&[test_account()], &folders);
        let projected = entries
            .iter()
            .filter(|entry| !entry.is_account)
            .map(|entry| {
                (
                    entry.folder_id,
                    entry.parent_folder_id,
                    entry.depth,
                    entry.label.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            projected,
            vec![
                (-1, -1, 0, "Inbox"),
                (-1, -1, 0, "Starred"),
                (-1, -1, 0, "Sent"),
                (10, -1, 0, "Archive"),
                (11, 10, 1, "2025"),
                (12, 11, 2, "GitHub"),
                (13, 10, 1, "2026"),
                (14, 13, 2, "GitHub"),
                (-1, -1, 0, "Spam"),
                (-1, -1, 0, "Trash"),
                (-1, -1, 0, "Drafts"),
            ]
        );

        let archive = entries.iter().find(|entry| entry.folder_id == 10).unwrap();
        let year = entries.iter().find(|entry| entry.folder_id == 11).unwrap();
        assert!(archive.is_standard);
        assert!(archive.has_children);
        assert!(archive.can_create_children);
        assert!(!archive.can_rename);
        assert!(!archive.can_delete);
        assert!(!year.is_selectable);
        assert!(year.has_children);
        assert!(year.can_create_children);
    }

    #[test]
    fn category_and_label_scopes_keep_their_core_filters() {
        let labels = vec![
            Label {
                id: 31,
                name: "Projects".into(),
                color: "#16a765".into(),
                keyword: "Projects".into(),
                position: 0,
                owner_account_id: None,
                is_auto: false,
            },
            Label {
                id: 32,
                name: "Newsletters".into(),
                color: "#a479e2".into(),
                keyword: "newsletters".into(),
                position: 1,
                owner_account_id: None,
                is_auto: true,
            },
        ];

        let label = |kind, id| Scope::Label { kind, id };
        let important = resolve_scope(Scope::Important, &[], &labels);
        assert_eq!(important.view, View::Inbox);
        assert_eq!(important.split_id, Some(-1));

        let manual = resolve_scope(label(LabelKind::Global, 31), &[], &labels);
        assert_eq!(manual.view, View::All);
        assert_eq!(manual.label_id, Some(31));
        assert_eq!(manual.account_id, None);
        assert_eq!(manual.title, "Projects");

        let automatic = resolve_scope(label(LabelKind::Category, 32), &[], &labels);
        assert_eq!(automatic.view, View::Inbox);
        assert_eq!(automatic.label_id, Some(32));
        assert_eq!(automatic.title, "Newsletters");
        // Saved selections follow a label into its current sidebar section.
        assert_eq!(
            validated_startup_scope(label(LabelKind::Global, 32), &[], &[], &labels),
            label(LabelKind::Category, 32)
        );
        assert_eq!(
            validated_startup_scope(label(LabelKind::Category, 31), &[], &[], &labels),
            label(LabelKind::Global, 31)
        );
        assert_eq!(
            validated_startup_scope(label(LabelKind::Global, 999), &[], &[], &labels),
            Scope::UNIFIED_INBOX
        );

        let account_label = Label {
            id: 33,
            name: "Travel".into(),
            color: "#2563eb".into(),
            keyword: "Travel".into(),
            position: 0,
            owner_account_id: Some(7),
            is_auto: false,
        };
        let account_scope = resolve_scope(
            label(LabelKind::Account, 33),
            &[],
            std::slice::from_ref(&account_label),
        );
        assert_eq!(account_scope.account_id, Some(7));
        assert_eq!(account_scope.label_id, Some(33));
        assert_eq!(
            validated_startup_scope(label(LabelKind::Global, 33), &[], &[], &[account_label]),
            label(LabelKind::Account, 33)
        );
    }
}

#[cfg(test)]
mod search_pagination_adapter_tests {
    use super::*;
    use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;

    /// How long the whole page load of a search takes on a few thousand
    /// messages with real-sized bodies. Run with
    /// `RUSTMAIL_TEST_SEARCH_SPEED=1 cargo test -p rustmail --lib search_page_speed -- --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    async fn search_page_speed() {
        if std::env::var("RUSTMAIL_TEST_SEARCH_SPEED").as_deref() != Ok("1") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = CoreMailSource::start(
            Paths::for_tests(dir.path()),
            Arc::new(DevelopmentFileCredentialStore::new(
                dir.path().join("credentials.json"),
            )),
            Arc::new(rustmail_core::oauth::redirect::LoopbackRedirectBroker::default()),
        )
        .await
        .unwrap();
        let words = [
            "meeting", "invoice", "deploy", "quarterly", "support", "review", "budget",
            "asapclient", "ticket", "customer", "release", "update", "please", "thanks",
        ];
        source
            .core
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "INSERT INTO accounts (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                     VALUES (1,'fixture@example.test','imap','password','fixture','imap.example.test',993,'smtp.example.test',465,0)",
                    [],
                )?;
                for (id, name, role) in [(1, "INBOX", "inbox"), (2, "Sent", "sent"), (3, "Archive", "archive")] {
                    tx.execute(
                        &format!("INSERT INTO folders (id,account_id,imap_name,role) VALUES ({id},1,'{name}','{role}')"),
                        [],
                    )?;
                }
                for id in 1..=5000_i64 {
                    let at = 1_700_000_000_000i64 + id * 60_000;
                    tx.execute(
                        &format!("INSERT INTO threads (id,account_id,subject_norm,last_message_at,message_count) VALUES ({id},1,'subject {id}',{at},1)"),
                        [],
                    )?;
                    let mut body = String::new();
                    let mut state = id as u64 * 2654435761;
                    for _ in 0..1_200 {
                        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        body.push_str(words[(state >> 33) as usize % words.len()]);
                        body.push(' ');
                    }
                    let folder = 1 + (id % 3);
                    tx.execute(
                        &format!("INSERT INTO messages (id,account_id,thread_id,folder_id,uid,message_id,subject,from_addr,date,is_read,body_state) VALUES ({id},1,{id},{folder},{id},'<{id}@x>','Subject {id}','sender@example.test',{at},0,'cached')"),
                        [],
                    )?;
                    tx.execute(
                        &format!("INSERT INTO message_bodies (message_id, text_body) VALUES ({id},'{body}')"),
                        [],
                    )?;
                    rustmail_core::db::repo::search::index_message(&tx, id)?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        for query in ["support", "asapclient", "", "support"] {
            let t0 = std::time::Instant::now();
            let page = source
                .load_page(Scope::UNIFIED_INBOX, query, None, 25, false)
                .await
                .unwrap();
            eprintln!(
                "load_page {query:?}: {} rows in {:?}",
                page.messages.len(),
                t0.elapsed()
            );
        }
        let t0 = std::time::Instant::now();
        let _ = source.load_mail_metadata(Scope::UNIFIED_INBOX).await;
        eprintln!("load_mail_metadata: {:?}", t0.elapsed());
    }

    #[tokio::test]
    async fn search_and_inbox_pages_keep_their_own_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let source = CoreMailSource::start(
            Paths::for_tests(dir.path()),
            Arc::new(DevelopmentFileCredentialStore::new(
                dir.path().join("credentials.json"),
            )),
            Arc::new(rustmail_core::oauth::redirect::LoopbackRedirectBroker::default()),
        )
        .await
        .unwrap();
        source
            .core
            .db
            .write(|conn| {
                conn.execute(
                    "INSERT INTO accounts (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                     VALUES (1,'fixture@example.test','imap','password','fixture','imap.example.test',993,'smtp.example.test',465,0)",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO folders (id,account_id,imap_name,role) VALUES (1,1,'INBOX','inbox')",
                    [],
                )?;
                for id in 1..=27_i64 {
                    conn.execute(
                        "INSERT INTO threads (id,account_id,subject_norm,last_message_at,message_count)
                         VALUES (?1,1,'needle paging',?1,1)",
                        [id],
                    )?;
                    conn.execute(
                        "INSERT INTO messages (id,account_id,thread_id,folder_id,uid,subject,from_addr,date,is_read,body_state)
                         VALUES (?1,1,?1,1,?1,'Needle paging','sender@example.test',?1,1,'cached')",
                        [id],
                    )?;
                    rustmail_core::db::repo::search::index_message(conn, id)?;
                }
                Ok(())
            })
            .await
            .unwrap();

        for query in ["needle", ""] {
            let first = source
                .load_page(Scope::UNIFIED_INBOX, query, None, 25, false)
                .await
                .unwrap();
            assert_eq!(first.messages.len(), 25);
            let cursor = first.next_cursor.expect("more mail remains");
            assert_eq!(matches!(cursor, MailCursor::Search(_)), !query.is_empty());
            let second = source
                .load_page(Scope::UNIFIED_INBOX, query, Some(cursor), 25, false)
                .await
                .unwrap();
            assert_eq!(second.messages.len(), 2);
            assert!(second.next_cursor.is_none());
            let ids = first
                .messages
                .into_iter()
                .chain(second.messages)
                .map(|message| message.id)
                .collect::<Vec<_>>();
            assert_eq!(ids, (1..=27).rev().collect::<Vec<_>>());
        }
    }
}

#[cfg(test)]
mod message_list_adapter_tests {
    use super::*;
    use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;

    /// Thread 1 holds messages 1 and 2; thread 2 holds message 3. All are
    /// unread, in the inbox, and match the search "needle".
    async fn source() -> (tempfile::TempDir, CoreMailSource) {
        let dir = tempfile::tempdir().unwrap();
        let source = CoreMailSource::start(
            Paths::for_tests(dir.path()),
            Arc::new(DevelopmentFileCredentialStore::new(
                dir.path().join("credentials.json"),
            )),
            Arc::new(rustmail_core::oauth::redirect::LoopbackRedirectBroker::default()),
        )
        .await
        .unwrap();
        source
            .core
            .db
            .write(|conn| {
                conn.execute(
                    "INSERT INTO accounts (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                     VALUES (1,'fixture@example.test','imap','password','fixture','imap.example.test',993,'smtp.example.test',465,0)",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO folders (id,account_id,imap_name,role) VALUES (1,1,'INBOX','inbox')",
                    [],
                )?;
                for (thread, last) in [(1_i64, 20_i64), (2, 30)] {
                    conn.execute(
                        "INSERT INTO threads (id,account_id,subject_norm,last_message_at,message_count,unread_count)
                         VALUES (?1,1,'needle',?2,2,2)",
                        [thread, last],
                    )?;
                }
                for (id, thread, date) in [(1_i64, 1_i64, 10_i64), (2, 1, 20), (3, 2, 30)] {
                    conn.execute(
                        "INSERT INTO messages (id,account_id,thread_id,folder_id,uid,subject,from_addr,to_json,date,is_read,body_state)
                         VALUES (?1,1,?2,1,?1,'Needle','sender@example.test','[]',?3,0,'cached')",
                        [id, thread, date],
                    )?;
                    rustmail_core::db::repo::search::index_message(conn, id)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        (dir, source)
    }

    fn ids(page: &MailPage) -> Vec<i32> {
        page.messages.iter().map(|message| message.id).collect()
    }

    #[tokio::test]
    async fn a_summary_reads_as_points_then_events_then_next_step_and_reply() {
        use rustmail_core::models::{AiThreadSummary, TimelineEntry};
        let summary = AiThreadSummary {
            key_points: vec!["Budget agreed ".into(), "Launch on 5 May".into()],
            timeline: vec![TimelineEntry { actor: "Ana".into(), event: "asked for a date".into() }],
            next_action: Some("Send the contract".into()),
            proposed_reply: Some("  ".into()),
            ..Default::default()
        };
        assert_eq!(
            format_summary(&summary),
            "• Budget agreed\n• Launch on 5 May\n\nAna: asked for a date\n\nNext: Send the contract"
        );
        assert_eq!(format_summary(&AiThreadSummary::default()), "");
    }

    #[tokio::test]
    async fn ai_settings_are_checked_saved_and_the_key_goes_to_the_credential_store() {
        let (_dir, source) = source().await;
        assert!(source.save_ai_settings("ftp://x", "m", "").await.is_err());
        assert!(source.save_ai_settings("https://api.example.test/v1/", "", "").await.is_err());
        assert!(source.save_ai_settings("https://api.example.test/v1/", "two words", "").await.is_err());
        source
            .save_ai_settings("https://api.example.test/v1/", " gpt-x ", "sk-secret")
            .await
            .unwrap();
        let settings = source.core.get_settings().await.unwrap();
        assert_eq!(settings.ai_base_url, "https://api.example.test/v1");
        assert_eq!(
            [&settings.ai_model_instant, &settings.ai_model_cheap, &settings.ai_model_intelligent],
            ["gpt-x", "gpt-x", "gpt-x"]
        );
        assert!(source.core.ai_status().await.unwrap().configured);
        // The key is not in the settings row.
        let stored = serde_json::to_string(&settings).unwrap();
        assert!(!stored.contains("sk-secret"));
    }

    #[tokio::test]
    async fn the_list_has_a_row_per_message_once_conversation_view_is_off() {
        let (_dir, source) = source().await;
        assert_eq!(source.grouping(), MailGrouping::Conversations);
        let conversations = source
            .load_page(Scope::UNIFIED_INBOX, "", None, 25, false)
            .await
            .unwrap();
        assert_eq!(ids(&conversations), [2, 1], "rows are conversations");
        assert!(conversations.messages.iter().all(|row| row.message_id == 0));

        source.set_conversation_view(false).await.unwrap();
        assert_eq!(source.grouping(), MailGrouping::Messages);
        // The choice is saved.
        assert!(!source.core.get_settings().await.unwrap().conversation_view);
        let messages = source
            .load_page(Scope::UNIFIED_INBOX, "", None, 25, false)
            .await
            .unwrap();
        assert_eq!(ids(&messages), [3, 2, 1]);
        let row = &messages.messages[1];
        assert_eq!((row.message_id, row.thread_id), (2, Some(1)));
        assert_eq!(row.target(), Some(MailTarget::Message(2)));
        assert_eq!(conversations.messages[1].target(), Some(MailTarget::Thread(1)));
    }

    #[tokio::test]
    async fn message_pages_and_message_searches_keep_their_own_cursors() {
        let (_dir, source) = source().await;
        source.set_grouping(MailGrouping::Messages);
        for query in ["", "needle"] {
            let first = source
                .load_page(Scope::UNIFIED_INBOX, query, None, 2, false)
                .await
                .unwrap();
            assert_eq!(ids(&first), [3, 2]);
            let cursor = first.next_cursor.expect("one more message");
            assert_eq!(
                matches!(cursor, MailCursor::MessageSearch(_)),
                !query.is_empty()
            );
            let second = source
                .load_page(Scope::UNIFIED_INBOX, query, Some(cursor), 2, false)
                .await
                .unwrap();
            assert_eq!(ids(&second), [1]);
            assert!(second.next_cursor.is_none());
        }
        // A conversation cursor is refused rather than misread.
        let conversation_cursor = MailCursor::Thread(ThreadCursor {
            last_message_at: 1,
            thread_id: 1,
        });
        assert!(
            source
                .load_page(Scope::UNIFIED_INBOX, "", Some(conversation_cursor), 2, false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_action_on_a_message_row_changes_only_that_message() {
        let (_dir, source) = source().await;
        source
            .perform_target_action(MailTarget::Message(1), "mark_read")
            .await
            .unwrap();
        let read = |id: i64| {
            let source = source.clone();
            async move {
                source
                    .core
                    .db
                    .read(move |conn| {
                        Ok(conn.query_row(
                            "SELECT is_read FROM messages WHERE id = ?1",
                            [id],
                            |row| row.get::<_, i64>(0),
                        )?)
                    })
                    .await
                    .unwrap()
            }
        };
        assert_eq!((read(1).await, read(2).await, read(3).await), (1, 0, 0));
        // The same action on the conversation reads every message of it.
        source
            .perform_target_action(MailTarget::Thread(1), "mark_read")
            .await
            .unwrap();
        assert_eq!((read(2).await, read(3).await), (1, 0));
    }

    #[tokio::test]
    async fn opening_a_message_row_shows_that_message_alone() {
        let (_dir, source) = source().await;
        let conversations = source
            .load_page(Scope::UNIFIED_INBOX, "", None, 25, false)
            .await
            .unwrap();
        // A conversation row opens every message of it.
        let thread_row = conversations.messages.iter().find(|row| row.id == 1).unwrap();
        let all = source.load_conversation(thread_row, None).await.unwrap();
        assert_eq!(all.messages.len(), 2);

        source.set_grouping(MailGrouping::Messages);
        let messages = source
            .load_page(Scope::UNIFIED_INBOX, "", None, 25, false)
            .await
            .unwrap();
        let row = messages.messages.iter().find(|row| row.id == 1).unwrap();
        let one = source.load_conversation(row, None).await.unwrap();
        assert_eq!(one.messages.len(), 1);
        assert_eq!(one.messages[0].id, 1);
        // The other message of the conversation is not shown with it, even
        // when the reader asks for it.
        let other = source.load_conversation(row, Some(2)).await.unwrap();
        assert_eq!(other.messages.iter().map(|m| m.id).collect::<Vec<_>>(), [1]);
    }

    #[tokio::test]
    async fn a_message_with_an_invitation_shows_it_and_a_bad_answer_is_refused() {
        use rustmail_core::calendar::parse_ics;
        let (_dir, source) = source().await;
        let ics = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:u1@example.org\r\nSEQUENCE:0\r\nSUMMARY:Planning\r\nLOCATION:Room 4\r\nORGANIZER;CN=Maya:mailto:maya@example.org\r\nDTSTART:20261208T100000Z\r\nDTEND:20261208T110000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let event = parse_ics(ics).remove(0);
        source
            .core
            .calendar_db
            .write(move |conn| rustmail_core::db::repo::calendar::upsert(conn, 1, 2, &event))
            .await
            .unwrap();
        let conversations = source
            .load_page(Scope::UNIFIED_INBOX, "", None, 25, false)
            .await
            .unwrap();
        let row = conversations.messages.iter().find(|row| row.id == 1).unwrap();
        let conversation = source.load_conversation(row, None).await.unwrap();
        let with: Vec<_> = conversation
            .messages
            .iter()
            .filter(|message| message.invitation.is_some())
            .collect();
        assert_eq!(with.len(), 1, "only message 2 carries it");
        let invitation = with[0].invitation.clone().unwrap();
        assert_eq!(with[0].message_id, 2);
        assert_eq!(invitation.title, "Planning");
        assert_eq!(invitation.place, "Room 4");
        assert!(invitation.when.contains("2026"), "{}", invitation.when);
        assert_eq!(invitation.answer, "");
        // A response that is not one of the three is refused.
        assert!(source.answer_invitation(invitation.event_id, "maybe-later").await.is_err());
    }

    #[tokio::test]
    async fn the_sidebar_counts_unread_messages_in_a_message_list() {
        let (_dir, source) = source().await;
        let count = |source: CoreMailSource| async move {
            source
                .load_mail_metadata(Scope::UNIFIED_INBOX)
                .await
                .unwrap()
                .inbox_count
        };
        assert_eq!(count(source.clone()).await, 2, "two conversations");
        source.set_grouping(MailGrouping::Messages);
        assert_eq!(count(source.clone()).await, 3, "three messages");
    }
}

#[cfg(test)]
mod account_removal_snapshot_tests {
    use super::*;
    use rustmail_core::accounts::secrets::{
        CredentialStore, DevelopmentFileCredentialStore, Slot,
    };
    use rustmail_core::error::{CoreError, Result as CoreResult};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailingCredentials {
        inner: DevelopmentFileCredentialStore,
        fail: AtomicBool,
    }
    impl CredentialStore for FailingCredentials {
        fn store(&self, account: i64, slot: Slot, value: &str) -> CoreResult<()> {
            self.inner.store(account, slot, value)
        }
        fn load(&self, account: i64, slot: Slot) -> CoreResult<String> {
            self.inner.load(account, slot)
        }
        fn delete(&self, account: i64, slot: Slot) -> CoreResult<()> {
            self.inner.delete(account, slot)
        }
        fn delete_all(&self, account: i64) -> CoreResult<()> {
            if self.fail.load(Ordering::Relaxed) {
                return Err(CoreError::CredentialStoreUnavailable(
                    "fixture failure".into(),
                ));
            }
            self.inner.delete_all(account)
        }
    }
    async fn seed(source: &CoreMailSource) {
        source.core.db.write(|conn| {
            conn.execute("INSERT INTO accounts (id, email, provider, auth_kind, username, imap_host, imap_port, smtp_host, smtp_port, created_at)
                VALUES (1, 'fixture@example.test', 'imap', 'password', 'fixture', 'imap.example.test', 993, 'smtp.example.test', 465, 0)", [])?;
            Ok(())
        }).await.unwrap();
    }
    #[tokio::test]
    async fn account_removal_failure_preserves_account_and_invalidates_old_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FailingCredentials {
            inner: DevelopmentFileCredentialStore::new(dir.path().join("credentials.json")),
            fail: AtomicBool::new(false),
        });
        let source = CoreMailSource::start(
            Paths::for_tests(dir.path()),
            store.clone(),
            Arc::new(rustmail_core::oauth::redirect::LoopbackRedirectBroker::default()),
        )
        .await
        .unwrap();
        seed(&source).await;
        let before = source.load_account_snapshot().await.unwrap();
        let metadata = source.load_mail_metadata(Scope::UNIFIED_INBOX).await.unwrap();
        let page = source
            .load_page(Scope::UNIFIED_INBOX, "", None, 50, false)
            .await
            .unwrap();
        store.fail.store(true, Ordering::Relaxed);
        let result = source.remove_account(1).await;
        assert!(result.is_err());
        let after = source.load_account_snapshot().await.unwrap();
        assert!(!crate::account_controller::account_was_removed(
            1,
            &result,
            Some(&after)
        ));
        assert_eq!(after.accounts.len(), 1);
        assert_ne!(source.account_revision(), before.revision);
        assert_ne!(source.account_revision(), metadata.account_revision);
        assert_ne!(source.account_revision(), page.account_revision);
        store.fail.store(false, Ordering::Relaxed);
        source.remove_account(1).await.unwrap();
        assert!(source.load_accounts().await.unwrap().is_empty());
        // Account IDs may be reused by SQLite. Revisions must not act as
        // permanent tombstones that hide a newly connected account.
        seed(&source).await;
        let replacement = source.load_account_snapshot().await.unwrap();
        assert_eq!(replacement.accounts.len(), 1);
        assert_eq!(replacement.revision, source.account_revision());
    }
    #[tokio::test]
    async fn account_removal_late_failure_reflects_deleted_account() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(dir.path());
        let source = CoreMailSource::start(
            paths.clone(),
            Arc::new(DevelopmentFileCredentialStore::new(
                dir.path().join("credentials.json"),
            )),
            Arc::new(rustmail_core::oauth::redirect::LoopbackRedirectBroker::default()),
        )
        .await
        .unwrap();
        seed(&source).await;
        let cache = paths.mail_dir(1);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(cache, b"not a directory").unwrap();
        let result = source.remove_account(1).await;
        assert!(result.is_err());
        let after = source.load_account_snapshot().await.unwrap();
        assert!(crate::account_controller::account_was_removed(
            1,
            &result,
            Some(&after)
        ));
        assert!(after.accounts.is_empty());
    }
}

/// Defaults saved together by the Tasks settings card.
pub(crate) struct TaskDefaults {
    pub project: String,
    pub context: String,
    pub status: String,
    pub columns: String,
    pub wip_limit: i64,
    pub calendar: String,
    pub activity_group_minutes: u32,
}

/// What the Qubes OS card saves (Settings > Preferences).
pub(crate) struct QubesChoices {
    pub enabled: bool,
    pub neutral_hello: bool,
    pub link_mode: u8,
    pub link_qube: String,
    pub preview_disposable: bool,
    pub strip_metadata: bool,
    pub clear_clipboard: bool,
    pub clipboard_seconds: u32,
    pub link_rules: String,
    pub sender_rules: String,
    pub vault_qube: String,
    pub tor_mode: bool,
}

#[cfg(test)]
mod quotable_text_tests {
    use super::quotable_text;

    #[test]
    fn html_only_mail_is_quoted_with_its_link_addresses() {
        let html = "<p><a href=\"https://example.org/x\">the plan</a></p>";
        let quoted = quotable_text(Some("the plan"), Some(html)).unwrap();
        assert_eq!(quoted, "the plan <https://example.org/x>");
        // Text that already names its addresses is quoted as written.
        let own = "the plan: https://example.org/x";
        assert_eq!(quotable_text(Some(own), Some(html)).unwrap(), own);
    }
}
