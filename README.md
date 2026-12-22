<div align="center">
  <img src="resources/app-icon/rustmail-masked.png" width="88" alt="Rustmail logo">
  <h1>Rustmail</h1>
  <p>A desktop workspace for mail, calendars, contacts, and tasks.</p>
  <p>
    <a href="https://github.com/btey/rustmail/releases">Downloads</a> ·
    <a href="https://github.com/btey/rustmail/issues">Report an issue</a> ·
    <a href="CONTRIBUTING.md">Contribute</a> ·
    <a href="ROADMAP.md">Roadmap</a>
  </p>
</div>

Rustmail is an independent, local-first email client built with Rust and Slint.
It brings multiple accounts and productivity tools into one desktop application
without requiring a Rustmail-hosted backend. The project is in development;
features and compatibility vary by provider, and some integrations have only
been exercised against test servers. See the [roadmap](ROADMAP.md) for detailed
status and limitations.

## Mail and accounts

- Connect IMAP/SMTP, POP3, JMAP, Gmail, Microsoft 365 through Microsoft Graph,
  or Exchange ActiveSync accounts. Local Maildir, mbox and MH folders and NNTP
  newsgroups are also supported. Provider capabilities differ.
- Work with a unified inbox, conversation threads, folders, search, tabs, account
  profiles and color markers. Downloaded data remains available locally.
- Organize incoming mail with ordered filters; use templates, signatures,
  external editors and user-defined actions. Filters and actions have
  backend-specific limitations described in the roadmap.
- Configure connection security, account-specific settings, folder mappings,
  and proxies. Passwords and tokens use the system credential store.

POP3, local mail and news integrations have primarily been tested with
fixtures or fake servers. Exchange Online and ActiveSync are under active
development; not all operations have been verified against real servers.
Gmail and Outlook OAuth sign-in may require your own app registration;
Exchange Online offers additional sign-in and client settings. See
[Sign-in settings](#sign-in-settings) and the roadmap.

## Calendar, contacts, files and tasks

- Use calendars and contacts alongside mail, including CalDAV and CardDAV
  accounts and supported Google and Microsoft integrations.
- Browse supported JMAP/WebDAV files and mail attachments, keep files offline,
  and preview PDFs, images and text.
- Manage tasks locally with projects, board and list views, due dates,
  checklists and links to mail and calendar events. Tasks can be created from
  mail, and messages can be sent and linked from a task.
- Optionally sync supported task fields with CalDAV, Microsoft To Do or Google
  Tasks. These integrations have field and conflict limitations and have been
  tested against fake servers rather than live services. Consult the roadmap
  before relying on them for existing task data.

## Privacy and security

Remote images are blocked by default. HTML email is rendered with
[Blitz](https://github.com/DioxusLabs/blitz), a Rust HTML/CSS renderer, rather
than a WebView; scripts in email are not executed. Rendering complex email is
still experimental and some messages may not display correctly.

On desktop, OpenPGP/MIME, inline OpenPGP and S/MIME use installed GnuPG tools.
Signing and encryption are configurable per account. S/MIME has important
limitations: revocation checks are disabled, the signer's email is not compared
with the From address, and encrypted-only messages have no integrity protection.
See the [privacy section of the roadmap](ROADMAP.md#phase-4-privacy--todo)
for details before relying on these features.

Optional AI features use a user-configured provider and are off by default.
An opt-in, read-only local MCP server is available for agent access.

## Make it yours

Choose full or minimal desktop layouts, light or dark themes, color palettes,
account profiles and keyboard shortcuts. Settings also provide local storage
information, database snapshots and account/preferences backups. Credentials
are not included in account backups; sign in again after restoring.

## Get Rustmail

Rustmail is **pre-release software**, not yet stable. Download available
preview builds from [GitHub Releases](https://github.com/btey/rustmail/releases).
Linux packages, Windows builds and macOS builds are published as available;
check each release for its supported architectures and package formats.
Windows previews may be unsigned and macOS previews may be unnotarized.

### Sign-in settings

Google and Microsoft OAuth availability depends on the client credentials
configured in the build. Use **Sign-in settings** on the welcome screen to
provide your own registration when required. For Exchange Online, tenant
policy and the selected client and permissions can also affect sign-in.
Rustmail does not provide its own hosted mail service.

### Build from source

Install the [Rust toolchain](https://rustup.rs/) (Rust 1.96 or newer) and the
platform dependencies required by the project, then run:

```bash
cargo run --bin rustmail
```

For development, use a throwaway profile rather than real accounts. See
[CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md) for development
and verification guidance.

## Project

Rustmail targets Linux first, with Windows and macOS desktop builds also
maintained. It is open source under [AGPL-3.0-only](LICENSE). See
[LICENSING.md](LICENSING.md), [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
and [CONTRIBUTING.md](CONTRIBUTING.md). The [roadmap](ROADMAP.md) records
planned work and known limits.

Rustmail originated as a fork of [Flectar Mail](https://github.com/flectar/mail);
it is not produced, sponsored or supported by Flectar.
