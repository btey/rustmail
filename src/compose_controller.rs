//! Compose view-model projection and recipient/file helpers.

use super::*;
use rustmail_core::sender_identities::{is_own_address, reply_sender};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ComposeIntent {
    pub mode: String,
    pub in_reply_to_message_id: Option<i64>,
    pub draft_id: Option<i64>,
    /// Set when the message is written from a task: once delivered, the sent
    /// mail is linked to the task.
    pub task: Option<TaskSend>,
    /// The original a reply answers, shown under the editor and sent with
    /// the reply in its own formatting. It is not part of the editor's text.
    pub quote: Option<OriginalQuote>,
    /// A quote the writer removed; it can be added back.
    pub removed_quote: Option<OriginalQuote>,
}

/// The original message a reply quotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OriginalQuote {
    /// The quote as plain text: the attribution line and the `> ` lines, which
    /// follow what was typed in the text part of the message (and go into the
    /// editor if the writer chooses to edit the quote as text).
    pub text: String,
    /// "On <date>, <sender> wrote:"; for a forward, the lines that head it
    /// ("---------- Forwarded message ----------", From, Date, Subject, To).
    pub attribution: String,
    /// The original's HTML, already made fit to quote.
    pub html: String,
    /// A forwarded message, not an answered one.
    pub forward: bool,
}

/// The HTML a message goes out with: what was typed, the signature's picture,
/// and for a reply the original, in its own formatting, as a quote.
pub(super) fn html_to_send(
    document: &RichComposeDocument,
    intent: &ComposeIntent,
    signature_picture: &str,
) -> Option<String> {
    // The signature's picture goes right after what was typed (the signature
    // text is the end of it), before any quote. Only a checked, embedded
    // picture is ever written.
    let picture = rustmail_core::signatures::checked_picture_uri(signature_picture)
        .map(|uri| format!("<div><img src=\"{uri}\" alt=\"\"></div>"))
        .unwrap_or_default();
    let mut html = document.body_html().unwrap_or_default();
    html.push_str(&picture);
    if !html.is_empty() {
        html = format!("{}{html}</div>", rich_compose::TYPED_OPEN);
    }
    if let Some(quote) = intent.quote.as_ref().filter(|quote| !quote.html.trim().is_empty()) {
        if quote.forward {
            // A forwarded message is not indented: its heading, then the
            // message as it was.
            html.push_str(FORWARD_OPEN);
            html.push_str("<div>");
            html.push_str(&escape_html(&quote.attribution).replace('\n', "<br>"));
            html.push_str(FORWARD_BODY);
            html.push_str(&quote.html);
            html.push_str("</div></div>");
        } else {
            html.push_str(ATTRIBUTION_OPEN);
            html.push_str(&escape_html(&quote.attribution));
            html.push_str("</div>");
            html.push_str(QUOTE_OPEN);
            html.push_str(&quote.html);
            html.push_str("</blockquote>");
        }
    }
    (!html.is_empty()).then_some(html)
}

/// The plain-text part of a message: what was typed, then the reply's quote.
pub(super) fn text_to_send(typed: &str, intent: &ComposeIntent) -> String {
    match intent.quote.as_ref() {
        Some(quote) if typed.trim().is_empty() => quote.text.trim_start().to_owned(),
        Some(quote) => format!("{}{}", typed.trim_end(), quote.text),
        None => typed.to_owned(),
    }
}

/// The quote's opening tag as `html_to_send` writes it.
const QUOTE_OPEN: &str = "<blockquote type=\"cite\" style=\"margin:0 0 0 0.8ex;padding-left:1ex;border-left:1px solid #ccc\">";

/// The line above a reply's quote, a blank line below what was typed.
const ATTRIBUTION_OPEN: &str = "<div style=\"margin-top:1em\">";

/// The opening of a forwarded message, and where its heading ends.
const FORWARD_OPEN: &str = "<div class=\"forwarded-message\" style=\"margin-top:1em\">";
const FORWARD_BODY: &str = "</div><div style=\"margin-top:0.8em\">";

/// A saved reply or forward taken apart again: what was typed (as HTML) and
/// the original it answers or forwards. `None` unless `html` is exactly what
/// `html_to_send` writes, so a draft is never changed by being opened.
pub(super) fn split_quoted_draft(html: &str, body_text: &str) -> Option<(String, OriginalQuote)> {
    // The first of the two is ours; the other can be inside what is quoted.
    let reply = html.find(QUOTE_OPEN);
    if let Some(open) = html.find(FORWARD_OPEN)
        && reply.is_none_or(|reply| open < reply)
    {
        return split_forward_draft(html, open, body_text);
    }
    let open = reply?;
    let quote_html = html[open + QUOTE_OPEN.len()..].strip_suffix("</blockquote>")?;
    let before = &html[..open];
    // Drafts saved before the blank line have a bare `<div>`.
    let (attribution_div, opening) = [ATTRIBUTION_OPEN, "<div>"]
        .into_iter()
        .filter_map(|opening| Some((before.rfind(opening)?, opening)))
        .max_by_key(|found| found.0)?;
    let attribution = before[attribution_div + opening.len()..].strip_suffix("</div>")?;
    let typed_html = &before[..attribution_div];
    // The attribution as written has no markup of its own.
    if attribution.contains('<') || !attribution.ends_with("wrote:") {
        return None;
    }
    let attribution = attribution
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    Some((
        typed_html.to_owned(),
        OriginalQuote {
            // Filled in by `reply_quote_text`, which knows the typed text.
            text: body_text.to_owned(),
            attribution,
            html: quote_html.to_owned(),
            forward: false,
        },
    ))
}

fn split_forward_draft(html: &str, open: usize, body_text: &str) -> Option<(String, OriginalQuote)> {
    let inner = html[open + FORWARD_OPEN.len()..]
        .strip_suffix("</div></div>")?
        .strip_prefix("<div>")?;
    let (heading, quote_html) = inner.split_once(FORWARD_BODY)?;
    if heading.contains(['<', '>']) && heading.replace("<br>", "").contains(['<', '>']) {
        return None;
    }
    let attribution = heading
        .split("<br>")
        .map(|line| {
            line.replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !attribution.starts_with("---------- Forwarded message") {
        return None;
    }
    Some((
        html[..open].to_owned(),
        OriginalQuote {
            text: body_text.to_owned(),
            attribution,
            html: quote_html.to_owned(),
            forward: true,
        },
    ))
}

/// The quote's plain text inside a saved reply's text part: everything after
/// what was typed, with the blank lines `text_to_send` puts before it.
pub(super) fn reply_quote_text(body_text: &str, typed: &str, attribution: &str) -> Option<String> {
    let rest = if typed.trim().is_empty() {
        format!("\n\n{}", body_text.trim_start())
    } else {
        body_text.strip_prefix(typed.trim_end())?.to_owned()
    };
    rest.contains(attribution.lines().next().unwrap_or(attribution))
        .then_some(rest)
}

/// An original that has no HTML of its own, as HTML for a quote.
fn plain_quote_html(text: &str) -> String {
    format!(
        "<div style=\"white-space:pre-wrap\">{}</div>",
        escape_html(text)
    )
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TaskSend {
    pub task_id: i64,
    pub after: rustmail_core::tasks::AfterSend,
    pub follow_up_days: Option<u32>,
    /// Also book the follow-up on the (local) calendar after delivery.
    pub follow_up_event: bool,
}

impl TaskSend {
    /// The calendar to book the follow-up on once the mail is delivered when
    /// the composer's option asks for one: `calendar` is "local" or
    /// "<account id>:<calendar id>" (anything else means the local calendar).
    pub fn follow_up_event_target(self, calendar: &str) -> Option<(i64, Option<i64>)> {
        if !(self.follow_up_event && self.follow_up_days.is_some()) {
            return None;
        }
        let picked = calendar.split_once(':').and_then(|(account, id)| {
            Some((account.parse::<i64>().ok()?, Some(id.parse::<i64>().ok()?)))
        });
        Some(picked.unwrap_or((0, None)))
    }

    /// Show the composer of a task mail in the right column of the task's own
    /// page (a tab), or in its window when the tab strip is off.
    /// The open checklist steps of the task, when its drawer is the one on
    /// screen, for the composer's "tick off a step once sent" choice.
    pub fn offer_checklist(app: &AppWindow, task_id: i64) {
        let tasks = app.global::<TasksUi>();
        let options = app.global::<TaskComposeUi>();
        let steps: Vec<crate::ActionMenuEntry> = if i64::from(tasks.get_detail().id) == task_id {
            tasks
                .get_checklist()
                .iter()
                .filter(|row| !row.done)
                .map(|row| crate::ActionMenuEntry {
                    id: row.id.to_string().into(),
                    title: row.text,
                    icon: Default::default(),
                    disabled: false,
                    destructive: false,
                })
                .collect()
        } else {
            Vec::new()
        };
        options.set_checklist_menu(ModelRc::new(VecModel::from(steps)));
        options.set_tick_item(-1);
        options.set_tick_name("".into());
    }

    pub fn dock(app: &AppWindow, task_id: i64, title: &str) {
        let tabs = app.global::<TabsUi>();
        let tasks = app.global::<TasksUi>();
        let options = app.global::<TaskComposeUi>();
        if !tabs.get_enabled() {
            options.set_docked(false);
            return;
        }
        let on_page = app.get_active_view() == "tasks"
            && tasks.get_detail_expanded()
            && tasks.get_detail_open()
            && i64::from(tasks.get_detail().id) == task_id;
        options.set_docked_task(task_id as i32);
        // Set first: opening the tab undocks again when no tab can be opened.
        options.set_docked(true);
        if !on_page {
            tabs.invoke_open_task(task_id as i32, title.into());
        }
    }

    /// The follow-up date for a picker position as `YYYY-MM-DD` in local
    /// time, counted from today; empty for "Never".
    pub fn follow_up_date_label(follow_up: i32) -> String {
        Self::from_choices(0, 0, follow_up)
            .follow_up_days
            .map(|days| {
                (chrono::Local::now() + chrono::Duration::days(i64::from(days)))
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .unwrap_or_default()
    }

    /// Build from the composer's picker positions (see `TaskComposeUi`).
    pub fn from_choices(task_id: i64, after: i32, follow_up: i32) -> Self {
        use rustmail_core::tasks::AfterSend;
        Self {
            task_id,
            after: match after {
                1 => AfterSend::Keep,
                2 => AfterSend::Done,
                _ => AfterSend::Waiting,
            },
            follow_up_days: match follow_up {
                1 => Some(2),
                2 => Some(7),
                3 => None,
                _ => Some(4),
            },
            follow_up_event: false,
        }
    }
}

impl Default for ComposeIntent {
    fn default() -> Self {
        Self {
            mode: "new".to_owned(),
            in_reply_to_message_id: None,
            draft_id: None,
            task: None,
            quote: None,
            removed_quote: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreparedMessageCompose {
    pub account_id: i64,
    pub sender_email: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body: String,
    pub intent: ComposeIntent,
}

/// The text the writer highlighted in the message on screen, when that is the
/// message being answered; empty otherwise, so the whole original is quoted.
/// Not `selected_plain_text`, which is the whole text of the selected message.
pub(super) fn highlighted_to_quote(app: &AppWindow, message_id: i64) -> slint::SharedString {
    if i64::from(app.global::<EmailReader>().get_message_id()) == message_id {
        app.get_selected_text()
    } else {
        Default::default()
    }
}

pub(super) fn prepare_message_compose(
    source: &ComposeSource,
    action: &str,
    highlighted_text: &str,
) -> Result<PreparedMessageCompose, String> {
    if !matches!(action, "reply" | "reply_all" | "forward") {
        return Err(format!("unsupported compose action: {action}"));
    }

    let original_body = if highlighted_text.trim().is_empty() {
        source.text_body.as_str()
    } else {
        highlighted_text
    };
    let sender = format_address(&source.from);
    let sent_at = chrono::Local
        .timestamp_millis_opt(source.date)
        .single()
        .map(|date| crate::date_style::quote_date(&date))
        .unwrap_or_else(|| "an earlier time".to_owned());

    if action == "forward" {
        let original_body = original_body.trim_end();
        let recipient_capacity = source
            .to
            .iter()
            .map(|address| {
                address.email.len() + address.name.as_deref().map_or(0, |name| name.len() + 3) + 2
            })
            .sum::<usize>();
        let mut heading = String::with_capacity(
            "---------- Forwarded message ----------\nFrom: \nDate: \nSubject: \nTo: ".len()
                + sender.len()
                + sent_at.len()
                + source.subject.len()
                + recipient_capacity,
        );
        for part in [
            "---------- Forwarded message ----------\nFrom: ",
            &sender,
            "\nDate: ",
            &sent_at,
            "\nSubject: ",
            &source.subject,
            "\nTo: ",
        ] {
            heading.push_str(part);
        }
        append_addresses(&mut heading, &source.to);
        let body = format!("\n\n{heading}\n\n{original_body}");
        // The forwarded message is held under the editor, in its own
        // formatting when the whole message is forwarded and it has any.
        let html = source
            .html_body
            .as_deref()
            .filter(|_| highlighted_text.trim().is_empty())
            .map(rustmail_core::mime::quotable_html)
            .filter(|html| !html.is_empty())
            .unwrap_or_else(|| plain_quote_html(original_body));
        let quote = Some(OriginalQuote {
            text: body.clone(),
            attribution: heading,
            html,
            forward: true,
        });
        // Like a reply, forward from the address the message reached.
        let sender_email = reply_sender(
            &source.sender_identities,
            source.to.iter().chain(source.cc.iter()),
        )
        .unwrap_or_else(|| source.default_sender_email.clone());
        return Ok(PreparedMessageCompose {
            account_id: source.account_id,
            sender_email,
            to: String::new(),
            cc: String::new(),
            subject: prefixed_subject(&source.subject, "Fwd"),
            body,
            intent: ComposeIntent {
                mode: "forward".to_owned(),
                in_reply_to_message_id: None,
                draft_id: None,
                task: None,
                quote,
                removed_quote: None,
            },
        });
    }

    let is_own = |email: &str| is_own_address(&source.sender_identities, email);
    let sender_email = reply_sender(
        &source.sender_identities,
        source
            .to
            .iter()
            .chain(source.cc.iter())
            .chain(std::iter::once(&source.from)),
    )
    .unwrap_or_else(|| source.default_sender_email.clone());
    // The sender's `Reply-To` takes the place of `From`, except on the user's
    // own mail, where it names the user again.
    let answer_to = if source.reply_to.is_empty() || is_own(&source.from.email) {
        std::slice::from_ref(&source.from)
    } else {
        source.reply_to.as_slice()
    };
    let candidates = answer_to
        .iter()
        .filter(|address| !is_own(&address.email))
        .chain(source.to.iter())
        .chain(source.cc.iter().filter(|_| action == "reply_all"));
    let recipients = deduplicated_addresses(candidates, is_own);
    let primary = recipients
        .first()
        .ok_or_else(|| "the selected message has no reply recipient".to_owned())?;
    let cc = if action == "reply_all" {
        join_addresses(recipients[1..].iter().copied())
    } else {
        String::new()
    };
    let text = original_body.trim_end();
    let quoted_len = text
        .lines()
        .map(|line| line.len() + 3)
        .sum::<usize>()
        .saturating_sub(usize::from(!text.is_empty()));
    let mut body = String::with_capacity(
        "\n\nOn ,  wrote:\n".len() + sent_at.len() + sender.len() + quoted_len,
    );
    for part in ["\n\nOn ", &sent_at, ", ", &sender, " wrote:\n"] {
        body.push_str(part);
    }
    let attribution = format!("On {sent_at}, {sender} wrote:");
    for (index, line) in text.lines().enumerate() {
        if index > 0 {
            body.push('\n');
        }
        body.push_str("> ");
        body.push_str(line);
    }

    // The original's own formatting goes along when the whole message is
    // quoted (not a selection of it) and it has any; otherwise its text.
    let html = source
        .html_body
        .as_deref()
        .filter(|_| highlighted_text.trim().is_empty())
        .map(rustmail_core::mime::quotable_html)
        .filter(|html| !html.is_empty())
        .unwrap_or_else(|| plain_quote_html(text));
    let quote = Some(OriginalQuote {
        text: body.clone(),
        attribution,
        html,
        forward: false,
    });
    Ok(PreparedMessageCompose {
        account_id: source.account_id,
        sender_email,
        to: format_address(primary),
        cc,
        subject: prefixed_subject(&source.subject, "Re"),
        body,
        intent: ComposeIntent {
            mode: action.to_owned(),
            in_reply_to_message_id: Some(source.message_id),
            draft_id: None,
            task: None,
            quote,
            removed_quote: None,
        },
    })
}

pub(super) fn compose_addresses(addresses: &[rustmail_core::models::Address]) -> String {
    join_addresses(addresses)
}

fn deduplicated_addresses<'a>(
    addresses: impl IntoIterator<Item = &'a rustmail_core::models::Address>,
    is_own: impl Fn(&str) -> bool,
) -> Vec<&'a rustmail_core::models::Address> {
    let mut seen = HashSet::new();
    addresses
        .into_iter()
        .filter(|address| {
            let email = address.email.trim();
            let email = if email.bytes().any(|byte| byte.is_ascii_uppercase()) {
                std::borrow::Cow::Owned(email.to_ascii_lowercase())
            } else {
                std::borrow::Cow::Borrowed(email)
            };
            !email.is_empty() && !is_own(&email) && seen.insert(email)
        })
        .collect()
}

fn join_addresses<'a>(
    addresses: impl IntoIterator<Item = &'a rustmail_core::models::Address>,
) -> String {
    let mut output = String::new();
    append_addresses(&mut output, addresses);
    output
}

fn append_addresses<'a>(
    output: &mut String,
    addresses: impl IntoIterator<Item = &'a rustmail_core::models::Address>,
) {
    for (index, address) in addresses.into_iter().enumerate() {
        if index > 0 {
            output.push_str(", ");
        }
        append_address(output, address);
    }
}

fn format_address(address: &rustmail_core::models::Address) -> String {
    let mut output = String::new();
    append_address(&mut output, address);
    output
}

fn append_address(output: &mut String, address: &rustmail_core::models::Address) {
    match address
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        Some(name) => {
            let name = if name.contains([',', ';', '<', '>', '\r', '\n']) {
                std::borrow::Cow::Owned(
                    name.chars()
                        .filter(|character| {
                            !matches!(character, ',' | ';' | '<' | '>' | '\r' | '\n')
                        })
                        .collect::<String>(),
                )
            } else {
                std::borrow::Cow::Borrowed(name)
            };
            output.push_str(name.trim());
            output.push_str(" <");
            output.push_str(&address.email);
            output.push('>');
        }
        None => output.push_str(&address.email),
    }
}

fn prefixed_subject(subject: &str, prefix: &str) -> String {
    let subject = subject.trim();
    let already_prefixed = match prefix {
        "Re" => subject
            .get(..3)
            .is_some_and(|value| value.eq_ignore_ascii_case("re:")),
        "Fwd" => {
            subject
                .get(..4)
                .is_some_and(|value| value.eq_ignore_ascii_case("fwd:"))
                || subject
                    .get(..3)
                    .is_some_and(|value| value.eq_ignore_ascii_case("fw:"))
        }
        _ => false,
    };
    if already_prefixed {
        subject.to_owned()
    } else if subject.is_empty() {
        format!("{prefix}:")
    } else {
        format!("{prefix}: {subject}")
    }
}

pub(super) fn perform_selected_action(
    _app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    _runtime: &tokio::runtime::Runtime,
    action: &str,
) -> Result<(), String> {
    let (selected_id, thread_id, core, using_core) = {
        let state = state.borrow();
        let selected = state
            .selected_id
            .and_then(|id| state.messages.iter().find(|message| message.id == id));
        (
            state.selected_id,
            selected.and_then(|message| message.target()),
            state.core.clone(),
            state.using_core,
        )
    };
    if !using_core {
        return Err("mail account is not ready".to_owned());
    }
    let core = core.ok_or_else(|| "mail core is unavailable".to_owned())?;
    let thread_id = thread_id.ok_or_else(|| "no message is selected".to_owned())?;
    mail_work::enqueue(
        state,
        core,
        vec![(
            selected_id.unwrap(),
            thread_id,
            mail_work::Operation::Action(action.to_owned()),
        )],
    )
}

pub(super) fn format_file_size(size: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if size < 1024 {
        format!("{size} B")
    } else if (size as f64) < MB {
        format!("{:.1} KB", size as f64 / KB)
    } else {
        format!("{:.1} MB", size as f64 / MB)
    }
}

/// Add `items` (a path and the host's import copy behind it, if any) to the
/// attachments of the composer. A file is skipped when it is already attached,
/// is not a regular readable file, would take the total over the size limit or
/// the number of attachments over the file limit. Returns (added, skipped).
pub(super) fn admit_compose_files(
    compose_files: &mut Vec<ComposeFile>,
    items: Vec<(PathBuf, Option<Rc<documents::ImportedDocument>>)>,
) -> (usize, usize) {
    let mut total_size = compose_files.iter().map(|file| file.size).sum::<u64>();
    let (mut added, mut skipped) = (0usize, 0usize);
    for (path, import) in items {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if compose_files.iter().any(|file| file.path == path)
            || compose_files.len() >= MAX_COMPOSE_ATTACHMENT_FILES
        {
            skipped += 1;
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&path) else {
            skipped += 1;
            continue;
        };
        if !metadata.is_file()
            || total_size.saturating_add(metadata.len()) > MAX_COMPOSE_ATTACHMENT_BYTES
        {
            skipped += 1;
            continue;
        }
        let Some(filename) = path.file_name().map(|name| name.to_string_lossy().into_owned())
        else {
            skipped += 1;
            continue;
        };
        total_size += metadata.len();
        compose_files.push(ComposeFile {
            path,
            filename,
            size: metadata.len(),
            _import: import,
        });
        added += 1;
    }
    (added, skipped)
}

/// Say what [`admit_compose_files`] did in the composer's notice line.
/// The attachments of a forwarded message to bring along: the ones that are
/// files (not pictures inside the text), as many as a message may carry and
/// as fit its size limit. Their ids, in order.
pub(super) fn attachments_to_forward(
    attachments: &[rustmail_core::models::AttachmentMeta],
) -> Vec<i64> {
    let mut total = 0u64;
    let mut ids = Vec::new();
    for attachment in attachments.iter().filter(|a| !a.is_inline) {
        let size = u64::try_from(attachment.size.unwrap_or(0)).unwrap_or(0);
        if ids.len() >= MAX_COMPOSE_ATTACHMENT_FILES || total.saturating_add(size) > MAX_COMPOSE_ATTACHMENT_BYTES {
            continue;
        }
        total += size;
        ids.push(attachment.id);
    }
    ids
}

/// Attach `data` as a file called `name`, kept only as long as the composer
/// holds it.
pub(super) fn attach_bytes(
    app: &AppWindow,
    files: &std::cell::RefCell<Vec<ComposeFile>>,
    name: &str,
    data: &[u8],
) -> Result<(), String> {
    let folder = tempfile::Builder::new()
        .prefix("rustmail-attach-")
        .tempdir()
        .map_err(|error| error.to_string())?
        .keep();
    let path = folder.join(name);
    std::fs::write(&path, data).map_err(|error| error.to_string())?;
    let import = documents::ImportedDocument::temporary(path.clone(), |path| {
        let _ = std::fs::remove_file(&path);
        if let Some(folder) = path.parent() {
            let _ = std::fs::remove_dir(folder);
        }
    });
    let (added, skipped) =
        admit_compose_files(&mut files.borrow_mut(), vec![(path, Some(Rc::new(import)))]);
    apply_compose_files(app, &files.borrow());
    announce_added_files(app, added, skipped);
    Ok(())
}

pub(super) fn announce_added_files(app: &AppWindow, added: usize, skipped: usize) {
    if skipped == 0 {
        app.set_compose_notice(if added == 1 {
            UiMessage::plain("Added 1 attachment.")
        } else {
            UiMessage::detail("Added {} attachments.", added)
        });
        app.set_compose_notice_is_error(false);
    } else {
        app.set_compose_notice(UiMessage::arguments(
            "Attachments added: {}. Skipped: {} (duplicate, unreadable, or over the 25 MB total limit).",
            added,
            skipped,
        ));
        app.set_compose_notice_is_error(added == 0);
    }
}

pub(super) fn apply_compose_files(app: &AppWindow, files: &[ComposeFile]) {
    let rows = files
        .iter()
        .map(|file| {
            let kind = file
                .path
                .extension()
                .and_then(|extension| extension.to_str())
                .filter(|extension| !extension.is_empty())
                .map(str::to_uppercase)
                .unwrap_or_else(|| "FILE".to_owned());
            ComposeAttachment {
                name: file.filename.clone().into(),
                detail: format!("{kind} · {}", format_file_size(file.size)).into(),
            }
        })
        .collect::<Vec<_>>();
    let total = files.iter().map(|file| file.size).sum::<u64>();
    app.set_compose_attachments(ModelRc::new(VecModel::from(rows)));
    app.set_compose_attachment_summary(
        if files.is_empty() {
            "".to_owned()
        } else {
            format!(
                "{} {} · {}",
                files.len(),
                if files.len() == 1 { "file" } else { "files" },
                format_file_size(total),
            )
        }
        .into(),
    );
}

pub(super) fn apply_rich_compose(
    app: &AppWindow,
    document: &RichComposeDocument,
    selection: ComposeSelection,
    editor: &mut LazyComposeEditor,
) {
    app.set_compose_body(document.text().into());
    apply_rich_compose_state(app, document, selection);
    apply_compose_editor_surface(app, document, selection, editor);
}

pub(super) fn apply_compose_editor_surface(
    app: &AppWindow,
    document: &RichComposeDocument,
    selection: ComposeSelection,
    editor: &mut LazyComposeEditor,
) {
    // The composer's own window is drawn while the main one is hidden.
    if (app.get_render_suspended() && !app.global::<crate::ComposerWindowUi>().get_detached())
        || !app.get_compose_open()
    {
        return;
    }
    crate::spelling::note_document(document.text());
    editor.set_fixed_width(app.global::<crate::ComposeMode>().get_plain());
    let width = app.get_compose_editor_width().max(1.0);
    let viewport_height = app.get_compose_editor_viewport_height().max(1.0);
    let (width, viewport_height) = if width <= 1.0 || viewport_height <= 1.0 {
        (640.0, 360.0)
    } else {
        (width, viewport_height)
    };
    let rendered = editor.render(
        document,
        selection,
        width,
        viewport_height,
        app.get_compose_editor_scroll_y().max(0.0),
        app.window().scale_factor(),
        compose_editor_style(app),
        app.get_compose_editor_preedit_text().as_str(),
    );
    apply_rendered_compose_editor(app, rendered);
}

pub(super) fn apply_rendered_compose_editor(app: &AppWindow, rendered: RenderedComposeEditor) {
    let content_height = rendered.content_height;
    let started = crate::renderer::render_timings_enabled().then(std::time::Instant::now);
    let tiles = rendered
        .tiles
        .into_iter()
        .map(|tile| ComposeEditorTile {
            image: tile.image,
            y: tile.y,
            height: tile.height,
        })
        .collect::<Vec<_>>();
    let tile_count = tiles.len();
    let retained = app.get_compose_editor_tiles();
    let replaced_model = if let Some(model) = retained
        .as_any()
        .downcast_ref::<VecModel<ComposeEditorTile>>()
    {
        crate::reconcile_model_rows_by(model, tiles, |tile| tile.y.to_bits(), PartialEq::eq);
        false
    } else {
        app.set_compose_editor_tiles(ModelRc::new(VecModel::from(tiles)));
        true
    };
    app.set_compose_editor_content_height(rendered.content_height);
    // The original under a reply is placed by the editor's height.
    crate::composer_quote::render(app, content_height);
    app.set_compose_editor_caret_x(rendered.caret_x);
    app.set_compose_editor_caret_y(rendered.caret_y);
    app.set_compose_editor_caret_height(rendered.caret_height);
    if let Some(started) = started {
        eprintln!(
            "compose Slint model update: {:.2}ms tiles={tile_count} replaced_model={replaced_model}",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
}

pub(super) fn compose_editor_style(app: &AppWindow) -> ComposeEditorStyle {
    let selection = app.get_compose_editor_selection_color();
    ComposeEditorStyle {
        font_size: app.get_compose_editor_font_size().max(8.0),
        text: app.get_compose_editor_text_color(),
        link: app.get_compose_editor_link_color(),
        selection: slint::Color::from_argb_u8(
            140,
            selection.red(),
            selection.green(),
            selection.blue(),
        ),
        selected_text: app.get_compose_editor_selected_text_color(),
    }
}

pub(super) fn apply_rich_compose_state(
    app: &AppWindow,
    document: &RichComposeDocument,
    selection: ComposeSelection,
) {
    let active = document.active_marks();
    app.set_compose_selection_start(selection.start);
    app.set_compose_selection_end(selection.end);
    app.set_compose_bold_active(active.bold);
    app.set_compose_italic_active(active.italic);
    app.set_compose_underline_active(active.underline);
    app.set_compose_strike_active(active.strike);
    app.set_compose_code_active(active.code);
    app.set_compose_active_link_url(document.active_link().unwrap_or_default().into());
}

pub(super) fn apply_compose_contacts(
    app: &AppWindow,
    contacts: &[rustmail_core::models::Address],
) {
    let rows = contacts
        .iter()
        .map(|contact| ComposeContact {
            name: contact.name.clone().unwrap_or_default().into(),
            email: contact.email.clone().into(),
            initials: contact_initials(contact).into(),
        })
        .collect::<Vec<_>>();
    app.set_compose_contact_suggestions(ModelRc::new(VecModel::from(rows)));
}

pub(super) fn apply_email_templates(
    app: &AppWindow,
    templates: &[rustmail_core::models::Snippet],
) {
    let rows = templates
        .iter()
        .filter_map(|template| {
            Some(EmailTemplateRow {
                id: i32::try_from(template.id).ok()?,
                name: template.name.clone().into(),
                shortcut: template.shortcut.clone().unwrap_or_default().into(),
                subject: template.subject.clone().unwrap_or_default().into(),
                body_text: template.body_text.clone().into(),
            })
        })
        .collect::<Vec<_>>();
    app.set_compose_templates(ModelRc::new(VecModel::from(rows)));
}

pub(super) fn contact_initials(contact: &rustmail_core::models::Address) -> String {
    let source = contact
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&contact.email);
    let mut initials = source
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>();
    if initials.is_empty() {
        initials.push('@');
    }
    initials.to_uppercase()
}

pub(super) fn compose_recipient_query(recipients: &str) -> String {
    let token_start = recipients.rfind([',', ';']).map_or(0, |index| index + 1);
    recipients[token_start..].trim().to_owned()
}

pub(super) fn complete_compose_recipient(
    recipients: &str,
    contact: &rustmail_core::models::Address,
) -> String {
    if recipients
        .to_lowercase()
        .contains(&contact.email.to_lowercase())
    {
        return recipients.to_owned();
    }
    let token_start = recipients.rfind([',', ';']).map_or(0, |index| index + 1);
    let prefix = recipients[..token_start].trim_end();
    let clean_name = contact
        .name
        .as_deref()
        .unwrap_or_default()
        .chars()
        .filter(|character| !matches!(character, ',' | ';' | '<' | '>'))
        .collect::<String>();
    let recipient =
        if clean_name.trim().is_empty() || clean_name.trim().eq_ignore_ascii_case(&contact.email) {
            contact.email.clone()
        } else {
            format!("{} <{}>", clean_name.trim(), contact.email)
        };
    if prefix.is_empty() {
        format!("{recipient}, ")
    } else {
        format!("{prefix} {recipient}, ")
    }
}

/// The composer for the article that replaces one of your own: the same
/// groups, subject and text.
pub(super) fn prepare_supersede(
    source: rustmail_core::SupersedeSource,
) -> PreparedMessageCompose {
    let groups: Vec<String> = source
        .groups
        .iter()
        .map(|group| format!("{group}@news"))
        .collect();
    PreparedMessageCompose {
        account_id: source.account_id,
        sender_email: source.sender_email,
        to: groups.join(", "),
        cc: String::new(),
        subject: source.subject,
        body: source.body,
        intent: ComposeIntent {
            mode: "supersede".to_owned(),
            ..ComposeIntent::default()
        },
    }
}

/// A message written again: the same recipients, subject and text, as a new
/// message that answers nothing.
pub(super) fn prepare_edit_as_new(source: &ComposeSource) -> PreparedMessageCompose {
    let sender_email = reply_sender(
        &source.sender_identities,
        std::iter::once(&source.from)
            .chain(source.to.iter())
            .chain(source.cc.iter()),
    )
    .unwrap_or_else(|| source.default_sender_email.clone());
    PreparedMessageCompose {
        account_id: source.account_id,
        sender_email,
        to: join_addresses(source.to.iter()),
        cc: join_addresses(source.cc.iter()),
        subject: source.subject.clone(),
        body: source.text_body.clone(),
        intent: ComposeIntent {
            mode: "new".to_owned(),
            ..ComposeIntent::default()
        },
    }
}

pub(super) fn clear_compose(
    app: &AppWindow,
    files: &Rc<RefCell<Vec<ComposeFile>>>,
    session: &Cell<u64>,
    document: &Rc<RefCell<RichComposeDocument>>,
    editor: &Rc<RefCell<LazyComposeEditor>>,
    contacts: &Rc<RefCell<Vec<rustmail_core::models::Address>>>,
) {
    let options = app.global::<TaskComposeUi>();
    options.set_active(false);
    options.set_docked(false);
    options.set_follow_up_event(false);
    options.set_checklist_menu(ModelRc::new(VecModel::from(Vec::new())));
    options.set_tick_item(-1);
    // The next composer starts with normal importance.
    app.global::<ComposeScheduleUi>().set_importance("".into());
    files.borrow_mut().clear();
    // A picker still open for this composer must not attach to the next one.
    session.set(session.get().wrapping_add(1));
    app.global::<AccountMailPreferences>()
        .invoke_composer_reset();
    document.borrow_mut().reset();
    editor.borrow_mut().release();
    crate::spelling::release();
    // The next composer follows the setting again.
    app.global::<crate::ComposeMode>().set_mode("default".into());
    crate::composer_quote::clear(app);
    app.set_compose_editor_tiles(ModelRc::default());
    contacts.borrow_mut().clear();
    apply_compose_files(app, &[]);
    apply_compose_contacts(app, &[]);
    app.set_compose_sending(false);
    app.set_compose_open(false);
    app.set_compose_mode("new".into());
    app.set_compose_to("".into());
    app.set_compose_cc("".into());
    app.set_compose_bcc("".into());
    app.set_compose_subject("".into());
    app.set_compose_body("".into());
    app.set_compose_notice(UiMessage::EMPTY);
    app.set_compose_notice_is_error(false);
    apply_rich_compose_state(app, &document.borrow(), ComposeSelection::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmail_core::models::{
        Address, SenderDeliveryStatus, SenderIdentity, SenderIdentitySource,
    };

    #[test]
    fn dropped_files_are_attached_once_and_only_when_they_are_ordinary_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: usize| {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![b'x'; bytes]).unwrap();
            path
        };
        let (a, b) = (file("a.txt", 10), file("b.txt", 20));
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let mut files = Vec::new();

        let items = |paths: Vec<PathBuf>| paths.into_iter().map(|p| (p, None)).collect::<Vec<_>>();
        // Two files, a folder, a file that is not there, and the first file again.
        let (added, skipped) = admit_compose_files(
            &mut files,
            items(vec![a.clone(), b, folder, dir.path().join("gone"), a.clone()]),
        );
        assert_eq!((added, skipped), (2, 3));
        assert_eq!(
            files.iter().map(|f| f.filename.as_str()).collect::<Vec<_>>(),
            ["a.txt", "b.txt"]
        );
        assert_eq!(files[0].size, 10);
        // Dropped again later: already attached.
        assert_eq!(admit_compose_files(&mut files, items(vec![a])), (0, 1));
    }

    #[test]
    fn dropped_files_stop_at_the_size_and_count_limits() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        std::fs::write(&small, b"x").unwrap();
        let attached = |size: u64, name: &str| ComposeFile {
            path: PathBuf::from(name),
            filename: name.into(),
            size,
            _import: None,
        };
        // One byte over the total limit.
        let mut files = vec![attached(MAX_COMPOSE_ATTACHMENT_BYTES, "big")];
        assert_eq!(
            admit_compose_files(&mut files, vec![(small.clone(), None)]),
            (0, 1)
        );
        // The file count limit.
        let mut files: Vec<_> = (0..MAX_COMPOSE_ATTACHMENT_FILES)
            .map(|n| attached(0, &format!("f{n}")))
            .collect();
        assert_eq!(admit_compose_files(&mut files, vec![(small, None)]), (0, 1));
        assert_eq!(files.len(), MAX_COMPOSE_ATTACHMENT_FILES);
    }

    fn address(name: &str, email: &str) -> Address {
        Address {
            name: (!name.is_empty()).then(|| name.to_owned()),
            email: email.to_owned(),
        }
    }

    fn identity(email: &str, primary: bool, provider_default: bool) -> SenderIdentity {
        SenderIdentity {
            account_id: 7,
            email: email.to_owned(),
            display_name: None,
            reply_to_email: None,
            is_primary: primary,
            is_provider_default: provider_default,
            verification_status: "accepted".into(),
            last_synced_at: 1,
            source: SenderIdentitySource::Provider,
            delivery_status: SenderDeliveryStatus::Unknown,
            delivery_error: None,
        }
    }

    fn source() -> ComposeSource {
        ComposeSource {
            reply_to: Vec::new(),
            message_id: 91,
            account_id: 7,
            account_email: "alex@example.com".to_owned(),
            sender_identities: vec![
                identity("alex@example.com", true, true),
                identity("work@example.net", false, false),
            ],
            default_sender_email: "alex@example.com".to_owned(),
            from: address("Maya", "maya@example.com"),
            to: vec![
                address("Alex", "alex@example.com"),
                address("Jon", "jon@example.com"),
            ],
            cc: vec![
                address("Jon Duplicate", "JON@example.com"),
                address("Lena", "lena@example.com"),
            ],
            subject: "Launch plan".to_owned(),
            date: 1_777_000_000_000,
            text_body: "First line\nSecond line".to_owned(),
            html_body: Some("<p>First <b>line</b></p><p>Second line</p>".to_owned()),
            attachments: Vec::new(),
        }
    }

    /// A message with the things that make up a look: a style sheet, classes,
    /// `<body>` styling, a table, an embedded picture (as the core hands a
    /// `cid:` one over) and a remote one.
    fn styled_source() -> ComposeSource {
        let stored = rustmail_core::mime::sanitize_html(
            "<html><head><style>body{background:#fafafa} p.MsoNormal{margin:0;color:#1f497d} \
             table.t td{border:1px solid #999}</style></head><body class=\"doc\" dir=\"ltr\" \
             style=\"font-family:Aptos\"><p class=\"MsoNormal\">Styled line</p>\
             <table class=\"t\" cellpadding=\"4\"><tr><td bgcolor=\"#eeeeee\">cell</td></tr></table>\
             <img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"logo\" width=\"20\">\
             <img src=\"https://tracker.example/p.gif\"></body></html>",
        );
        let mut original = source();
        original.text_body = "Styled line\ncell".to_owned();
        original.html_body = Some(stored);
        original
    }

    /// The bytes that would leave, for a message with this text and HTML.
    fn sent(text: &str, html: Option<&str>) -> Vec<u8> {
        let to = [Address {
            name: None,
            email: "to@example.com".to_owned(),
        }];
        rustmail_core::mime::build_message(&rustmail_core::mime::OutgoingMessage {
            from: to[0].clone(),
            reply_to: None,
            to: &to,
            cc: &[],
            bcc: &[],
            subject: "s",
            body_text: text,
            body_html: html,
            in_reply_to: None,
            references: &[],
            message_id: None,
            message_id_domain: "example.com",
            attachments: Vec::new(),
        })
        .unwrap()
        .1
    }

    #[test]
    fn a_sent_reply_or_forward_keeps_the_look_of_the_original() {
        for action in ["reply", "forward"] {
            let prepared = prepare_message_compose(&styled_source(), action, "").unwrap();
            let mut document = RichComposeDocument::default();
            document.synchronize("Mine", 4, 4);
            let html = html_to_send(&document, &prepared.intent, "").unwrap();
            let received = rustmail_core::mime::parse_message(&sent("Mine", Some(&html))).unwrap();
            let body = received.html.unwrap();
            let scope = &body[body.find("rmq-").expect(&body)..][..12];
            for wanted in [
                format!(".{scope}{{background:#fafafa}}"),
                format!(".{scope} p.MsoNormal{{margin:0;color:#1f497d}}"),
                format!(".{scope} table.t td{{border:1px solid #999}}"),
                format!("class=\"{scope} doc\""),
                "font-family:Aptos".to_owned(),
                "class=\"MsoNormal\"".to_owned(),
                "bgcolor=\"#eeeeee\"".to_owned(),
                "cellpadding=\"4\"".to_owned(),
                "src=\"cid:".to_owned(),
            ] {
                assert!(body.contains(&wanted), "{action}: {wanted} not in {body}");
            }
            assert!(!body.contains("tracker.example"), "{body}");
            assert_eq!(received.attachments.len(), 1, "{action}: the picture travels");
            assert!(received.attachments[0].is_inline);
        }
    }

    #[test]
    fn a_plain_text_reply_or_forward_leaves_as_text_only() {
        for action in ["reply", "forward"] {
            let prepared = prepare_message_compose(&styled_source(), action, "").unwrap();
            let text = text_to_send("Mine\n    indented", &prepared.intent);
            let raw = String::from_utf8(sent(&text, None)).unwrap();
            assert!(!raw.contains("text/html") && !raw.contains("multipart"), "{raw}");
            assert!(raw.contains("    indented"), "{raw}");
        }
    }

    #[test]
    fn typed_spacing_reaches_the_reader_and_comes_back_from_a_draft() {
        let typed = "  two  spaces\n\tafter a tab\n│ quoted  here";
        let mut document = RichComposeDocument::default();
        document.synchronize(typed, 0, 0);
        let prepared = prepare_message_compose(&styled_source(), "reply", "").unwrap();
        let html = html_to_send(&document, &prepared.intent, "").unwrap();
        assert!(html.starts_with(rich_compose::TYPED_OPEN), "{html}");
        assert!(html.contains("<div>&nbsp;&nbsp;two &nbsp;spaces</div><div>&emsp;after a tab</div>"), "{html}");
        let text = text_to_send(&rich_compose::plain_text_of(typed), &prepared.intent);
        assert!(text.contains("\n> quoted  here"), "{text}");
        let (typed_html, quote) = split_quoted_draft(&html, &text).expect("the draft splits");
        assert_eq!(quote.html, prepared.intent.quote.unwrap().html);
        let mut reopened = RichComposeDocument::default();
        reopened.load_html(&typed_html).expect("the typed part loads");
        assert_eq!(reopened.text(), typed);
    }

    #[test]
    fn a_reply_to_a_forwarded_message_reopens_as_a_reply() {
        let mut original = source();
        original.html_body = Some(
            "<div class=\"forwarded-message\" style=\"margin-top:1em\"><div>x</div></div><p>tail</p>"
                .to_owned(),
        );
        let prepared = prepare_message_compose(&original, "reply", "").unwrap();
        let html = html_to_send(&RichComposeDocument::default(), &prepared.intent, "").unwrap();
        let text = text_to_send("", &prepared.intent);
        let (_, quote) = split_quoted_draft(&html, &text).expect("the draft splits");
        assert!(!quote.forward);
    }

    /// `html` in the block that gives typed text its font.
    fn typed_block(html: String) -> String {
        format!("{}{html}</div>", rich_compose::TYPED_OPEN)
    }

    #[test]
    fn a_reply_goes_out_with_what_was_typed_then_the_original_in_its_own_formatting() {
        let prepared = prepare_message_compose(&source(), "reply", "").unwrap();
        let quote = prepared.intent.quote.clone().expect("a reply holds its original");
        assert!(quote.text.contains("> First line\n> Second line"), "{}", quote.text);
        assert!(quote.attribution.ends_with("wrote:"), "{}", quote.attribution);
        let mut document = RichComposeDocument::default();
        document.synchronize("Thanks, will do.", 0, 0);
        let html = html_to_send(&document, &prepared.intent, "").unwrap();
        assert!(html.contains("<div>Thanks, will do.</div></div><div style="), "{html}");
        assert!(html.contains("<p>First <b>line</b></p>"), "{html}");
        assert!(html.contains("wrote:</div><blockquote type=\"cite\""), "{html}");
        assert!(!html.contains("> First line"), "{html}");
        // The text part is what was typed, then the plain quote.
        let text = text_to_send("Thanks, will do.", &prepared.intent);
        assert!(text.starts_with("Thanks, will do.\n\nOn "), "{text}");
        assert!(text.ends_with("> First line\n> Second line"), "{text}");
        // Nothing typed: the quote alone, without the blank lines before it.
        assert!(text_to_send("  ", &prepared.intent).starts_with("On "));

        // A quote of a selection, or of an original with no HTML, goes as text.
        let selected = prepare_message_compose(&source(), "reply", "just this").unwrap();
        let selected_quote = selected.intent.quote.unwrap();
        assert!(selected_quote.html.contains("white-space:pre-wrap"), "{}", selected_quote.html);
        assert!(selected_quote.text.contains("> just this"), "{}", selected_quote.text);
        let mut plain_source = source();
        plain_source.html_body = None;
        let plain = prepare_message_compose(&plain_source, "reply", "").unwrap();
        let plain_quote = plain.intent.quote.unwrap();
        assert!(plain_quote.html.contains("First line\nSecond line"), "{}", plain_quote.html);
        // Markup in the original's text is escaped, not written.
        let mut hostile = source();
        hostile.html_body = None;
        hostile.text_body = "<script>x()</script> & more".into();
        let hostile_quote = prepare_message_compose(&hostile, "reply", "").unwrap().intent.quote.unwrap();
        assert!(!hostile_quote.html.contains("<script"), "{}", hostile_quote.html);
        assert!(hostile_quote.html.contains("&lt;script&gt;"), "{}", hostile_quote.html);

        // A removed quote is not sent; a new message has none to begin with.
        let mut removed = prepared.intent.clone();
        removed.removed_quote = removed.quote.take();
        let alone = document.body_html().map(typed_block);
        assert_eq!(html_to_send(&document, &removed, ""), alone);
        assert_eq!(text_to_send("Thanks", &removed), "Thanks");
        assert_eq!(html_to_send(&document, &ComposeIntent::default(), ""), alone);
    }

    #[test]
    fn a_saved_reply_is_taken_apart_into_what_was_typed_and_the_original() {
        let prepared = prepare_message_compose(&source(), "reply", "").unwrap();
        let mut document = RichComposeDocument::default();
        document.synchronize("Thanks & see you", 0, 0);
        let html = html_to_send(&document, &prepared.intent, "").unwrap();
        let text = text_to_send("Thanks & see you", &prepared.intent);
        let (typed_html, mut quote) = split_quoted_draft(&html, &text).unwrap();
        assert_eq!(typed_html, typed_block("<div>Thanks &amp; see you</div>".into()));
        quote.text = reply_quote_text(&text, "Thanks & see you", &quote.attribution).unwrap();
        let original = prepared.intent.quote.clone().unwrap();
        assert_eq!(quote, original);
        // The same through a document, ending where it started.
        let mut reopened = RichComposeDocument::default();
        reopened.load_html(&typed_html).unwrap();
        let intent = ComposeIntent {
            quote: Some(quote),
            ..ComposeIntent::default()
        };
        assert_eq!(html_to_send(&reopened, &intent, "").unwrap(), html);
        assert_eq!(text_to_send(reopened.text(), &intent), text);

        // Nothing typed.
        let empty = RichComposeDocument::default();
        let html = html_to_send(&empty, &prepared.intent, "").unwrap();
        let text = text_to_send("", &prepared.intent);
        let (typed_html, mut quote) = split_quoted_draft(&html, &text).unwrap();
        assert_eq!(typed_html, "");
        quote.text = reply_quote_text(&text, "", &quote.attribution).unwrap();
        assert_eq!(quote.text.trim_start(), original.text.trim_start());

        // Anything else is left alone.
        assert!(split_quoted_draft("<div>just text</div>", "just text").is_none());
        assert!(split_quoted_draft(&format!("<div>On x</div>{QUOTE_OPEN}q"), "x").is_none());
        assert!(reply_quote_text("Different", "Thanks", "On x wrote:").is_none());
    }

    #[test]
    fn a_forward_brings_the_files_of_the_original_within_the_limits() {
        use rustmail_core::models::AttachmentMeta;
        let file = |id: i64, size: i64, inline: bool| AttachmentMeta {
            id,
            filename: Some(format!("f{id}")),
            mime_type: None,
            size: Some(size),
            is_inline: inline,
        };
        let limit = MAX_COMPOSE_ATTACHMENT_BYTES as i64;
        // Pictures inside the text stay in the text; a file too big for what
        // is left is skipped and the next that fits is still taken.
        let list = [
            file(1, 100, false),
            file(2, 5, true),
            file(3, limit, false),
            file(4, 50, false),
        ];
        assert_eq!(attachments_to_forward(&list), vec![1, 4]);
        assert!(attachments_to_forward(&[]).is_empty());
        let many: Vec<_> = (0..MAX_COMPOSE_ATTACHMENT_FILES as i64 + 5).map(|id| file(id, 1, false)).collect();
        assert_eq!(attachments_to_forward(&many).len(), MAX_COMPOSE_ATTACHMENT_FILES);
        // An unknown size counts as nothing; the real size is checked on arrival.
        let unknown = AttachmentMeta { size: None, ..file(9, 0, false) };
        assert_eq!(attachments_to_forward(&[unknown]), vec![9]);
    }

    #[test]
    fn a_forward_holds_the_original_under_the_editor_and_sends_it_whole() {
        let prepared = prepare_message_compose(&source(), "forward", "").unwrap();
        let quote = prepared.intent.quote.clone().expect("a forward holds its original");
        assert!(quote.forward);
        assert!(quote.attribution.starts_with("---------- Forwarded message ----------\nFrom: "));
        assert!(quote.attribution.contains("\nSubject: Launch plan\nTo: "), "{}", quote.attribution);
        assert!(quote.html.contains("<p>First <b>line</b></p>"), "{}", quote.html);
        assert!(prepared.body.contains("---------- Forwarded message ----------"));
        let mut document = RichComposeDocument::default();
        document.synchronize("FYI & see below", 0, 0);
        let html = html_to_send(&document, &prepared.intent, "").unwrap();
        let typed = typed_block("<div>FYI &amp; see below</div>".into());
        assert!(html.starts_with(&format!("{typed}<div class=\"forwarded-message\"")), "{html}");
        // The heading keeps its lines; the message is not indented as a quote.
        assert!(html.contains("Forwarded message ----------<br>From: "), "{html}");
        assert!(html.contains("<p>First <b>line</b></p>"), "{html}");
        assert!(!html.contains("<blockquote"), "{html}");
        let text = text_to_send("FYI & see below", &prepared.intent);
        assert!(text.starts_with("FYI & see below\n\n---------- Forwarded message"), "{text}");
        assert!(text.ends_with("First line\nSecond line"), "{text}");

        // A saved forward opens again as what was typed and the message under it.
        let (typed_html, mut again) = split_quoted_draft(&html, &text).unwrap();
        assert_eq!(typed_html, typed);
        again.text = reply_quote_text(&text, "FYI & see below", &again.attribution).unwrap();
        assert_eq!(again, quote);

        // A forward of a selection, or of a message with no HTML, goes as text.
        let selected = prepare_message_compose(&source(), "forward", "just this").unwrap();
        assert!(selected.intent.quote.unwrap().html.contains("white-space:pre-wrap"));
    }

    #[test]
    fn a_signature_picture_follows_the_typed_text_before_the_quote_and_only_if_checked() {
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        let uri = rustmail_core::signatures::picture_data_uri(&png).unwrap();
        // A new message: after the text.
        let mut document = RichComposeDocument::default();
        document.synchronize("Hello\n\n-- \nMe", 0, 0);
        let html = html_to_send(&document, &ComposeIntent::default(), &uri).unwrap();
        assert!(html.ends_with(&format!("<div>Me</div><div><img src=\"{uri}\" alt=\"\"></div></div>")), "{html}");
        // A reply: between the typed text and the quote.
        let prepared = prepare_message_compose(&source(), "reply", "").unwrap();
        let mut document = RichComposeDocument::default();
        document.synchronize("Thanks\n\n-- \nMe", 0, 0);
        let html = html_to_send(&document, &prepared.intent, &uri).unwrap();
        let picture = html.find("<img src=\"data:image/png").unwrap();
        assert!(html.find("Thanks").unwrap() < picture, "{html}");
        assert!(picture < html.find("wrote:").unwrap(), "{html}");
        // Anything that is not an embedded picture is never written.
        for bad in ["https://track.example/p.png", "data:image/png;base64,\"onerror=x", ""] {
            let html = html_to_send(&document, &prepared.intent, bad).unwrap();
            assert!(!html.contains("<img src=\"data:image/png") && !html.contains("track.example"), "{html}");
        }
    }

    #[test]
    fn a_reply_goes_to_the_reply_to_address() {
        let mut original = source();
        original.reply_to = vec![address("Team", "team@example.com")];
        let reply = prepare_message_compose(&original, "reply", "").unwrap();
        assert_eq!(reply.to, "Team <team@example.com>");
        let all = prepare_message_compose(&original, "reply_all", "").unwrap();
        assert_eq!(all.to, "Team <team@example.com>");
        assert!(!all.cc.contains("maya@example.com"), "{}", all.cc);
        // On the user's own mail the header names the user again.
        original.from = address("Alex", "alex@example.com");
        let own = prepare_message_compose(&original, "reply", "").unwrap();
        assert_eq!(own.to, "Jon <jon@example.com>");
    }

    #[test]
    fn a_kept_picture_travels_with_the_quote() {
        let mut original = styled_source();
        let kept = std::collections::HashMap::from([(
            "https://tracker.example/p.gif".to_owned(),
            ("image/gif".to_owned(), b"GIF89a".to_vec()),
        )]);
        original.html_body = original
            .html_body
            .map(|html| rustmail_core::compose_cache::embed_images(&html, &kept));
        let prepared = prepare_message_compose(&original, "reply", "").unwrap();
        let quoted = format!("{:?}", prepared.intent);
        assert!(quoted.contains("data:image/gif;base64,"), "{quoted}");
        assert!(!quoted.contains("tracker.example"), "{quoted}");
    }

    #[test]
    fn reply_all_excludes_the_sender_account_and_deduplicates_recipients() {
        let prepared = prepare_message_compose(&source(), "reply_all", "").unwrap();

        assert_eq!(prepared.account_id, 7);
        assert_eq!(prepared.sender_email, "alex@example.com");
        assert_eq!(prepared.to, "Maya <maya@example.com>");
        assert_eq!(
            prepared.cc,
            "Jon <jon@example.com>, Lena <lena@example.com>"
        );
        assert_eq!(prepared.subject, "Re: Launch plan");
        assert!(prepared.body.contains("> First line\n> Second line"));
        assert_eq!(prepared.intent.in_reply_to_message_id, Some(91));
    }

    #[test]
    fn reply_uses_the_alias_that_received_the_message_and_excludes_all_self_addresses() {
        let mut source = source();
        source.to = vec![
            address("Alex at work", "work@example.net"),
            address("Alex", "alex@example.com"),
            address("Jon", "jon@example.com"),
        ];
        source.cc = vec![address("Work duplicate", "WORK@example.net")];

        let prepared = prepare_message_compose(&source, "reply_all", "").unwrap();

        assert_eq!(prepared.sender_email, "work@example.net");
        assert_eq!(prepared.to, "Maya <maya@example.com>");
        assert_eq!(prepared.cc, "Jon <jon@example.com>");
    }

    #[test]
    fn replies_use_wildcard_and_subaddress_matches_and_exclude_them_from_reply_all() {
        let mut source = source();
        source.sender_identities.push(identity("*@team.example", false, false));
        source.to = vec![
            address("Support", "support@team.example"),
            address("Alex", "alex+launch@example.com"),
            address("Jon", "jon@example.com"),
        ];
        source.cc = Vec::new();

        let prepared = prepare_message_compose(&source, "reply_all", "").unwrap();

        assert_eq!(prepared.sender_email, "support@team.example");
        assert_eq!(prepared.to, "Maya <maya@example.com>");
        assert_eq!(prepared.cc, "Jon <jon@example.com>");

        source.to = vec![address("Alex", "alex+launch@example.com")];
        let prepared = prepare_message_compose(&source, "reply", "").unwrap();
        assert_eq!(prepared.sender_email, "alex@example.com");
    }

    #[test]
    fn forward_uses_the_alias_that_received_the_message() {
        let mut source = source();
        source.to = vec![address("Alex at work", "work@example.net")];
        let prepared = prepare_message_compose(&source, "forward", "").unwrap();
        assert_eq!(prepared.sender_email, "work@example.net");
    }

    #[test]
    fn forward_starts_unaddressed_and_does_not_join_the_original_thread() {
        let prepared = prepare_message_compose(&source(), "forward", "Rendered body").unwrap();

        assert!(prepared.to.is_empty());
        assert!(prepared.cc.is_empty());
        assert_eq!(prepared.subject, "Fwd: Launch plan");
        assert!(
            prepared
                .body
                .contains("---------- Forwarded message ----------")
        );
        assert!(prepared.body.ends_with("Rendered body"));
        assert_eq!(prepared.intent.mode, "forward");
        assert_eq!(prepared.intent.in_reply_to_message_id, None);
    }

    #[test]
    fn a_message_written_again_answers_nothing() {
        let original = source();
        let prepared = prepare_edit_as_new(&original);
        assert_eq!(prepared.subject, original.subject);
        assert_eq!(prepared.body, original.text_body);
        assert_eq!(prepared.to, join_addresses(original.to.iter()));
        assert_eq!(prepared.intent.mode, "new");
        assert_eq!(prepared.intent.in_reply_to_message_id, None);
        assert!(prepared.intent.quote.is_none());
    }

    #[test]
    fn reply_subject_does_not_stack_prefixes() {
        let mut reply = source();
        reply.subject = "RE: Launch plan".to_owned();
        assert_eq!(
            prepare_message_compose(&reply, "reply", "")
                .unwrap()
                .subject,
            "RE: Launch plan"
        );

        reply.subject = "FW: Launch plan".to_owned();
        assert_eq!(
            prepare_message_compose(&reply, "forward", "")
                .unwrap()
                .subject,
            "FW: Launch plan"
        );
    }
}
