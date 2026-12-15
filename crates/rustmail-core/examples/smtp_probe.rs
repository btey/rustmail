//! Sends `.eml` files through the real send path (`smtp::send_raw`) to a plain
//! SMTP server on this computer, so another program's server can show what
//! arrives: `cargo run -p rustmail-core --example smtp_probe -- <port> <file>...`
//! Plain SMTP without login; for tests only.
use rustmail_core::models::{
    AccountConfig, AccountSettings, AuthKind, ConnectionSecurity, MailConnectionSettings,
    MailProtocol, Provider, SmtpAuthMethod,
};
use rustmail_core::smtp::{SmtpAuth, send_raw};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().expect("port").parse().expect("port number");
    let config = AccountConfig {
        id: 1,
        email: "anne@example.org".into(),
        display_name: None,
        avatar_url: None,
        provider: Provider::Imap,
        auth_kind: AuthKind::Password,
        mail_protocol: MailProtocol::Imap,
        username: "anne".into(),
        jmap_url: String::new(),
        jmap_account_id: None,
        imap_host: "127.0.0.1".into(),
        imap_port: 993,
        smtp_host: "127.0.0.1".into(),
        smtp_port: port,
        settings: AccountSettings {
            connection: MailConnectionSettings {
                smtp_security: ConnectionSecurity::None,
                smtp_auth: SmtpAuthMethod::None,
                ..Default::default()
            },
            ..Default::default()
        },
    };
    for path in args {
        let raw = std::fs::read(&path).expect("message file");
        let result = send_raw(
            &config,
            &SmtpAuth::Password(String::new()),
            "anne@example.org",
            &["zoe@example.org".to_owned()],
            &raw,
        )
        .await;
        println!(
            "{path}: {}",
            if result.is_ok() {
                "sent".to_owned()
            } else {
                format!("{result:?}")
            }
        );
    }
}
