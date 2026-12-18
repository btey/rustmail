# Trying the Qubes OS features in a real Qubes OS

ROADMAP Phase 16, item Q12. Everything below was written from the Qubes
documentation and from memory; **none of it has been run in a real Qubes OS**.
Each step says what should happen. Write down every step that does not, with
the exact text on screen, and fix the code or the ROADMAP note.

Use a throwaway profile (see the `run-app` skill) in a new app qube, with a
test mail account. Do not use real mail.

## 0. Before you start
- App qube `mail-test` (not a template, not a disposable), network qube attached.
- A second app qube `viewer` and a disposable template.
- dom0 policy lines come from Settings > Preferences > Qubes OS features >
  "Check Qubes setup". Copy them into `/etc/qubes/policy.d/30-user.policy` in
  dom0 and change `ask` only when you mean to.

## 1. The card and the switch
1. Settings > Preferences shows the "Qubes OS features" card only in a qube.
   Outside Qubes (or with `RUSTMAIL_QUBES=off`) it is not there.
2. "This qube: <name> · App qube" matches `hostname` and the qube's type; Settings > About shows the same name
   after the version.
3. With the master switch off, nothing below does anything.
4. Detach the network qube (qube settings, Networking: none), restart the app:
   the card and the setup check say that no network is attached.
5. In a template qube and in a disposable the card says what that means.
   (`qubesdb-read /qubes-vm-type` must print `AppVM`, `TemplateVM`,
   `StandaloneVM` or `DispVM`; if the key name is wrong, the notice never shows.)
6. In a Whonix workstation the card mentions Tor. (The marker files are
   `/usr/share/anon-ws-base-files/workstation` and
   `/usr/share/anon-gw-base-files/gateway`; check they exist.)

## 2. Mail traffic
1. "Hide this qube's name when sending": send a message to yourself and read the
   raw source. The SMTP greeting in the server log is `[127.0.0.1]`, not the qube
   name; the `Message-ID` has the sender's domain.
2. No `X-Mailer` or `User-Agent` header in the sent message.

## 3. Links (qvm-open-in-vm)
1. "Another qube" with an empty name: a link opens in a new disposable.
2. A named qube: the link opens there; the dom0 prompt names `mail-test` and `viewer`.
3. A rule `site.example=viewer; other.example=here`: each site goes where the
   rule says; `here` uses this qube's browser.
4. A link that is not http(s) never reaches the command.

## 4. Attachments
1. PDF with "Preview attachments in a disposable": the preview shows the
   converted pages (`qvm-convert-pdf`), the original is not opened here.
2. "Send to qube…" on an attachment: `qvm-copy` asks in dom0; the file arrives in
   `~/QubesIncoming/mail-test/` of the target.
3. Rules per type (`pdf=viewer; png=system`) open in the named qube.

## 5. Files from other qubes
0. The message menu's "Send to qube…" hands the whole message (`message-<id>.eml`)
   to `qvm-copy`; dom0 asks; the file arrives in the other qube's
   `~/QubesIncoming/mail-test/` and opens in a mail program.
1. In `viewer`, `qvm-copy` a `.vcf` file to `mail-test`. "Import contacts from
   other qubes" adds the contacts and says how many; a second click adds none.
2. "Import mail files" and "Import contacts" open their picker in `~/QubesIncoming`.
3. Put a symbolic link, a folder, a file over 10 MB and a `.txt` there: none of
   them is imported.

## 6. What leaves the qube
1. "Remove hidden details from pictures I send": attach a JPEG with GPS (from a
   phone), a PNG with text chunks, a WebP and a GIF. Save the sent copy (Sent
   folder, export) and run `exiftool` on it: no GPS, camera, time or comment.
   Open each picture: it looks the same.
2. A PDF made by Word or LibreOffice: `exiftool` shows no Author, Creator,
   Producer or dates after sending; the file still opens and has the same pages.
3. A JPEG with data appended after its end: the appended data is gone.
4. A `.docx`, `.xlsx` and `.odt` made by Word or LibreOffice: after sending, the
   file still opens and its text is the same, but File > Properties shows no
   author, company or dates. An SVG saved from Inkscape has no `<metadata>`.
   Also a TIFF and an MP4 or MOV with GPS: `exiftool` shows no GPS or make, and
   the video still plays.
   Also an MP3, WAV, FLAC, Ogg Vorbis and Opus file with title and artist, a
   WebM or MKV file with tags, and an RTF file with author and title: after
   sending, `exiftool` (or `mediainfo`) shows no title, artist or author, and
   each file still plays or opens in a real player. Also a `.tar` and a
   `.tar.gz` made by `tar czf` (`tar tvf` then shows owner root and no real
   times; `gzip -l` and `gunzip -t` still work), an AIFF, an MP4 (`ffprobe`
   shows no creation time) and a `.docx` with photos (the photos show no EXIF). Opus and WebM are the ones
   most likely to be refused by a strict player; report any that is.
5. A Google account's picture and the sender icons do not load until
   "Load remote images" is on.

## 7. Clipboard
1. "Clear what I copy from the app": copy the sign-in link, wait the chosen
   time: the clipboard is empty. Copy something else first: it is left alone.
2. Close the window before the time is up: the link is gone from the clipboard.
3. A clipboard manager that keeps a history still has a copy (known limit).

## 8. Split GPG 2
Follow the Split GPG items of the setup check: backend qube with the secret
keys, client qube with the `split-gpg2-client` service, `qubes.Gpg2` policy.
Sign and decrypt a message; the backend asks for each operation. Transfer the
public keys with "Save public keys for client qubes" and the QubesIncoming import.

## 9. What to report
For each numbered step: works, works with a difference (say which), or fails
(text on screen, `journalctl`/dom0 log lines). Then update the Q-items in
ROADMAP.md: move what works from "unverified" to "verified on Qubes R4.x".

## Added in round 132
- Preview a PNG, JPEG and GIF attachment with "Preview attachments in a disposable" on: a disposable starts (`qvm-convert-img`), a picture appears, and nothing else was decoded here. A broken picture shows "nothing is shown".
- Copy a sign-in code from the Exchange form with "Clear what I copy from the app" on: after the chosen time the clipboard is empty again, unless you copied something else meanwhile.
- Put an `.ics` file, an `.eml` file and an `.mbox` file in `~/QubesIncoming/<qube>/`: "Import calendar files from other qubes" adds the events once (a second click adds none), "Import mail files from other qubes" files the messages into the Local folders Inbox.

## Added in round 133
- Vault: follow `docs/qubes-vault.md`. In the mail qube choose the vault qube, Save, press "Test the vault": dom0 asks once, then the status line says the vault answered. Add an account with a password: the keychain of the mail qube gets nothing (`secret-tool search service rustmail` finds none), `~/.local/share/rustmail-vault/vault.json` in the vault has a `mail/<id>/password` entry and mode 600.
- Restart the app: the account signs in again (dom0 may ask again). Shut the vault qube down and restart: mail already downloaded is readable, and the account shows that the vault did not answer.
- "Copy saved passwords to the vault" on a profile that already had accounts: the count shown matches the number of passwords; the old keychain entries are still there.
- Tor-friendly mode on a Whonix workstation: open a message with remote images; they do not load, and the "load images" choices say they are off.
- `scripts/qubes-open-account.sh ann@example.org` in dom0 starts Rustmail in the qube listed for it.
