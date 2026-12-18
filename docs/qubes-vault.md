# Passwords in a vault qube (Qubes OS)

Written from the code, not from a run in Qubes OS. Nothing here was tried in a
real Qubes system; Qubes service and policy details that are not from the
Qubes documentation are marked "from memory".

## What it does
With **Settings > Preferences > Qubes OS features > Vault qube for passwords**
set, every password and token Rustmail stores or reads goes to that qube over
the qrexec service `rustmail.Credential`. The mail qube keeps none of them in
its keychain. A secret that was loaded stays in memory for 5 minutes, so one
approval covers a sync cycle. If the vault does not answer, the mail already
downloaded stays readable, and signing in to a server fails with a message
that names the vault.

It protects the stored secrets, not the live session: a compromised mail qube
can still use a secret while the vault is answering.

## Set up
1. Install Rustmail in the vault qube. It does not need network access.
2. In the vault qube, create the executable file `/etc/qubes-rpc/rustmail.Credential`
   (for a qube based on a template, put it in the template or in
   `/usr/local/etc/qubes-rpc/`; from memory) with exactly:
   ```
   #!/bin/sh
   exec rustmail vault-service
   ```
   It runs nothing else, takes no input into the command line and reads its
   request from standard input.
3. In dom0, add a policy line per operation (Settings > "Check Qubes setup"
   prints them for your qube names). Start with `ask`:
   ```
   rustmail.Credential +get        mail vault ask
   rustmail.Credential +set        mail vault ask
   rustmail.Credential +delete     mail vault ask
   rustmail.Credential +delete_all mail vault ask
   rustmail.Credential +probe      mail vault ask
   ```
   Once it works you can change `+get` and `+set` to `allow` for this one
   pair of qubes. Never allow it for every qube.
4. In Rustmail enter the vault's name, press Save, then **Test the vault**.
5. Optional: **Copy saved passwords to the vault** copies what the keychain
   of this qube holds. Nothing is deleted; remove the old copies yourself once
   everything works.

## What the vault keeps
`~/.local/share/rustmail-vault/vault.json` (mode 600, folder mode 700), a
JSON map from `<calling qube>/<account>/<slot>` to the secret. Each calling
qube has its own part (dom0 sets `QREXEC_REMOTE_DOMAIN`, which the caller cannot
forge). The file is not encrypted; the protection is the separate qube. Back
it up like any secret.

## Limits
- The vault file is plain JSON; a stolen vault qube disk gives up the secrets.
- Prompts: with `ask` every operation asks; a first sync after a restart may
  show several.
- A vault chosen in Settings applies at once; the choice is also remembered in
  `qubes-vault.txt` in the data folder so the first secret read at start goes
  to the vault.
- Not run in Qubes OS. The service file location and the policy line syntax
  (`+argument`) are from memory of the Qubes 4.1 documentation: compare them
  with your system.
