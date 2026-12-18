//! `rustmail vault-service`: the vault side of the credential service (ROADMAP
//! Q2). Qubes starts it for each request to `rustmail.Credential+<operation>`;
//! it reads the request from stdin, answers once on stdout and exits, before any
//! window or database opens. dom0's policy decides who may call it.

use std::io::{Read, Write};

/// Runs the service when the program was started as `rustmail vault-service`
/// and returns its exit code.
pub fn run_vault_service_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("vault-service")) {
        return None;
    }
    let Some(file) = rustmail_core::accounts::secrets::vault::vault_file() else {
        eprintln!("The vault has no home folder to keep its secrets in.");
        return Some(1);
    };
    // The operation is the service argument and the caller is named by dom0.
    let operation = std::env::var("QREXEC_SERVICE_ARGUMENT").unwrap_or_default();
    let remote = std::env::var("QREXEC_REMOTE_DOMAIN").unwrap_or_default();
    let mut body = Vec::new();
    if std::io::stdin()
        .take(64 * 1024 + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        return Some(1);
    }
    let answer = rustmail_core::accounts::secrets::vault::serve(&operation, &remote, &body, &file);
    let mut out = std::io::stdout();
    if out.write_all(&answer).and_then(|()| out.flush()).is_err() {
        return Some(1);
    }
    Some(0)
}
