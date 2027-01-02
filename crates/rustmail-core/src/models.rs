//! Data models shared by the core and native application. Serialized field
//! names remain stable for persisted JSON and provider-facing payloads.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Imap,
    Gmail,
    Microsoft,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::Imap => "imap",
            Provider::Gmail => "gmail",
            Provider::Microsoft => "microsoft",
        }
    }
    pub fn from_storage(s: &str) -> Self {
        match s {
            "gmail" => Provider::Gmail,
            "microsoft" => Provider::Microsoft,
            _ => Provider::Imap,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthKind {
    Password,
    Oauth2,
}

/// Remote mail transport used by an account. Provider identifies the service
/// (Google, Microsoft, or a standards-based server); this value identifies the
/// wire protocol. Keeping them separate lets Stalwart and other generic
/// providers use JMAP without pretending to be a different provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailProtocol {
    /// RFC 8620/8621 JMAP Mail and EmailSubmission.
    Jmap,
    /// IMAP access plus SMTP submission compatibility mode.
    #[default]
    Imap,
    /// Mail folders on this computer (Maildir or mbox) plus optional SMTP.
    /// Stored as `imap` in the accounts table (its CHECK constraint predates
    /// local folders); the account's `connection.local_path` marks it.
    Local,
    /// Usenet news over NNTP (read and post). Stored as `imap`; the account's
    /// `connection.news` flag marks it.
    News,
    /// POP3 download (optionally leaving mail on the server) plus SMTP.
    /// Stored as `imap`; the account's `connection.pop3` flag marks it.
    Pop3,
    /// Exchange Online (Microsoft 365) through Microsoft Graph, with no IMAP
    /// or SMTP. Stored as `imap`; `connection.exchange.enabled` marks it.
    Exchange,
    /// Exchange ActiveSync (on-premises Exchange, Zimbra, Kerio and similar):
    /// mail, calendar and contacts over one HTTP protocol. Stored as `imap`;
    /// `connection.activesync.enabled` marks it.
    ActiveSync,
}

impl MailProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jmap => "jmap",
            Self::Imap => "imap",
            Self::Local => "local",
            Self::News => "news",
            Self::Pop3 => "pop3",
            Self::Exchange => "exchange",
            Self::ActiveSync => "activesync",
        }
    }

    /// Value written to `accounts.mail_protocol`.
    pub const fn storage_str(self) -> &'static str {
        match self {
            Self::Jmap => "jmap",
            Self::Imap
            | Self::Local
            | Self::News
            | Self::Pop3
            | Self::Exchange
            | Self::ActiveSync => "imap",
        }
    }

    pub fn from_storage(value: &str) -> Self {
        if value.eq_ignore_ascii_case("jmap") {
            Self::Jmap
        } else if value.eq_ignore_ascii_case("local") {
            Self::Local
        } else if value.eq_ignore_ascii_case("news") {
            Self::News
        } else if value.eq_ignore_ascii_case("pop3") {
            Self::Pop3
        } else if value.eq_ignore_ascii_case("exchange") {
            Self::Exchange
        } else if value.eq_ignore_ascii_case("activesync") {
            Self::ActiveSync
        } else {
            Self::Imap
        }
    }
}

/// The strongest receiver-reported authentication result that the mail UI
/// may present for a message. These values describe message/domain
/// authentication, not whether the content itself is safe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderVerification {
    #[default]
    None,
    /// The visible From domain passed DMARC and an aligned DKIM signature.
    Domain,
    /// Microsoft 365's composite authentication passed.
    Microsoft,
    /// The receiver completed BIMI validation without reporting verified
    /// authority evidence.
    Bimi,
    /// BIMI passed and the receiver reports valid authority evidence
    /// (for example a VMC or CMC).
    Brand,
}

impl SenderVerification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Domain => "domain",
            Self::Microsoft => "microsoft",
            Self::Bimi => "bimi",
            Self::Brand => "brand",
        }
    }

    pub fn from_storage(value: &str) -> Self {
        match value {
            "domain" => Self::Domain,
            "microsoft" => Self::Microsoft,
            "bimi" => Self::Bimi,
            "brand" => Self::Brand,
            _ => Self::None,
        }
    }

    pub fn is_verified(self) -> bool {
        self != Self::None
    }
}

impl AuthKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthKind::Password => "password",
            AuthKind::Oauth2 => "oauth2",
        }
    }
    pub fn from_storage(s: &str) -> Self {
        if s == "oauth2" {
            AuthKind::Oauth2
        } else {
            AuthKind::Password
        }
    }
}

/// How much existing server history an account downloads in the background.
/// This is deliberately a download boundary, not a retention policy: reducing
/// the window never deletes mail that is already available locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MailHistory {
    OneMonth,
    ThreeMonths,
    SixMonths,
    OneYear,
    All,
}

impl MailHistory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneMonth => "oneMonth",
            Self::ThreeMonths => "threeMonths",
            Self::SixMonths => "sixMonths",
            Self::OneYear => "oneYear",
            Self::All => "all",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        match value {
            "oneMonth" => Some(Self::OneMonth),
            "threeMonths" => Some(Self::ThreeMonths),
            "sixMonths" => Some(Self::SixMonths),
            "oneYear" => Some(Self::OneYear),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub const fn months(self) -> Option<u32> {
        match self {
            Self::OneMonth => Some(1),
            Self::ThreeMonths => Some(3),
            Self::SixMonths => Some(6),
            Self::OneYear => Some(12),
            Self::All => None,
        }
    }

    /// UTC calendar-date boundary used by Gmail and IMAP searches. Calendar
    /// months match the user-facing labels better than fixed 30-day buckets.
    pub fn cutoff_date_at(self, timestamp_ms: i64) -> Option<chrono::NaiveDate> {
        let months = self.months()?;
        let at = chrono::DateTime::from_timestamp_millis(timestamp_ms)
            .unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH);
        at.date_naive()
            .checked_sub_months(chrono::Months::new(months))
    }

    pub fn cutoff_ms_at(self, timestamp_ms: i64) -> Option<i64> {
        self.cutoff_date_at(timestamp_ms).and_then(|date| {
            date.and_hms_opt(0, 0, 0)
                .map(|value| value.and_utc().timestamp_millis())
        })
    }
}

/// Explicit wire security. Auto infers the mode from conventional server ports.
/// `None` sends everything, including credentials, unencrypted; it exists for
/// trusted local networks and legacy servers and must be an explicit choice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionSecurity {
    #[default]
    Auto,
    Tls,
    Starttls,
    None,
}

impl ConnectionSecurity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Tls => "tls",
            Self::Starttls => "starttls",
            Self::None => "none",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "tls" => Some(Self::Tls),
            "starttls" => Some(Self::Starttls),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// How to authenticate to the SMTP server. `Auto` offers PLAIN then LOGIN.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmtpAuthMethod {
    #[default]
    Auto,
    Plain,
    Login,
    /// Send without authenticating (open relays on trusted networks).
    None,
}

impl SmtpAuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Plain => "plain",
            Self::Login => "login",
            Self::None => "none",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "plain" => Some(Self::Plain),
            "login" => Some(Self::Login),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// How to authenticate to the IMAP server. `Auto` uses LOGIN.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImapAuthMethod {
    #[default]
    Auto,
    Login,
    /// SASL PLAIN, for servers that disable the LOGIN command.
    Plain,
    /// SASL CRAM-MD5 (RFC 2195). Never chosen by `Auto`.
    CramMd5,
    /// SASL DIGEST-MD5 (RFC 2831). Never chosen by `Auto`.
    DigestMd5,
}

impl ImapAuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Login => "login",
            Self::Plain => "plain",
            Self::CramMd5 => "cram_md5",
            Self::DigestMd5 => "digest_md5",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "login" => Some(Self::Login),
            "plain" => Some(Self::Plain),
            "cram_md5" => Some(Self::CramMd5),
            "digest_md5" => Some(Self::DigestMd5),
            _ => None,
        }
    }
}

/// Proxy protocol for IMAP and SMTP connections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyKind {
    #[default]
    None,
    Socks5,
    /// HTTP proxy using the CONNECT method.
    Http,
    /// The proxy the computer names (the environment, or the desktop's own
    /// setting); hosts its `NO_PROXY` list names are reached directly.
    System,
}

impl ProxyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Socks5 => "socks5",
            Self::Http => "http",
            Self::System => "system",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "socks5" => Some(Self::Socks5),
            "http" => Some(Self::Http),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// A secret that is never serialized and never printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "SecretString(empty)"
        } else {
            "SecretString(<redacted>)"
        })
    }
}

/// Seconds allowed to connect and to complete one SMTP exchange by default.
pub const DEFAULT_TIMEOUT_SECS: u32 = 30;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailConnectionSettings {
    pub imap_security: ConnectionSecurity,
    pub smtp_security: ConnectionSecurity,
    /// Additional trust anchors for this account only; normal hostname and
    /// validity checks still apply. Contains public certificates, never keys.
    pub trusted_certificate_pem: String,
    pub smtp_auth: SmtpAuthMethod,
    /// SMTP login name when it differs from the account login; empty = same.
    pub smtp_username: String,
    /// Connect and per-exchange timeout in seconds; 0 selects the default.
    pub timeout_secs: u32,
    /// Value for the `Organization` header of outgoing mail; empty = omit.
    pub organization: String,
    /// Extra outgoing headers, one `Name: value` per line.
    pub extra_headers: String,
    /// Domain for generated Message-IDs; empty = the sender's domain.
    pub message_id_fqdn: String,
    /// Most simultaneous IMAP connections for this account; 0 = unlimited.
    pub max_connections: u32,
    /// Minutes between checks for new mail on this account; 0 follows the
    /// interval chosen in Settings.
    #[serde(default)]
    pub sync_interval_minutes: u32,
    /// IMAP: sync only the folders the server lists as subscribed (LSUB), as
    /// most mail programs do. INBOX always syncs. Off by default.
    #[serde(default)]
    pub imap_subscribed_only: bool,
    /// IMAP: folders to leave out of the sync, by name (the whole name, or
    /// the part after the last separator), whatever the server subscribed.
    /// INBOX is never left out.
    #[serde(default)]
    pub imap_skip_folders: Vec<String>,
    /// Folder names that override automatic Sent/Drafts/Trash/Junk/Archive
    /// detection; empty = detect automatically.
    pub sent_folder: String,
    pub drafts_folder: String,
    pub trash_folder: String,
    pub spam_folder: String,
    pub archive_folder: String,
    pub imap_auth: ImapAuthMethod,
    /// Public client-certificate chain (PEM) for servers requiring mutual TLS.
    pub client_certificate_pem: String,
    /// Matching private key. Runtime only: loaded from the credential store,
    /// never serialized into the account settings.
    #[serde(skip)]
    pub client_key_pem: SecretString,
    pub proxy: ProxyKind,
    pub proxy_host: String,
    pub proxy_port: u16,
    /// Login for a proxy that requires one (SOCKS5 user/password, HTTP Basic);
    /// empty = no login.
    pub proxy_username: String,
    /// Matching password. Runtime only: loaded from the credential store,
    /// never serialized into the account settings.
    #[serde(skip)]
    pub proxy_password: SecretString,
    /// Skip server-certificate and hostname verification for this account
    /// (self-signed or private-CA servers). Encryption stays on, but the
    /// server's identity is no longer checked.
    pub accept_invalid_certs: bool,
    /// Root directory of a local mail account (empty for network accounts).
    pub local_path: String,
    pub local_format: LocalFormat,
    /// Marks an NNTP news account; the server is the account's IMAP host/port
    /// and `imap_security` selects TLS, STARTTLS or none.
    pub news: bool,
    /// Subscribed newsgroups, separated by commas, spaces or new lines.
    pub news_groups: String,
    /// Read ranges taken from an imported `.newsrc`, one `group: 1-40,57` line
    /// per group. Applied once to a group's articles after its first sync.
    #[serde(default)]
    pub news_read_marks: String,
    /// Marks a POP3 account; the server is the account's IMAP host/port and
    /// `imap_security` selects TLS, STLS or none.
    pub pop3: bool,
    /// Keep downloaded mail on the server. When false, mail is deleted from
    /// the server after it has been stored locally.
    pub pop3_leave_on_server: bool,
    /// With "leave on server": delete a message from the server this many
    /// days after it was downloaded; 0 keeps it forever.
    pub pop3_delete_after_days: u32,
    /// Messages larger than this many KiB are not downloaded (only their
    /// headers are imported and the message stays on the server); 0 = no limit.
    pub pop3_max_size_kb: u32,
    /// Log in to the POP3 server before every send (POP-before-SMTP).
    pub pop3_before_smtp: bool,
    pub pop3_auth: Pop3Auth,
    /// Exchange Online over Microsoft Graph; `exchange.enabled` marks the
    /// account. Public configuration only, tokens live in the credential store.
    pub exchange: crate::exchange::ExchangeSettings,
    /// Exchange ActiveSync; `activesync.enabled` marks the account. Public
    /// configuration only, the password lives in the credential store.
    pub activesync: crate::activesync::ActiveSyncSettings,
}

/// How a POP3 login is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pop3Auth {
    /// APOP when the server offers it on an unencrypted connection (so the
    /// password is not sent in the clear), otherwise USER/PASS.
    #[default]
    Auto,
    /// USER/PASS only.
    Plain,
    /// APOP only (refused when the server gives no timestamp).
    Apop,
}

/// On-disk layout of a local mail account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalFormat {
    /// Maildir / Maildir++ (read and write).
    #[default]
    Maildir,
    /// mbox files (read and write; a change rewrites the whole file).
    Mbox,
    /// MH folders (numbered message files; read and write).
    Mh,
}

impl LocalFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Maildir => "maildir",
            Self::Mbox => "mbox",
            Self::Mh => "mh",
        }
    }
}

impl MailConnectionSettings {
    pub fn is_local(&self) -> bool {
        !self.local_path.trim().is_empty()
    }

    /// The user-chosen folder name for `role`, if one is configured.
    pub fn folder_override(&self, role: &str) -> Option<&str> {
        let name = match role {
            roles::SENT => &self.sent_folder,
            roles::DRAFTS => &self.drafts_folder,
            roles::TRASH => &self.trash_folder,
            roles::SPAM => &self.spam_folder,
            roles::ARCHIVE => &self.archive_folder,
            _ => return None,
        };
        let name = name.trim();
        (!name.is_empty()).then_some(name)
    }

    pub fn timeout(&self) -> std::time::Duration {
        let secs = if self.timeout_secs == 0 {
            DEFAULT_TIMEOUT_SECS
        } else {
            self.timeout_secs
        };
        std::time::Duration::from_secs(u64::from(secs.min(600)))
    }

    /// Parse `extra_headers` plus `Organization` into validated header pairs.
    /// Names are limited to RFC 5322 field-name characters and values may not
    /// contain line breaks, so a setting can never inject extra headers/body.
    pub fn outgoing_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        let mut push = |name: &str, value: &str| {
            let name = name.trim();
            let value = value.trim();
            let valid_name =
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() && b != b':');
            let reserved = [
                "from",
                "to",
                "cc",
                "bcc",
                "subject",
                "date",
                "message-id",
                "mime-version",
                "content-type",
                "content-transfer-encoding",
            ];
            if valid_name
                && !value.is_empty()
                && value.is_ascii()
                && !value.contains(['\r', '\n'])
                && !reserved.contains(&name.to_ascii_lowercase().as_str())
            {
                headers.push((name.to_owned(), value.to_owned()));
            }
        };
        push("Organization", &self.organization);
        for line in self.extra_headers.lines() {
            if let Some((name, value)) = line.split_once(':') {
                push(name, value);
            }
        }
        headers
    }
}

/// Who files a copy after an SMTP submission. API transports own their filing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SentCopyPolicy {
    #[default]
    Auto,
    Server,
    Client,
}

impl SentCopyPolicy {
    pub fn should_append(self, provider: Provider) -> bool {
        match self {
            Self::Auto => !matches!(provider, Provider::Gmail | Provider::Microsoft),
            Self::Server => false,
            Self::Client => true,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Server => "server",
            Self::Client => "client",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "server" => Some(Self::Server),
            "client" => Some(Self::Client),
            _ => None,
        }
    }
}

/// Typed contents of `accounts.settings_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSettings {
    // Missing fields can occur in imported development-era configuration.
    // Apply the same bounded default as a newly created account so an absent
    // value never triggers an unbounded mailbox download.
    #[serde(default = "default_mail_history")]
    pub mail_history: MailHistory,
    #[serde(default)]
    pub security: crate::mail_security::MailSecurity,
    #[serde(default)]
    pub connection: MailConnectionSettings,
    /// The sender identity Rustmail should preselect for new messages. The
    /// authenticated account address remains the account/login identity.
    #[serde(default)]
    pub default_sender_email: Option<String>,
    #[serde(default)]
    pub sent_copy_policy: SentCopyPolicy,
    /// When the server no longer has a message, keep this computer's copy
    /// (shown with a note) instead of removing it.
    #[serde(default)]
    pub keep_missing: bool,
    /// Searches ask the account's server as well as the stored copy. Off: they
    /// use only what is stored here.
    #[serde(default = "default_true")]
    pub search_server: bool,
}

impl Default for AccountSettings {
    fn default() -> Self {
        Self {
            mail_history: default_mail_history(),
            security: Default::default(),
            connection: MailConnectionSettings::default(),
            default_sender_email: None,
            sent_copy_policy: SentCopyPolicy::Auto,
            keep_missing: false,
            search_server: true,
        }
    }
}

const fn default_mail_history() -> MailHistory {
    MailHistory::SixMonths
}

#[cfg(test)]
mod account_settings_tests {
    use super::*;

    #[test]
    fn connection_security_round_trips_including_unencrypted() {
        for mode in [
            ConnectionSecurity::Auto,
            ConnectionSecurity::Tls,
            ConnectionSecurity::Starttls,
            ConnectionSecurity::None,
        ] {
            assert_eq!(ConnectionSecurity::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(ConnectionSecurity::parse("bogus"), None);
        // An absent setting must never silently downgrade encryption.
        assert_eq!(
            MailConnectionSettings::default().imap_security,
            ConnectionSecurity::Auto
        );
    }

    #[test]
    fn outgoing_headers_are_validated_and_cannot_inject() {
        let settings = MailConnectionSettings {
            organization: "Example Org".into(),
            extra_headers: "X-Mailer: Rustmail\nBad Name: x\nSubject: nope\nX-Evil: a\rBcc: z\nNoColon\nX-Empty:  \nFrom: spoof@example.com".into(),
            ..Default::default()
        };
        assert_eq!(
            settings.outgoing_headers(),
            vec![
                ("Organization".to_owned(), "Example Org".to_owned()),
                ("X-Mailer".to_owned(), "Rustmail".to_owned()),
            ]
        );
    }

    #[test]
    fn timeout_defaults_and_is_capped() {
        let mut settings = MailConnectionSettings::default();
        assert_eq!(settings.timeout().as_secs(), 30);
        settings.timeout_secs = 90;
        assert_eq!(settings.timeout().as_secs(), 90);
        settings.timeout_secs = 100_000;
        assert_eq!(settings.timeout().as_secs(), 600);
    }

    #[test]
    fn imap_auth_method_round_trips_and_old_values_still_parse() {
        for m in [
            ImapAuthMethod::Auto,
            ImapAuthMethod::Login,
            ImapAuthMethod::Plain,
            ImapAuthMethod::CramMd5,
            ImapAuthMethod::DigestMd5,
        ] {
            assert_eq!(ImapAuthMethod::parse(m.as_str()), Some(m));
            let json = serde_json::to_string(&m).unwrap();
            assert_eq!(serde_json::from_str::<ImapAuthMethod>(&json).unwrap(), m);
        }
        assert_eq!(ImapAuthMethod::parse("bogus"), None);
        assert_eq!(ImapAuthMethod::default(), ImapAuthMethod::Auto);
    }

    #[test]
    fn smtp_auth_method_round_trips() {
        for m in [
            SmtpAuthMethod::Auto,
            SmtpAuthMethod::Plain,
            SmtpAuthMethod::Login,
            SmtpAuthMethod::None,
        ] {
            assert_eq!(SmtpAuthMethod::parse(m.as_str()), Some(m));
        }
        let old: MailConnectionSettings =
            serde_json::from_str(r#"{"imapSecurity":"tls"}"#).unwrap();
        assert_eq!(old.smtp_auth, SmtpAuthMethod::Auto);
    }

    #[test]
    fn sent_copy_defaults_and_overrides_survive_serialization() {
        let mut settings: AccountSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.sent_copy_policy, SentCopyPolicy::Auto);
        assert!(!settings.sent_copy_policy.should_append(Provider::Microsoft));
        assert!(settings.sent_copy_policy.should_append(Provider::Imap));
        for policy in [
            SentCopyPolicy::Auto,
            SentCopyPolicy::Server,
            SentCopyPolicy::Client,
        ] {
            settings.sent_copy_policy = policy;
            let restored: AccountSettings =
                serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
            assert_eq!(restored.sent_copy_policy, policy);
            assert_eq!(SentCopyPolicy::from_storage(policy.as_str()), Some(policy));
        }
        assert!(SentCopyPolicy::Client.should_append(Provider::Microsoft));
        assert!(!SentCopyPolicy::Server.should_append(Provider::Imap));
    }

    #[test]
    fn new_missing_and_imported_settings_share_the_bounded_default() {
        assert_eq!(
            AccountSettings::default().mail_history,
            MailHistory::SixMonths
        );
        let missing: AccountSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.mail_history, MailHistory::SixMonths);

        let imported: PortableAccountConfig = serde_json::from_str(
            r#"{
                "email":"person@example.com",
                "displayName":null,
                "provider":"imap",
                "authKind":"password",
                "username":"person",
                "imapHost":"imap.example.com",
                "imapPort":993,
                "smtpHost":"smtp.example.com",
                "smtpPort":465
            }"#,
        )
        .unwrap();
        assert_eq!(imported.settings.mail_history, MailHistory::SixMonths);
    }

    #[test]
    fn calendar_month_cutoffs_are_stable_at_month_ends() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 8, 31)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        assert_eq!(
            MailHistory::SixMonths.cutoff_date_at(at),
            Some(chrono::NaiveDate::from_ymd_opt(2026, 2, 28).unwrap())
        );
        assert_eq!(MailHistory::All.cutoff_ms_at(at), None);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: i64,
    pub email: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub provider: Provider,
    pub auth_kind: AuthKind,
    pub mail_protocol: MailProtocol,
    pub sync_state: String,
    pub sync_error: Option<String>,
    /// Whether the provider currently permits creating a root mailbox.
    #[serde(default = "default_true")]
    pub can_create_top_level_mailbox: bool,
}

/// Full account row including server config; internal to the native application.
#[derive(Debug, Clone)]
pub struct AccountConfig {
    pub id: i64,
    pub email: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub provider: Provider,
    pub auth_kind: AuthKind,
    pub mail_protocol: MailProtocol,
    pub username: String,
    /// HTTPS origin used to discover `/.well-known/jmap`.
    pub jmap_url: String,
    /// Selected JMAP Mail account id advertised by the Session resource.
    pub jmap_account_id: Option<String>,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub settings: AccountSettings,
}

/// Portable account connection metadata used by backup/restore. Credentials,
/// cached mail, and local database ids are intentionally not represented.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PortableAccountConfig {
    pub email: String,
    pub display_name: Option<String>,
    pub provider: Provider,
    pub auth_kind: AuthKind,
    #[serde(default)]
    pub mail_protocol: MailProtocol,
    pub username: String,
    #[serde(default)]
    pub jmap_url: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    #[serde(default)]
    pub settings: AccountSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Address {
    pub name: Option<String>,
    pub email: String,
}

/// A provider-authorized address that may appear in an outgoing From header.
/// Provider discovery is deliberately separate from the authenticated account
/// identity: aliases must never replace the login/synchronization address.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SenderIdentity {
    pub account_id: i64,
    pub email: String,
    pub display_name: Option<String>,
    pub reply_to_email: Option<String>,
    pub is_primary: bool,
    pub is_provider_default: bool,
    /// Gmail uses `accepted` / `pending`; provider-neutral primary identities
    /// are recorded as `accepted` as well.
    pub verification_status: String,
    pub last_synced_at: i64,
    pub source: SenderIdentitySource,
    /// Outcome of the most recent submission from this address.
    pub delivery_status: SenderDeliveryStatus,
    /// Server reply that rejected the most recent submission, if any.
    pub delivery_error: Option<String>,
}

/// Where a sender identity came from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum SenderIdentitySource {
    /// Mirrors the authenticated address or an authoritative provider
    /// endpoint (Gmail SendAs, JMAP Identity/get). Refreshes replace it.
    #[default]
    Provider,
    /// Declared by the user for a server that cannot list its permitted From
    /// addresses (plain SMTP, Microsoft). Refreshes keep it.
    Manual,
}

impl SenderIdentitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Manual => "manual",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "manual" => Self::Manual,
            _ => Self::Provider,
        }
    }
}

/// What the last real submission taught us about an address. SMTP has no
/// standard query for permitted senders, so this is the only evidence for
/// manual identities.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum SenderDeliveryStatus {
    #[default]
    Unknown,
    Confirmed,
    Rejected,
}

impl SenderDeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "confirmed" => Self::Confirmed,
            "rejected" => Self::Rejected,
            _ => Self::Unknown,
        }
    }
}

impl SenderIdentity {
    pub fn is_verified(&self) -> bool {
        self.is_primary || self.verification_status == "accepted"
    }

    /// RFC 8621 §6: an identity whose local part is exactly `*` permits any
    /// address at its domain. It is an authorization, not a sendable address.
    pub fn is_wildcard(&self) -> bool {
        self.email
            .split_once('@')
            .is_some_and(|(local, _)| local == "*")
    }

    /// Whether the identity can be offered as a concrete From address.
    pub fn is_selectable(&self) -> bool {
        self.is_verified() && !self.is_wildcard()
    }

    /// Whether this identity authorizes `email` as a From address, either
    /// exactly or through a wildcard domain.
    pub fn authorizes(&self, email: &str) -> bool {
        let email = email.trim();
        if self.email.eq_ignore_ascii_case(email) {
            return !self.is_wildcard();
        }
        let (Some((local, domain)), Some((candidate_local, candidate_domain))) =
            (self.email.rsplit_once('@'), email.rsplit_once('@'))
        else {
            return false;
        };
        local == "*"
            && !candidate_local.is_empty()
            && candidate_local != "*"
            && domain.eq_ignore_ascii_case(candidate_domain)
    }

    pub fn address(&self) -> Address {
        Address {
            name: self.display_name.clone(),
            email: self.email.clone(),
        }
    }

    pub fn reply_to(&self) -> Option<Address> {
        self.reply_to_email
            .as_deref()
            .map(str::trim)
            .filter(|email| !email.is_empty() && !email.eq_ignore_ascii_case(&self.email))
            .map(|email| Address {
                name: None,
                email: email.to_owned(),
            })
    }
}

/// A contact matched by search suggestions, with its interaction affinity
/// (send_count*3 + recv_count) so the UI can show how well-known it is.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactSuggestion {
    pub name: Option<String>,
    pub email: String,
    pub interactions: i64,
}

/// A complete address-book entry. Mail sync owns the interaction metadata;
/// the remaining fields can be edited directly from the contacts workspace.
/// The values of a contact beyond its first e-mail address, phone number and
/// postal address, and its photo. `photo` is only filled when a record is read
/// for one contact or comes from a card or Graph; lists carry `has_photo`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContactExtras {
    #[serde(default)]
    pub emails: Vec<String>,
    #[serde(default)]
    pub phones: Vec<String>,
    #[serde(default)]
    pub addresses: Vec<String>,
    /// What kind a phone number or postal address is: `home`, `work`,
    /// `mobile` (phones) or `other`, keyed `tel:<number>` / `adr:<address>`
    /// (the primary values too). Only values a source named a kind for.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub kinds: std::collections::BTreeMap<String, String>,
    #[serde(skip)]
    pub photo: Option<Vec<u8>>,
}

/// Largest contact photo kept locally or sent to a server.
pub const MAX_CONTACT_PHOTO_BYTES: usize = 512 * 1024;
/// Most extra values of one kind kept for a contact.
pub const MAX_CONTACT_EXTRAS: usize = 20;

impl ContactExtras {
    pub fn is_empty(&self) -> bool {
        self.emails.is_empty()
            && self.phones.is_empty()
            && self.addresses.is_empty()
            && self.kinds.is_empty()
            && self.photo.is_none()
    }

    /// The kind recorded for a phone number, if any.
    pub fn phone_kind(&self, number: &str) -> Option<&str> {
        self.kinds
            .get(&format!("tel:{}", number.trim()))
            .map(String::as_str)
    }

    /// The kind recorded for a postal address, if any.
    pub fn address_kind(&self, address: &str) -> Option<&str> {
        self.kinds
            .get(&format!("adr:{}", address.trim()))
            .map(String::as_str)
    }

    /// Record the kind of a phone number (`home`, `work`, `mobile`, `other`).
    pub fn set_phone_kind(&mut self, number: &str, kind: &str) {
        if !number.trim().is_empty() {
            self.kinds
                .insert(format!("tel:{}", number.trim()), kind.to_owned());
        }
    }

    /// Record the kind of a postal address (`home`, `work`, `other`).
    pub fn set_address_kind(&mut self, address: &str, kind: &str) {
        if !address.trim().is_empty() {
            self.kinds
                .insert(format!("adr:{}", address.trim()), kind.to_owned());
        }
    }

    /// The values a contact search should match: extra e-mails, phones and
    /// postal addresses.
    pub fn search_text(&self) -> String {
        self.emails
            .iter()
            .chain(&self.phones)
            .chain(&self.addresses)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Trim, drop empty and repeated values, and cap the counts.
    pub fn cleaned(&self, primary_email: &str) -> Self {
        fn clean(values: &[String], skip: &str) -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for value in values {
                let value = value.trim();
                if value.is_empty()
                    || value.eq_ignore_ascii_case(skip)
                    || out.iter().any(|seen| seen.eq_ignore_ascii_case(value))
                {
                    continue;
                }
                out.push(value.chars().take(512).collect());
                if out.len() >= MAX_CONTACT_EXTRAS {
                    break;
                }
            }
            out
        }
        Self {
            emails: clean(&self.emails, primary_email)
                .into_iter()
                .map(|email| email.to_lowercase())
                .collect(),
            phones: clean(&self.phones, ""),
            addresses: clean(&self.addresses, ""),
            kinds: self
                .kinds
                .iter()
                .filter(|(key, kind)| {
                    (key.starts_with("tel:") || key.starts_with("adr:"))
                        && key.len() <= 520
                        && matches!(kind.as_str(), "home" | "work" | "mobile" | "other")
                })
                .take(2 * MAX_CONTACT_EXTRAS + 2)
                .map(|(key, kind)| (key.clone(), kind.clone()))
                .collect(),
            photo: self
                .photo
                .clone()
                .filter(|photo| !photo.is_empty() && photo.len() <= MAX_CONTACT_PHOTO_BYTES),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContactRecord {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub phone: String,
    pub company: String,
    pub job_title: String,
    pub website: String,
    pub birthday: String,
    pub postal_address: String,
    pub notes: String,
    pub tags: String,
    pub is_favorite: bool,
    pub interactions: i64,
    pub last_interacted: Option<i64>,
    /// Accounts that discovered this contact through sent or received mail.
    #[serde(default)]
    pub account_ids: Vec<i64>,
    /// True for a saved address-book entry, whether managed locally or backed
    /// by CardDAV. False identifies a mail-derived suggestion.
    #[serde(default)]
    pub is_managed: bool,
    /// More e-mail addresses, phones and postal addresses, and the photo.
    #[serde(default)]
    pub extras: ContactExtras,
    /// True when a photo is stored (the bytes are read with the contact).
    #[serde(default)]
    pub has_photo: bool,
}

/// One bounded page for the contacts workspace. Counts are scalar metadata;
/// `records` never contains more than the requested page size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactRecordCursor {
    pub is_favorite: bool,
    pub sort_name: String,
    pub email: String,
    pub id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactRecordPage {
    pub records: Vec<ContactRecord>,
    pub next_cursor: Option<ContactRecordCursor>,
    /// Saved/manual and CardDAV-backed address-book entries.
    pub total_count: usize,
    pub favorite_count: usize,
    /// Mail-derived people that have not been promoted to the address book.
    pub suggestion_count: usize,
    pub account_counts: Vec<(i64, usize)>,
}

/// A CardDAV address-book collection discovered for one mail account.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AddressBook {
    pub id: i64,
    pub account_id: i64,
    pub url: String,
    pub display_name: Option<String>,
    pub read_only: bool,
    pub enabled: bool,
    pub is_default: bool,
    pub last_synced_at: Option<i64>,
}

/// Per-account CardDAV connection shown by account settings.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CardDavConnection {
    pub account_id: i64,
    pub base_url: String,
    pub username: String,
    pub enabled: bool,
    pub last_error: Option<String>,
}

// Deliberately no `Debug`: it would print the CardDAV app password.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectCardDavArgs {
    pub account_id: i64,
    pub url: String,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Inbox,
    Starred,
    Snoozed,
    Sent,
    Drafts,
    Done,
    Trash,
    Spam,
    All,
    /// Conversations linked to an open task.
    WithTasks,
    /// Conversations linked to an open Waiting-for task with no incoming
    /// message since the link was made.
    WaitingOnReply,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    pub id: i64,
    pub account_id: i64,
    pub account_email: String,
    /// Verified addresses owned by this account, including send-as aliases.
    pub account_addresses: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub participants: Vec<Address>,
    pub last_message_at: i64,
    pub message_count: i64,
    pub unread_count: i64,
    pub is_starred: bool,
    pub has_attachments: bool,
    pub has_replied: bool,
    /// Any message in the thread was marked high importance by its sender.
    pub is_important: bool,
    pub snoozed_until: Option<i64>,
    /// Ids of labels present on any message in the thread.
    pub labels: Vec<i64>,
    /// A message of the thread is only kept here: the server no longer has it.
    pub server_missing: bool,
}

/// Whether mail lists show conversations or each message on its own, like
/// JMAP's `Email/query` with and without `collapseThreads`. (Follows Flectar
/// Mail's `MailGrouping`.)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailGrouping {
    #[default]
    Conversations,
    Messages,
}

/// One message as a mail-list row, for lists that do not group messages into
/// conversations. Snooze and tab routing belong to the message's conversation.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSummary {
    pub id: i64,
    pub thread_id: i64,
    pub account_id: i64,
    pub account_email: String,
    /// Verified addresses owned by this account, including send-as aliases.
    pub account_addresses: Vec<String>,
    pub subject: String,
    pub snippet: String,
    pub from: Address,
    pub to: Vec<Address>,
    pub date: i64,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_draft: bool,
    pub is_outgoing: bool,
    pub has_attachments: bool,
    /// A sent reply refers to this message.
    pub has_replied: bool,
    /// The sender marked this message high importance.
    pub is_important: bool,
    /// When the message's conversation is snoozed until.
    pub snoozed_until: Option<i64>,
    pub labels: Vec<i64>,
    /// Only kept here: the server no longer has this message.
    pub server_missing: bool,
}

/// Stable keyset cursor for the message timeline (newest first); the message
/// id breaks ties between messages with the same date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageCursor {
    pub date: i64,
    pub message_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePage {
    pub messages: Vec<MessageSummary>,
    pub next_cursor: Option<MessageCursor>,
}

impl Settings {
    pub fn mail_grouping(&self) -> MailGrouping {
        if self.conversation_view {
            MailGrouping::Conversations
        } else {
            MailGrouping::Messages
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    pub id: i64,
    pub name: String,
    /// Hex swatch shown on chips, e.g. "#6b7280".
    pub color: String,
    /// IMAP keyword atom this label maps to on the server.
    pub keyword: String,
    pub position: i64,
    /// Owning account for a provider/account label. `None` means this is a
    /// local global label or an automatic category.
    #[serde(default)]
    pub owner_account_id: Option<i64>,
    /// System auto-category (Marketing/News/Social/Pitch): classified locally
    /// at sync time, never pushed to IMAP, not deletable.
    #[serde(default)]
    pub is_auto: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentMeta {
    pub id: i64,
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub is_inline: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageDetail {
    pub id: i64,
    pub thread_id: i64,
    pub account_id: i64,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub date: i64,
    pub is_read: bool,
    pub is_starred: bool,
    pub is_draft: bool,
    pub is_outgoing: bool,
    pub snippet: String,
    pub body_state: String,
    pub text_body: Option<String>,
    pub html_body: Option<String>,
    /// Local-only note appended by an AI automation. It is displayed after the
    /// immutable received body and is never written back to the IMAP message.
    pub automation_note: Option<String>,
    pub attachments: Vec<AttachmentMeta>,
    pub list_unsubscribe: Option<String>,
    /// Raw List-Unsubscribe-Post header; "List-Unsubscribe=One-Click" marks the
    /// HTTPS URI in `list_unsubscribe` as an RFC 8058 one-click endpoint.
    pub list_unsubscribe_post: Option<String>,
    /// Transmitting party (Sender:, Return-Path or DKIM d=) when its domain
    /// doesn't align with `from` - mailing lists, ESPs, spoofed From:.
    /// Email address or bare domain; the UI shows it as "via <domain>".
    pub via: Option<String>,
    /// Strongest trusted sender-authentication result available to the UI.
    pub sender_verification: SenderVerification,
    /// What the sender marked: 0 normal, 1 high, 2 low.
    pub importance: i64,
    /// Where to send a read receipt the sender asked for, only when the
    /// message may be answered with one (see `repo::messages::receipt_offer`).
    pub receipt_to: Option<String>,
    /// For a message the user sent: who has opened it, as far as read
    /// receipts that came back say (see `repo::returned_receipts`).
    pub returned_receipts: Vec<String>,
    /// Delivery state for a local draft that has been queued to send:
    /// `"queued"` while its send is still in flight, `"failed"` once a dispatch
    /// attempt errored (e.g. the account needs re-authentication, or SMTP
    /// rejected it). `None` for received mail and for drafts never sent. Lets the
    /// UI keep a failed send visible with an error instead of it silently
    /// reverting to a plain draft.
    pub send_state: Option<String>,
    /// The last delivery error when `send_state` is `"failed"`.
    pub send_error: Option<String>,
    /// Only kept here: the server no longer has this message.
    pub server_missing: bool,
}

/// What actually happened when the user asked to unsubscribe - the UI's toast
/// must only claim "unsubscribed" for outcomes that really completed.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum UnsubscribeOutcome {
    /// RFC 8058 one-click POST returned 2xx: the unsubscribe is done.
    OneClick,
    /// An unsubscribe request email was sent to the list's mailto: address.
    MailtoSent,
    /// No one-click endpoint (or the POST failed); the user must finish in the
    /// browser at this URL.
    #[serde(rename_all = "camelCase")]
    NeedsBrowser { url: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDetail {
    pub thread: ThreadSummary,
    pub messages: Vec<MessageDetail>,
}

/// Stable keyset cursor for the descending thread timeline. Timestamps alone
/// are not unique, so the thread id is the deterministic tie-breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadCursor {
    pub last_message_at: i64,
    pub thread_id: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPage {
    pub threads: Vec<ThreadSummary>,
    pub next_cursor: Option<ThreadCursor>,
}

/// Position in a chronological search. `last_match_at` is the newest matching
/// message in the thread, which can differ from the thread's last message.
/// Keep the relaxed-query choice so every page uses the same match semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchCursor {
    pub last_match_at: i64,
    pub thread_id: i64,
    pub relaxed: bool,
}

/// Position in a chronological message search. Keep the relaxed-query choice
/// so every page uses the same match semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageSearchCursor {
    pub position: MessageCursor,
    pub relaxed: bool,
}

/// One page of a search that lists each matching message on its own.
#[derive(Debug, Clone)]
pub struct MessageSearchPage {
    pub messages: Vec<MessageSummary>,
    pub next_cursor: Option<MessageSearchCursor>,
}

#[derive(Debug, Clone)]
pub struct SearchPage {
    pub threads: Vec<ThreadSummary>,
    pub next_cursor: Option<SearchCursor>,
}

// Deliberately no `Debug`: it would print the account password.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddPasswordAccountArgs {
    pub email: String,
    pub display_name: Option<String>,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub mail_protocol: MailProtocol,
    #[serde(default)]
    pub jmap_url: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    #[serde(default)]
    pub connection: MailConnectionSettings,
    /// Dedicated SMTP password; `None` or empty means "use `password`".
    #[serde(default)]
    pub smtp_password: Option<String>,
    /// Private key for `connection.client_certificate_pem`. It is stored in
    /// the credential store, never in the account settings.
    #[serde(default)]
    pub client_key_pem: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestResult {
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    MarkRead,
    MarkUnread,
    Star,
    Unstar,
    Archive,
    Unarchive,
    Trash,
    DeletePermanently,
    Spam,
    NotSpam,
    Move,
    Snooze,
    Unsnooze,
    AddLabel,
    RemoveLabel,
    Send,
}

impl ActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ActionKind::MarkRead => "mark_read",
            ActionKind::MarkUnread => "mark_unread",
            ActionKind::Star => "star",
            ActionKind::Unstar => "unstar",
            ActionKind::Archive => "archive",
            ActionKind::Unarchive => "unarchive",
            ActionKind::Trash => "trash",
            ActionKind::DeletePermanently => "delete_permanently",
            ActionKind::Spam => "spam",
            ActionKind::NotSpam => "not_spam",
            ActionKind::Move => "move",
            ActionKind::Snooze => "snooze",
            ActionKind::Unsnooze => "unsnooze",
            ActionKind::AddLabel => "add_label",
            ActionKind::RemoveLabel => "remove_label",
            ActionKind::Send => "send",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "mark_read" => ActionKind::MarkRead,
            "mark_unread" => ActionKind::MarkUnread,
            "star" => ActionKind::Star,
            "unstar" => ActionKind::Unstar,
            "archive" => ActionKind::Archive,
            "unarchive" => ActionKind::Unarchive,
            "trash" => ActionKind::Trash,
            "delete_permanently" => ActionKind::DeletePermanently,
            "spam" => ActionKind::Spam,
            "not_spam" => ActionKind::NotSpam,
            "move" => ActionKind::Move,
            "snooze" => ActionKind::Snooze,
            "unsnooze" => ActionKind::Unsnooze,
            "add_label" => ActionKind::AddLabel,
            "remove_label" => ActionKind::RemoveLabel,
            "send" => ActionKind::Send,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionParams {
    pub wake_at: Option<i64>,
    pub target_folder_id: Option<i64>,
    pub label_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformActionArgs {
    pub kind: ActionKind,
    pub thread_ids: Vec<i64>,
    #[serde(default)]
    pub params: Option<ActionParams>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionResult {
    pub action_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftAttachmentIn {
    pub file_path: String,
    pub filename: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDraftArgs {
    pub draft_id: Option<i64>,
    pub account_id: i64,
    /// Requested provider-authorized From identity. `None` resolves to the
    /// account's configured default sender (then the provider/primary default).
    #[serde(default)]
    pub from: Option<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub body_text: String,
    /// Rich body; goes out as text/html alongside the body_text fallback.
    #[serde(default)]
    pub body_html: Option<String>,
    pub mode: String,
    pub in_reply_to_message_id: Option<i64>,
    #[serde(default)]
    pub attachments: Vec<DraftAttachmentIn>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSendArgs {
    pub draft_id: i64,
    pub send_at: Option<i64>,
}

/// A message held for a later time (see `Core::list_scheduled_sends`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledSend {
    pub action_id: i64,
    pub draft_id: i64,
    pub subject: String,
    pub to: String,
    pub send_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSendResult {
    pub action_id: i64,
    pub draft_id: i64,
    pub dispatch_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    pub id: i64,
    pub name: String,
    pub shortcut: Option<String>,
    pub subject: Option<String>,
    pub body_text: String,
    pub usage_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitRuleQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senders: Option<Vec<String>>,
    /// Never match threads from these addresses/domains, even when every
    /// positive criterion holds. Exclusions alone never make a rule match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_senders: Option<Vec<String>>,
    /// Match a recipient (To or Cc) address/domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipients: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_contains: Option<Vec<String>>,
    /// Match threads carrying any of these user (non-auto) label ids. Lets an
    /// AI-applied label like "INVOICE" route mail into a tab even when the
    /// subject holds no keyword.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_automated: Option<bool>,
    /// Match threads that have (true) or lack (false) an attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_attachment: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitRule {
    pub id: i64,
    pub name: String,
    pub position: i64,
    pub query: SplitRuleQuery,
    /// Where matching mail is routed. `None` = the rule is its own tab (legacy,
    /// route key `"split:<id>"`); otherwise a route key: `"important"`,
    /// `"other"`, or `"label:<id>"` to drop matches into an existing tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderInfo {
    pub id: i64,
    pub account_id: i64,
    /// Stable local id of the parent mailbox. `None` means a top-level mailbox
    /// or an older cached row whose hierarchy has not been rediscovered yet.
    pub parent_id: Option<i64>,
    /// Unicode name suitable for display. `imap_name` remains the exact remote
    /// identifier used in SELECT and other protocol commands.
    pub display_name: String,
    pub is_jmap: bool,
    pub imap_name: String,
    /// IMAP hierarchy delimiter (e.g. "/" or "."), for nesting user folders.
    pub delimiter: Option<String>,
    pub role: Option<String>,
    /// False for IMAP hierarchy containers advertised with `\\Noselect` and
    /// other provider mailboxes intentionally excluded from message sync.
    pub selectable: bool,
    pub can_create_children: bool,
    pub can_rename: bool,
    pub can_delete: bool,
}

/// One folder in the list where the person chooses what to sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderSyncChoice {
    pub folder_id: i64,
    pub name: String,
    pub synced: bool,
    /// The Inbox, Sent and Drafts: always synced, no switch.
    pub always: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncBackgroundProgress {
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub account_id: i64,
    pub state: String,
    pub foreground_phase: String,
    pub background: Option<SyncBackgroundProgress>,
}

/// Structured action parsed by AI from a natural-language palette query.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiIntent {
    /// "create_event" | "compose" | "search" | "go_to" | "none"
    pub kind: String,
    pub summary: Option<String>,
    pub location: Option<String>,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    pub all_day: Option<bool>,
    pub to: Option<Vec<String>>,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub query: Option<String>,
    pub view: Option<String>,
}

/// One chronological beat of a thread: who acted, and what they did.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TimelineEntry {
    /// The person who acted ("Ana Moreau", or "You" for the account owner).
    #[serde(default)]
    pub actor: String,
    /// A terse, past-tense description of what they said or did.
    #[serde(default)]
    pub event: String,
}

/// A concrete dated item found in a thread that the user may choose to add to
/// their calendar. ISO-8601 strings preserve any timezone stated by the mail.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AiCalendarSuggestion {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// A structured, sidebar-ready read of a whole thread: how it unfolded, what
/// matters, what the user must do next, and a ready-to-send draft reply.
/// (Distinct from [`ThreadSummary`], which is a thread-list *row*.)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AiThreadSummary {
    /// Chronological beats, oldest first.
    #[serde(default)]
    pub timeline: Vec<TimelineEntry>,
    /// The essential facts and decisions, as short bullet lines.
    #[serde(default)]
    pub key_points: Vec<String>,
    /// The single next thing the user should do, or `None` if nothing is owed.
    #[serde(default)]
    pub next_action: Option<String>,
    /// A short draft reply the user could send, or `None` if no reply is needed.
    #[serde(default)]
    pub proposed_reply: Option<String>,
    /// A reliable, explicitly dated event/deadline the user may add after review.
    #[serde(default)]
    pub calendar_suggestion: Option<AiCalendarSuggestion>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiUsageDay {
    pub date: String,
    pub total_tokens: i64,
    pub requests: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiUsageStats {
    pub total_tokens: i64,
    pub total_requests: i64,
    pub today_tokens: i64,
    pub yesterday_tokens: i64,
    pub last_7_days_tokens: i64,
    pub last_30_days_tokens: i64,
    pub days: Vec<AiUsageDay>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailActivityDay {
    pub date: String,
    pub sent: i64,
    pub received: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailStats {
    pub total_sent: i64,
    pub total_received: i64,
    pub today_sent: i64,
    pub today_received: i64,
    pub last_7_days_sent: i64,
    pub last_7_days_received: i64,
    pub last_30_days_sent: i64,
    pub last_30_days_received: i64,
    pub days: Vec<EmailActivityDay>,
}

/// Exact unread badge counts for split tabs and sidebar rows.
/// Map keys are stringified ids (JSON object keys must be strings).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnreadCounts {
    pub inbox: i64,
    pub important: i64,
    pub other: i64,
    pub splits: std::collections::HashMap<String, i64>,
    pub labels: std::collections::HashMap<String, i64>,
    /// "starred" | "snoozed" | "drafts" (drafts counts all drafts, not unread)
    pub views: std::collections::HashMap<String, i64>,
}

/// The badges rendered by the native mailbox sidebar for one account.
/// Inbox and Starred count unread threads; Drafts counts all draft threads.
/// Keeping this projection small lets the native shell refresh every account
/// with one grouped SQLite query after a mail mutation.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MailboxBadgeCounts {
    pub account_id: i64,
    pub inbox: i64,
    pub starred: i64,
    pub drafts: i64,
}

/// One deterministic action attached to an AI-matched automation. `value` is
/// a route key, label id, or local annotation text depending on `kind`.
/// What a filter condition looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterField {
    From,
    To,
    Cc,
    Subject,
    /// Message size in kilobytes; use `Greater` or `Less`.
    Size,
    /// Whether the message has attachments; use `Yes` or `No`.
    HasAttachment,
    /// Whether it carries mailing-list headers; use `Yes` or `No`.
    ListMail,
    /// Any header, named by `FilterCondition::name`; text comparisons. Needs
    /// the original message.
    Header,
    /// The plain-text body; text comparisons.
    Body,
    /// Days since the message's date; use `Greater` (older) or `Less` (newer).
    Age,
    /// Whether the message is read; use `Yes` or `No`.
    Read,
    /// Whether the message is starred; use `Yes` or `No`.
    Starred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Contains,
    NotContains,
    Equals,
    StartsWith,
    EndsWith,
    Regex,
    Greater,
    Less,
    Yes,
    No,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterCondition {
    pub field: FilterField,
    pub op: FilterOp,
    #[serde(default)]
    pub value: String,
    /// The header looked at by a `Header` condition (without the colon).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// `kind` is one of `mark_read`, `mark_unread`, `star`, `archive`, `spam`,
/// `trash`, `move` (value: a folder name), `add_label` (value: a label name),
/// `copy` (value: a folder name; IMAP accounts), `forward` (value: an address;
/// the message goes along as an attachment) or `run_command` (value: a shell
/// command, with `%f` the path of a temporary copy of the message).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterAction {
    pub kind: String,
    #[serde(default)]
    pub value: String,
}

/// A mail filter: when its conditions match an incoming message, its actions
/// are applied to the message's conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterRule {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// All conditions must match (true) or any one of them (false).
    #[serde(default = "default_true")]
    pub match_all: bool,
    pub conditions: Vec<FilterCondition>,
    pub actions: Vec<FilterAction>,
    /// Later rules are skipped for a message once this rule matched it.
    #[serde(default)]
    pub stop: bool,
}

/// A user-defined command run on the open message, like the "Actions" of
/// other desktop mail clients. In `command`, `%f` is replaced by the path of a
/// temporary copy of the message and `%%` by a percent sign. The subject and
/// sender are passed in the environment, never spliced into the command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MessageAction {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiAutomationAction {
    pub kind: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiAutomationRule {
    pub id: String,
    pub name: String,
    /// The user's original natural-language request. `instruction` is the
    /// planner's normalized match condition used at classification time.
    #[serde(default)]
    pub source_prompt: String,
    pub instruction: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub actions: Vec<AiAutomationAction>,
}

/// Safe, structured interpretation of a natural-language automation request.
/// The AI proposes this shape, then the core validates every action and target
/// against the local allow-list before returning it to the UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct AiAutomationPlan {
    pub supported: bool,
    pub name: String,
    pub instruction: String,
    pub actions: Vec<AiAutomationAction>,
    pub summary: String,
    pub issues: Vec<String>,
}

/// User-selected foundation colors for both OS color schemes. Strings keep
/// this persistence model independent from the UI toolkit and make exported
/// settings human-readable. The desktop shell validates them before use.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct CustomTheme {
    pub light_primary: String,
    pub light_page_background: String,
    pub light_surface: String,
    pub light_text: String,
    pub light_border: String,
    pub dark_primary: String,
    pub dark_page_background: String,
    pub dark_surface: String,
    pub dark_text: String,
    pub dark_border: String,
}

impl Default for CustomTheme {
    fn default() -> Self {
        Self {
            light_primary: "#0969DA".into(),
            light_page_background: "#F2F2F0".into(),
            light_surface: "#FFFFFF".into(),
            light_text: "#202120".into(),
            light_border: "#D9D9D6".into(),
            dark_primary: "#0969DA".into(),
            dark_page_background: "#111213".into(),
            dark_surface: "#18191A".into(),
            dark_text: "#F3F3F2".into(),
            dark_border: "#3A3B3C".into(),
        }
    }
}

/// A local, user-owned grouping for connected mail accounts.
///
/// Profiles organize account provenance in Rustmail only. They never map
/// to a provider object and therefore cannot mutate remote mailboxes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailProfile {
    pub id: String,
    pub name: String,
    pub color: String,
    #[serde(default)]
    pub account_ids: Vec<i64>,
}

/// The reading surface follows the application unless explicitly overridden.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageAppearance {
    #[default]
    System,
    Light,
    Dark,
}

impl MessageAppearance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub theme: String,
    #[serde(default)]
    pub message_appearance: MessageAppearance,
    /// Named application palette: "default" | "teal" | "green" | "purple" | "custom".
    #[serde(default = "default_theme_preset")]
    pub theme_preset: String,
    #[serde(default)]
    pub custom_theme: CustomTheme,
    /// Show sender identity images in the mail list and reading pane.
    /// Existing settings blobs predate this option, so avatars remain visible
    /// unless the user explicitly turns them off.
    #[serde(default = "default_true")]
    pub show_avatars: bool,
    /// Group the mail list into collapsible local-date sections.
    #[serde(default = "default_true")]
    pub group_mail_by_date: bool,
    /// Workspace presentation: "default" keeps lists and details side by
    /// side, while "minimal" navigates between those shared surfaces.
    /// `mailLayout` was the short-lived original key before Contacts shared
    /// the preference; accept it so development builds upgrade cleanly.
    #[serde(default = "default_workspace_layout", alias = "mailLayout")]
    pub workspace_layout: String,
    /// Shared logical-pixel width of the mail, contacts, and files list pane.
    /// The established layout width remains the default and hard minimum.
    #[serde(default = "default_workspace_list_pane_width")]
    pub workspace_list_pane_width: i64,
    /// Minutes without input before an encrypted profile locks; 0 is never.
    #[serde(default)]
    pub lock_after_minutes: u32,
    /// Desktop window frame: "system" keeps the platform title bar, while
    /// "integrated" draws the title bar and window controls in the app.
    #[serde(default = "default_window_frame")]
    pub window_frame: String,
    /// Render mailbox and folder icons with a single neutral color instead of
    /// the default semantic palette.
    #[serde(default)]
    pub monochrome_sidebar_icons: bool,
    /// Flip the vertical mouse-wheel and touchpad scroll direction in the
    /// whole window, for devices whose own setting cannot be changed.
    #[serde(default)]
    pub reverse_scroll: bool,
    /// How dates are written in the list and reader: `"system"` (what the
    /// operating system's locale uses), `"mdy"` (Dec 7, 2026), `"dmy"`
    /// (7 Dec 2026) or `"ymd"` (2026-12-07).
    #[serde(default = "default_date_order")]
    pub date_order: String,
    /// Show times on a 12-hour clock (3:05 PM) instead of 24-hour (15:05).
    /// Older than `clock_format`: read only while that is `"system"`, so a
    /// 12-hour clock chosen before it existed is kept.
    #[serde(default)]
    pub clock_12h: bool,
    /// The clock: `"system"` (the locale's), `"24h"` or `"12h"`.
    #[serde(default = "default_clock_format")]
    pub clock_format: String,
    /// Group replies with the messages they answer. Off lists, opens and
    /// acts on each message on its own.
    #[serde(default = "default_true")]
    pub conversation_view: bool,
    /// Underline misspelled words in the message being written, using the
    /// Hunspell dictionaries installed on the computer. Nothing happens when
    /// there are none.
    #[serde(default = "default_true")]
    pub spelling_enabled: bool,
    /// Languages to check spelling in, as dictionary names separated by commas
    /// (`en_US, de_DE`); empty follows the system's languages.
    #[serde(default)]
    pub spelling_languages: String,
    /// Send every message as plain text only, without the HTML part the
    /// composer's formatting makes. Drafts keep their formatting.
    #[serde(default)]
    pub send_plain_text: bool,
    /// Empty every account's trash when the app is quit.
    #[serde(default)]
    pub empty_trash_on_exit: bool,
    /// Width and height the separate composer window was left at.
    #[serde(default)]
    pub composer_window_size: Option<(u32, u32)>,
    /// The same for a message opened in its own window.
    #[serde(default)]
    pub message_window_size: Option<(u32, u32)>,
    /// Turn off the interface's animations and transitions.
    #[serde(default)]
    pub reduce_motion: bool,
    /// Interface text size: `"system"` follows the desktop's font size; the
    /// others are `"pt8"`, `"pt9"`, `"medium"` (11 pt), `"large"` (12 pt),
    /// `"pt13"` and `"pt14"`, the sizes the layout test checks.
    #[serde(default = "default_text_size")]
    pub text_size: String,
    /// Dropping mail on a Local folders account's folder moves it there (the
    /// original goes to Trash once the copy is filed) instead of copying it.
    #[serde(default)]
    pub cross_account_drop_moves: bool,
    /// UI language: "system" follows the OS locale, otherwise a code like "en".
    #[serde(default = "default_language")]
    pub language: String,
    /// First day shown in calendar week and month views: "sunday" | "monday".
    #[serde(default = "default_calendar_week_start")]
    pub calendar_week_start: String,
    pub undo_send_seconds: i64,
    /// The composer's starting "If no reply in" choice for a task mail:
    /// 0 four days, 1 two days, 2 one week, 3 never.
    #[serde(default)]
    pub task_follow_up_default: i64,
    /// Whether "Archive email once the task exists" starts ticked.
    #[serde(default)]
    pub task_archive_on_create: bool,
    /// Display menu: leave the completed tasks off the board.
    #[serde(default)]
    pub task_hide_completed: bool,
    /// Display menu: cards show only the title and the due date.
    #[serde(default)]
    pub task_compact_cards: bool,
    /// Display menu: a flat list shows as a table instead of cards.
    #[serde(default)]
    pub task_table_view: bool,
    /// Widths in pixels of the task table's status, due, priority, context
    /// and assignee columns; empty (or not five values) = the defaults.
    #[serde(default)]
    pub task_table_widths: Vec<i32>,
    /// Calendars left out of the Tasks timeline's events lane (row ids; 0 is
    /// the local calendar).
    #[serde(default)]
    pub task_timeline_hidden_calendars: Vec<i64>,
    /// Name of the project "New task from email" starts with; empty = the first project.
    #[serde(default)]
    pub task_default_project: String,
    /// Name of the context it starts with; empty = no context.
    #[serde(default)]
    pub task_default_context: String,
    /// The "Add to" column it starts with: inbox, next, waiting or scheduled (empty = inbox).
    #[serde(default)]
    pub task_default_status: String,
    /// Columns a new project starts with: "full" or "simple" (empty = full).
    #[serde(default)]
    pub task_project_columns: String,
    /// Task limit given to the Next actions column of a project created in the
    /// Tasks view: 0 = none, otherwise 3, 5 or 10.
    #[serde(default)]
    pub task_default_wip_limit: i64,
    /// Calendar the "Block time in Calendar" choice of "New task from email"
    /// starts with, as `<account id>:<calendar id>`; empty = the local calendar
    /// (also used when that calendar is gone, disabled or read-only).
    #[serde(default)]
    pub task_default_calendar: String,
    /// Activity entries within this many minutes share one display group; 0 disables grouping.
    #[serde(default)]
    pub task_activity_group_minutes: u32,
    /// Key that opens "New task from email" with Ctrl+Shift: "" = K, "t", or
    /// "off".
    #[serde(default)]
    pub task_shortcut: String,
    #[serde(default)]
    pub load_remote_images: bool,
    /// Open and copy links without their tracking parameters.
    #[serde(default = "enabled_by_default")]
    pub clean_links: bool,
    /// Ask before sending to a recipient that looks wrong.
    #[serde(default = "enabled_by_default")]
    pub send_guard: bool,
    /// Mark unread conversations as read when the user opens them.
    #[serde(default = "default_true")]
    pub mark_read_on_open: bool,
    /// Seconds a message must stay open before it is marked read (0 = at
    /// once). Opening another message first cancels it.
    #[serde(default)]
    pub mark_read_delay_seconds: u32,
    /// Mail list rows with three lines and a large avatar instead of one
    /// compact line (Settings > Preferences).
    #[serde(default)]
    pub mail_list_comfortable: bool,
    /// Master switch for the Qubes OS features below; off changes nothing.
    #[serde(default)]
    pub qubes_features: bool,
    /// Outgoing mail sessions do not name this computer (the qube).
    #[serde(default)]
    pub qubes_neutral_hello: bool,
    /// Web links of a message: 0 this qube's browser, 1 another qube.
    #[serde(default)]
    pub qubes_link_mode: u8,
    /// The qube for links; empty means a new disposable.
    #[serde(default)]
    pub qubes_link_qube: String,
    /// Leave out EXIF and other hidden details of pictures that are sent.
    #[serde(default)]
    pub qubes_strip_metadata: bool,
    /// Remove a copied sign-in link from the clipboard after 30 seconds.
    #[serde(default)]
    pub qubes_clear_clipboard: bool,
    /// Seconds before that happens (15, 30, 60 or 120; anything else means 30).
    #[serde(default)]
    pub qubes_clipboard_seconds: u32,
    /// Per-site choices for web links: `bank.example=banking; news.example=here`.
    #[serde(default)]
    pub qubes_link_rules: String,
    /// Trust profiles by sender: `bob@example.org=work; bank.example=banking;
    /// unknown=@dispvm`. They decide where links and attachments of that
    /// sender's messages open.
    #[serde(default)]
    pub qubes_sender_rules: String,
    /// The vault qube that keeps passwords and tokens (empty: this qube's own
    /// keychain). Used only while the master switch is on.
    #[serde(default)]
    pub qubes_vault_qube: String,
    /// Tor-friendly mode (for a Whonix workstation or any Tor setup): remote
    /// content in messages stays off whatever the other choices say.
    #[serde(default)]
    pub qubes_tor_mode: bool,
    /// Preview attachments only after converting them in a disposable.
    #[serde(default)]
    pub qubes_preview_disposable: bool,
    /// Mail lists show the oldest mail first instead of the newest.
    #[serde(default)]
    pub mail_oldest_first: bool,
    /// Width in logical pixels of the mail folder sidebar; 0 is the default.
    #[serde(default)]
    pub mail_sidebar_width: u32,
    /// Where "Open" sends an attachment: 0 the system's program for its type,
    /// 1 another Qubes OS qube (`qvm-open-in-vm`).
    #[serde(default)]
    pub attachment_open_mode: u8,
    /// The qube for mode 1; empty means a new disposable qube.
    #[serde(default)]
    pub attachment_open_qube: String,
    /// Per-file-type choices for "Open", like `pdf=@dispvm:viewer; png=system`.
    #[serde(default)]
    pub attachment_open_rules: String,
    /// Key server for OpenPGP lookups (`hkps://host`); empty is the default.
    #[serde(default)]
    pub gpg_keyserver: String,
    /// Roundness of the shared controls: 0 standard, 1 square, 2 round.
    #[serde(default)]
    pub corner_style: u8,
    /// Do not show the sender's read-receipt requests in the reader.
    #[serde(default)]
    pub hide_read_receipt_requests: bool,
    /// Mark a whole folder or list as read without asking first.
    #[serde(default)]
    pub skip_mark_all_read_question: bool,
    /// Links to large files kept on the person's Nextcloud or ownCloud server
    /// (the composer's "Share a large file as a link"): days until a link
    /// stops working (0 = never), and whether it gets a password.
    #[serde(default = "default_share_link_days")]
    pub share_link_expiry_days: u32,
    #[serde(default = "default_true")]
    pub share_link_password: bool,
    /// Work offline: Microsoft 365 accounts make no network request; changes
    /// wait in the action queue and contact edits stay marked until the switch
    /// is turned off. Off by default.
    #[serde(default)]
    pub work_offline: bool,
    /// The local MCP server for AI agents (read-only). Off by default.
    #[serde(default)]
    pub mcp_enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub mcp_port: u16,
    /// What agents may read; nothing without a grant.
    #[serde(default)]
    pub mcp_grants: Vec<McpGrant>,
    #[serde(default = "default_ai_base_url")]
    pub ai_base_url: String,
    /// Per-tier model ids, all sharing `ai_base_url` and the stored API key.
    #[serde(default = "default_ai_model")]
    pub ai_model_instant: String,
    #[serde(default = "default_ai_model")]
    pub ai_model_cheap: String,
    #[serde(default = "default_ai_model")]
    pub ai_model_intelligent: String,
    /// Which tier each AI scenario uses: "instant" | "cheap" | "intelligent".
    #[serde(default = "default_tier_intelligent")]
    pub ai_tier_ask: String,
    #[serde(default = "default_tier_intelligent")]
    pub ai_tier_draft: String,
    #[serde(default = "default_tier_instant")]
    pub ai_tier_summarize: String,
    #[serde(default = "default_tier_cheap")]
    pub ai_tier_voice: String,
    /// OAuth app registrations supplied by the user. These intentionally
    /// override the RUSTMAIL_*_DESKTOP_CLIENT_ID values bundled by a release.
    #[serde(default)]
    pub google_client_id: String,
    #[serde(default)]
    pub google_client_secret: String,
    #[serde(default)]
    pub ms_client_id: String,
    /// Only for Web-type Entra registrations; public (desktop) clients must
    /// leave this empty or Microsoft rejects the token request.
    #[serde(default)]
    pub ms_client_secret: String,
    /// Proxy for sign-ins that start before an account exists (`http://host:port`
    /// or `socks5://host:port`, no login). Empty: connect directly.
    #[serde(default)]
    pub sign_in_proxy: String,
    /// Proxy for traffic that belongs to no account (AI, file storage, sender
    /// icons, remote images, link previews, unsubscribe); same form as
    /// `sign_in_proxy`, empty = direct. Loopback always stays direct.
    #[serde(default)]
    pub network_proxy: String,
    /// Login name for that proxy (the password is in the credential store).
    #[serde(default)]
    pub network_proxy_username: String,
    /// Semantic-search embedding backend: "local" | "off". Local runs a small
    /// model on-device; off disables vector indexing (keyword search only).
    #[serde(default = "default_embedding_backend")]
    pub embedding_backend: String,
    /// Registry key of the local embedding model (see `embed::registry`).
    #[serde(default = "default_embedding_model")]
    pub embedding_model: String,
    /// When true, AI drafts are written in the user's learned voice.
    #[serde(default)]
    pub voice_drafting: bool,
    /// Distilled style profile learned from the user's sent mail (plain text).
    #[serde(default)]
    pub voice_profile: String,
    /// When the voice profile was last learned (ms epoch; 0 = never).
    #[serde(default)]
    pub voice_learned_at: i64,
    /// Minutes before a meeting to fire a desktop reminder; 0 disables.
    #[serde(default = "default_notify_lead")]
    pub meeting_notify_lead_minutes: i64,
    /// Desktop notification on new mail.
    #[serde(default = "default_true")]
    pub notifications_enabled: bool,
    /// Foreground provider refresh cadence in minutes. Push-capable providers
    /// may still deliver mail sooner; this controls the periodic backstop.
    #[serde(default = "default_sync_interval_minutes")]
    pub sync_interval_minutes: i64,
    /// Play a sound on new mail and when sending.
    #[serde(default = "default_true")]
    pub sound_enabled: bool,
    /// Keep the process running in the system tray when the main window is
    /// closed. Disabled by default so close retains normal desktop semantics.
    #[serde(default)]
    pub close_to_tray: bool,
    /// After archiving from a conversation, open the next thread (vs. back to list).
    #[serde(default = "default_true")]
    pub auto_advance: bool,
    /// After selecting a thread with `x`, move the cursor to the next row. Off
    /// makes `x` toggle in place (Gmail-style), leaving the cursor put.
    #[serde(default = "default_true")]
    pub select_advance: bool,
    /// Automatic Marketing/News/Social/Pitch categorization at sync time.
    #[serde(default = "default_true")]
    pub auto_labels_enabled: bool,
    /// When true, mail that no routing rule catches is sorted into a category by
    /// the AI classifier (using `ai_category_prompt`) instead of the built-in
    /// heuristic. Off, or with no API key, falls back to the heuristic.
    #[serde(default)]
    pub ai_categorize: bool,
    /// Natural-language description of the categories, fed to the AI classifier.
    /// Empty uses a built-in default prompt.
    #[serde(default)]
    pub ai_category_prompt: String,
    /// Compound workflows matched by the AI. The model only returns rule ids;
    /// every mailbox mutation comes from this explicit, user-owned allow-list.
    #[serde(default)]
    pub ai_automation_rules: Vec<AiAutomationRule>,
    /// User-defined commands that can be run on the open message.
    #[serde(default)]
    pub message_actions: Vec<MessageAction>,
    /// Filter rules applied to incoming mail, in order.
    #[serde(default)]
    pub filter_rules: Vec<FilterRule>,
    /// Command that opens a file in the user's editor for composing; `%f` is
    /// the file. Empty disables the external-editor button.
    #[serde(default)]
    pub external_editor_command: String,
    /// Which model tier the AI classifier uses: "instant" | "cheap" | "intelligent".
    #[serde(default = "default_tier_instant")]
    pub ai_tier_categorize: String,
    /// Group the thread list under date headers (Today / Yesterday / …).
    #[serde(default = "default_true")]
    pub group_by_date: bool,
    /// When true, compose "To" autocomplete suggests contacts from every account;
    /// off (default) scopes suggestions to the account you're sending from.
    #[serde(default)]
    pub contact_suggest_all_accounts: bool,
    /// Learn addresses from messages the user sends so they can be offered as
    /// compose suggestions. These remain local suggestions until explicitly
    /// promoted to the address book.
    #[serde(default = "default_true")]
    pub collect_outgoing_contacts: bool,
    /// Learn human senders from received mail. Off by default because inboxes
    /// contain newsletters, receipts, and unsolicited mail that should not
    /// silently become part of the user's people data.
    #[serde(default)]
    pub collect_incoming_contacts: bool,
    /// Include locally learned people alongside saved contacts in compose and
    /// contact-aware search suggestions.
    #[serde(default = "default_true")]
    pub suggest_learned_contacts: bool,
    /// Show the unread count on the app icon (macOS Dock badge).
    #[serde(default = "default_true")]
    pub dock_badge_enabled: bool,
    /// Which count the badge shows: "inbox" (all unread) | "important".
    #[serde(default = "default_badge_source")]
    pub dock_badge_source: String,
    /// Which incoming mail raises a desktop notification: "important" (mail that
    /// lands in the Important tab, the default and historical behavior), "all"
    /// (every incoming inbox message), or "tabs" (only the tabs named in
    /// `notification_tabs`). The master `notifications_enabled` toggle gates all
    /// three.
    #[serde(default = "default_notification_scope")]
    pub notification_scope: String,
    /// Route keys whose mail notifies when `notification_scope` is "tabs":
    /// "important", "other", "split:<id>", or "label:<id>" (the same keys stored
    /// in `threads.routed_tab`).
    #[serde(default)]
    pub notification_tabs: Vec<String>,
    /// Rich signatures. An account may own several; the composer picks one by
    /// mode via `signature_defaults` (or a manual override).
    #[serde(default)]
    pub signature_list: Vec<Signature>,
    /// Which signature each account defaults to, keyed by stringified account id.
    #[serde(default)]
    pub signature_defaults: std::collections::HashMap<String, SignatureDefaults>,
    /// Cc and Bcc added to every message written from an account, by account id.
    #[serde(default)]
    pub auto_recipients: std::collections::HashMap<String, AutoRecipients>,
    /// Per-account theme override ("snow" | "carbon" | "system"), keyed by
    /// stringified account id. Missing = follow the global `theme`.
    #[serde(default)]
    pub account_themes: std::collections::HashMap<String, String>,
    /// Show which account each mail-list row belongs to with a color marker.
    #[serde(default)]
    pub show_account_badges: bool,
    /// Per-account marker color (hex), keyed by stringified account id.
    /// Missing = the UI derives a stable hue from the address.
    #[serde(default)]
    pub account_colors: std::collections::HashMap<String, String>,
    /// Short name shown on inbox rows, keyed by stringified account id.
    /// Missing = display name, else the address local part.
    #[serde(default)]
    pub account_short_names: std::collections::HashMap<String, String>,
    /// Optional local groups such as Personal and Work. An account may belong
    /// to at most one profile; provider state is never affected.
    #[serde(default)]
    pub mail_profiles: Vec<MailProfile>,
}

/// An account's automatic replies (out of office), as its server keeps them.
/// Adapted from Flectar Mail's design.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoReply {
    pub enabled: bool,
    pub subject: String,
    pub text: String,
    /// When replies start and end, in milliseconds since the epoch; mail that
    /// arrives before or after gets none.
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    /// Reply only to people in the sender's address book (Gmail, Microsoft 365).
    #[serde(default)]
    pub contacts_only: bool,
    /// Reply only to people in the account's own domain (Gmail, Sieve).
    #[serde(default)]
    pub domain_only: bool,
}

impl AutoReply {
    /// Whether replies go out at `now`, or will once their first day comes.
    pub fn on_at(&self, now: i64) -> bool {
        self.enabled && self.ends_at.is_none_or(|ends_at| ends_at > now)
    }
}

/// A named, rich-HTML signature belonging to one account.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Signature {
    pub id: String,
    pub account_id: i64,
    pub name: String,
    /// Rich body (sanitized HTML; same markup the composer emits). Used when
    /// `source` is `Text`; otherwise it is empty.
    pub html: String,
    /// Where the signature text comes from when a message is composed.
    #[serde(default)]
    pub source: SignatureSource,
    /// The file path or shell command for `File` and `Command` sources.
    #[serde(default)]
    pub source_value: String,
    /// A picture sent with the signature, as a `data:image/...;base64,...`
    /// address (up to 256 KB of picture). Empty for none. It is embedded, never
    /// fetched, so a signature cannot make a request when a message is written.
    #[serde(default)]
    pub picture: String,
}

/// Signature origin. `File` re-reads a text file and `Command` runs a shell
/// command each time a message is composed, like other desktop mail clients,
/// so a rotating quote or generated footer stays current.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureSource {
    #[default]
    Text,
    File,
    Command,
}

impl SignatureSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::File => "file",
            Self::Command => "command",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(Self::Text),
            "file" => Some(Self::File),
            "command" => Some(Self::Command),
            _ => None,
        }
    }
}

/// Per-account default signature choice, Gmail-style: one for new mail, one for
/// replies/forwards. `None` means "no signature".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureDefaults {
    #[serde(default)]
    pub new_id: Option<String>,
    #[serde(default)]
    pub reply_id: Option<String>,
}

/// Address lists as typed into the composer's Cc and Bcc fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRecipients {
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub bcc: String,
}

fn default_text_size() -> String {
    "system".into()
}

fn default_date_order() -> String {
    "system".into()
}

fn default_clock_format() -> String {
    "system".into()
}

fn default_share_link_days() -> u32 {
    14
}

fn default_true() -> bool {
    true
}

fn default_notify_lead() -> i64 {
    10
}

fn default_sync_interval_minutes() -> i64 {
    5
}

fn default_embedding_backend() -> String {
    "local".into()
}
fn default_embedding_model() -> String {
    crate::embed::DEFAULT_MODEL.into()
}
fn default_language() -> String {
    "system".into()
}
fn default_calendar_week_start() -> String {
    "monday".into()
}
fn default_mcp_port() -> u16 {
    47600
}

/// What one account shares with agents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpGrant {
    pub account_id: i64,
    /// Folder names (as shown, or the server's name) the agent may read;
    /// empty = every folder of the account.
    #[serde(default)]
    pub folders: Vec<String>,
}

fn default_ai_base_url() -> String {
    crate::ai::DEFAULT_BASE_URL.into()
}
fn default_ai_model() -> String {
    crate::ai::DEFAULT_MODEL.into()
}
fn default_tier_intelligent() -> String {
    "intelligent".into()
}
fn default_tier_instant() -> String {
    "instant".into()
}
fn default_tier_cheap() -> String {
    "cheap".into()
}
fn default_badge_source() -> String {
    "inbox".into()
}
fn default_notification_scope() -> String {
    "important".into()
}
fn default_workspace_layout() -> String {
    "default".into()
}
pub const MIN_WORKSPACE_LIST_PANE_WIDTH: i64 = 390;
pub const MAX_WORKSPACE_LIST_PANE_WIDTH: i64 = 8192;

fn default_workspace_list_pane_width() -> i64 {
    MIN_WORKSPACE_LIST_PANE_WIDTH
}

pub fn normalized_workspace_list_pane_width(width: i64) -> i64 {
    width.clamp(MIN_WORKSPACE_LIST_PANE_WIDTH, MAX_WORKSPACE_LIST_PANE_WIDTH)
}

fn default_window_frame() -> String {
    "system".into()
}

/// Unknown values, including those written by newer versions, fall back to
/// the platform frame so a window can never start without any controls.
pub fn normalized_window_frame(frame: &str) -> &'static str {
    match frame {
        "integrated" => "integrated",
        _ => "system",
    }
}

/// Presentation preferences read before the main window is first shown.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StartupPresentation {
    pub workspace_list_pane_width: Option<i64>,
    pub window_frame: Option<String>,
    /// Whether a background launch may stay in the system tray without
    /// first showing the window.
    pub close_to_tray: bool,
}
fn default_theme_preset() -> String {
    "default".into()
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: "system".into(),
            message_appearance: MessageAppearance::default(),
            theme_preset: default_theme_preset(),
            custom_theme: CustomTheme::default(),
            show_avatars: true,
            group_mail_by_date: true,
            workspace_layout: default_workspace_layout(),
            workspace_list_pane_width: default_workspace_list_pane_width(),
            lock_after_minutes: 0,
            window_frame: default_window_frame(),
            monochrome_sidebar_icons: false,
            reverse_scroll: false,
            conversation_view: true,
            spelling_enabled: true,
            spelling_languages: String::new(),
            send_plain_text: false,
            empty_trash_on_exit: false,
            composer_window_size: None,
            message_window_size: None,
            reduce_motion: false,
            text_size: default_text_size(),
            date_order: default_date_order(),
            clock_12h: false,
            clock_format: default_clock_format(),
            cross_account_drop_moves: false,
            language: "system".into(),
            calendar_week_start: default_calendar_week_start(),
            undo_send_seconds: 10,
            task_follow_up_default: 0,
            task_archive_on_create: false,
            task_hide_completed: false,
            task_compact_cards: false,
            task_table_view: false,
            task_table_widths: Vec::new(),
            task_timeline_hidden_calendars: Vec::new(),
            task_default_project: String::new(),
            task_default_context: String::new(),
            task_default_status: String::new(),
            task_project_columns: String::new(),
            task_default_wip_limit: 0,
            task_default_calendar: String::new(),
            task_activity_group_minutes: 0,
            task_shortcut: String::new(),
            load_remote_images: false,
            clean_links: true,
            send_guard: true,
            mark_read_on_open: true,
            mark_read_delay_seconds: 0,
            mail_list_comfortable: false,
            mail_sidebar_width: 0,
            mail_oldest_first: false,
            qubes_features: false,
            qubes_neutral_hello: false,
            qubes_link_mode: 0,
            qubes_link_qube: String::new(),
            qubes_vault_qube: String::new(),
            qubes_tor_mode: false,
            qubes_preview_disposable: false,
            qubes_strip_metadata: false,
            qubes_clear_clipboard: false,
            qubes_clipboard_seconds: 30,
            qubes_link_rules: String::new(),
            qubes_sender_rules: String::new(),
            attachment_open_mode: 0,
            attachment_open_qube: String::new(),
            gpg_keyserver: String::new(),
            attachment_open_rules: String::new(),
            corner_style: 0,
            hide_read_receipt_requests: false,
            skip_mark_all_read_question: false,
            share_link_expiry_days: default_share_link_days(),
            share_link_password: true,
            work_offline: false,
            mcp_enabled: false,
            mcp_port: default_mcp_port(),
            mcp_grants: Vec::new(),
            ai_base_url: default_ai_base_url(),
            ai_model_instant: default_ai_model(),
            ai_model_cheap: default_ai_model(),
            ai_model_intelligent: default_ai_model(),
            ai_tier_ask: default_tier_intelligent(),
            ai_tier_draft: default_tier_intelligent(),
            ai_tier_summarize: default_tier_instant(),
            ai_tier_voice: default_tier_cheap(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            ms_client_id: String::new(),
            ms_client_secret: String::new(),
            sign_in_proxy: String::new(),
            network_proxy: String::new(),
            network_proxy_username: String::new(),
            embedding_backend: default_embedding_backend(),
            embedding_model: default_embedding_model(),
            voice_drafting: false,
            voice_profile: String::new(),
            voice_learned_at: 0,
            meeting_notify_lead_minutes: 10,
            notifications_enabled: true,
            sync_interval_minutes: default_sync_interval_minutes(),
            sound_enabled: true,
            close_to_tray: false,
            auto_advance: true,
            select_advance: true,
            auto_labels_enabled: true,
            ai_categorize: false,
            ai_category_prompt: String::new(),
            ai_automation_rules: Vec::new(),
            message_actions: Vec::new(),
            filter_rules: Vec::new(),
            external_editor_command: String::new(),
            ai_tier_categorize: default_tier_instant(),
            group_by_date: true,
            contact_suggest_all_accounts: false,
            collect_outgoing_contacts: true,
            collect_incoming_contacts: false,
            suggest_learned_contacts: true,
            dock_badge_enabled: true,
            dock_badge_source: default_badge_source(),
            notification_scope: default_notification_scope(),
            notification_tabs: Vec::new(),
            signature_list: Vec::new(),
            signature_defaults: std::collections::HashMap::new(),
            auto_recipients: std::collections::HashMap::new(),
            account_themes: std::collections::HashMap::new(),
            show_account_badges: false,
            account_colors: std::collections::HashMap::new(),
            account_short_names: std::collections::HashMap::new(),
            mail_profiles: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddingStatus {
    /// Whether the local embedding backend is enabled.
    pub enabled: bool,
    /// Active model registry key.
    pub model: String,
    /// Messages with a cached body (embedding candidates).
    pub total: i64,
    /// Messages embedded for the active model.
    pub embedded: i64,
    /// Messages queued for embedding.
    pub pending: i64,
    /// Whether the model is loaded and the index is serving.
    pub ready: bool,
}

/// One retrieved source behind a RAG answer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskCitation {
    pub message_id: i64,
    pub thread_id: i64,
    pub subject: String,
    pub from: String,
    pub date: i64,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskResult {
    pub answer: String,
    pub citations: Vec<AskCitation>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiStatus {
    pub configured: bool,
    pub model_instant: String,
    pub model_cheap: String,
    pub model_intelligent: String,
    pub base_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEvent {
    pub id: i64,
    pub account_id: i64,
    pub message_id: Option<i64>,
    pub summary: Option<String>,
    pub location: Option<String>,
    pub organizer: Option<String>,
    pub description: Option<String>,
    pub attendees: Vec<EventAttendee>,
    pub join_url: Option<String>,
    /// Our response to the invite: ACCEPTED | TENTATIVE | DECLINED.
    pub rsvp_status: Option<String>,
    /// Created in Rustmail (vs. parsed from an incoming invite).
    pub is_local: bool,
    /// CalDAV collection this event syncs with; None = local-only.
    pub calendar_id: Option<i64>,
    /// Raw RRULE when the event repeats (UI badges "repeats").
    pub rrule: Option<String>,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub all_day: bool,
    pub status: Option<String>,
    pub method: Option<String>,
    /// Reminder before the start in minutes: None = the app's default lead
    /// time, Some(0) = no reminder.
    pub reminder_minutes: Option<i64>,
}

/// A discovered CalDAV calendar collection.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Calendar {
    pub id: i64,
    pub account_id: i64,
    pub url: String,
    pub display_name: Option<String>,
    pub color: Option<String>,
    pub read_only: bool,
    pub enabled: bool,
    pub is_default: bool,
    pub last_synced_at: Option<i64>,
}

/// Per-account calendar-provider connection shown in account settings.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarConnection {
    pub account_id: i64,
    /// google | microsoft | generic
    pub kind: String,
    pub base_url: String,
    pub username: String,
    pub enabled: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventAttendee {
    pub email: String,
    pub name: Option<String>,
    /// NEEDS-ACTION | ACCEPTED | TENTATIVE | DECLINED
    pub partstat: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateEventArgs {
    pub account_id: i64,
    /// Target calendar collection; None = account's default (or local-only).
    #[serde(default)]
    pub calendar_id: Option<i64>,
    pub summary: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub join_url: Option<String>,
    pub starts_at: i64,
    pub ends_at: i64,
    #[serde(default)]
    pub all_day: bool,
    /// Invites are emailed (ICS METHOD:REQUEST) to every attendee.
    #[serde(default)]
    pub attendees: Vec<Address>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RsvpEventArgs {
    pub event_id: i64,
    /// accepted | tentative | declined
    pub response: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEventArgs {
    pub event_id: i64,
    pub summary: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub join_url: Option<String>,
    pub starts_at: i64,
    pub ends_at: i64,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub attendees: Vec<Address>,
    /// Email an updated REQUEST ICS to attendees (organizer only).
    #[serde(default = "default_true")]
    pub notify: bool,
}

// Deliberately no `Debug`: it would print the CalDAV app password.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectCalendarArgs {
    pub account_id: i64,
    /// "google" | "generic"
    pub kind: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

/// Standard IMAP folder roles.
pub mod roles {
    pub const INBOX: &str = "inbox";
    pub const ARCHIVE: &str = "archive";
    pub const SENT: &str = "sent";
    pub const DRAFTS: &str = "drafts";
    pub const TRASH: &str = "trash";
    pub const SPAM: &str = "spam";
    pub const ALL: &str = "all";
    pub const SNOOZED: &str = "snoozed";
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_kind_string_roundtrip() {
        let kinds = [
            ActionKind::MarkRead,
            ActionKind::MarkUnread,
            ActionKind::Star,
            ActionKind::Unstar,
            ActionKind::Archive,
            ActionKind::Unarchive,
            ActionKind::Trash,
            ActionKind::DeletePermanently,
            ActionKind::Spam,
            ActionKind::NotSpam,
            ActionKind::Move,
            ActionKind::Snooze,
            ActionKind::Unsnooze,
            ActionKind::AddLabel,
            ActionKind::RemoveLabel,
        ];
        for k in kinds {
            assert_eq!(ActionKind::parse(k.as_str()), Some(k), "roundtrip {k:?}");
        }
        assert_eq!(ActionKind::parse("bogus"), None);
    }

    #[test]
    fn provider_string_roundtrip() {
        for p in [Provider::Imap, Provider::Gmail, Provider::Microsoft] {
            assert_eq!(Provider::from_storage(p.as_str()), p);
        }
    }

    #[test]
    fn mail_protocol_roundtrip_defaults_unknown_storage_to_imap() {
        for protocol in [
            MailProtocol::Imap,
            MailProtocol::Jmap,
            MailProtocol::Local,
            MailProtocol::News,
            MailProtocol::Pop3,
            MailProtocol::Exchange,
        ] {
            assert_eq!(MailProtocol::from_storage(protocol.as_str()), protocol);
        }
        assert_eq!(MailProtocol::from_storage("future"), MailProtocol::Imap);
    }

    #[test]
    fn settings_serde_defaults_for_new_fields() {
        let s: Settings = serde_json::from_str(
            r#"{"theme":"snow","undoSendSeconds":5,"loadRemoteImages":false}"#,
        )
        .unwrap();
        assert!(s.notifications_enabled);
        assert!(s.auto_advance);
        assert!(s.auto_labels_enabled);
        assert!(s.signature_list.is_empty());
        assert_eq!(s.ai_base_url, crate::ai::DEFAULT_BASE_URL);
        assert!(s.show_avatars);
        assert_eq!(s.message_appearance, MessageAppearance::System);
        assert!(s.group_mail_by_date);
        assert_eq!(s.workspace_layout, "default");
        assert_eq!(s.workspace_list_pane_width, MIN_WORKSPACE_LIST_PANE_WIDTH);
    }

    #[test]
    fn workspace_layout_accepts_legacy_mail_layout_key() {
        let settings: Settings = serde_json::from_str(
            r#"{"theme":"system","undoSendSeconds":10,"mailLayout":"minimal"}"#,
        )
        .unwrap();
        assert_eq!(settings.workspace_layout, "minimal");

        let serialized = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(serialized["workspaceLayout"], "default");
        assert_eq!(serialized["groupMailByDate"], true);
        assert_eq!(
            serialized["workspaceListPaneWidth"],
            MIN_WORKSPACE_LIST_PANE_WIDTH
        );
        assert!(serialized.get("mailLayout").is_none());
    }

    #[test]
    fn workspace_list_pane_width_is_bounded() {
        assert_eq!(
            normalized_workspace_list_pane_width(120),
            MIN_WORKSPACE_LIST_PANE_WIDTH
        );
        assert_eq!(normalized_workspace_list_pane_width(640), 640);
        assert_eq!(
            normalized_workspace_list_pane_width(i64::MAX),
            MAX_WORKSPACE_LIST_PANE_WIDTH
        );
    }
}

#[cfg(test)]
mod certificate_policy_tests {
    use super::*;

    #[test]
    fn certificate_verification_is_on_unless_explicitly_disabled() {
        assert!(!MailConnectionSettings::default().accept_invalid_certs);
        let old: MailConnectionSettings =
            serde_json::from_str(r#"{"imapSecurity":"tls"}"#).unwrap();
        assert!(
            !old.accept_invalid_certs,
            "old settings must never disable verification"
        );
        let json = serde_json::to_string(&MailConnectionSettings {
            accept_invalid_certs: true,
            ..Default::default()
        })
        .unwrap();
        assert!(json.contains("\"acceptInvalidCerts\":true"));
    }
}
