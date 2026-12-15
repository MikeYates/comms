# Comms

Comms is a Mac-only email client with a Rust GPUI interface and Rust mail and storage code. It connects to generic IMAP + SMTP servers using settings supplied by the user. Provider-specific Gmail, Hotmail/Outlook.com, and other provider integrations are out of scope. JMAP is planned but is not implemented yet.

## Current functionality

- Manage multiple IMAP + SMTP accounts in Settings. Add and edit flows check both server logins over verified TLS; account deletion removes local mail data but leaves Keychain password entries untouched, and never deletes server mail.
- Choose IMAP + SMTP or JMAP in the add-account flow. JMAP setup is visibly unavailable until its protocol support is implemented.
- Select `INBOX` and cache the latest 50 message headers in SQLite. The inbox has no older/newer footer controls.
- Store account passwords in macOS Keychain; keep account settings, message metadata, and cached message bodies in SQLite.
- Sync an account from Settings → Accounts. Cached inbox headers load immediately from SQLite. Comms also syncs all connected IMAP accounts in the background while it is open, at the interval selected in Settings → General. The interval defaults to five minutes, with one, 15, and 30 minute options. Each background cycle refreshes headers and prefetches recent message bodies across accounts, up to the global 25-message cap.
- Keep up to 25 recent message bodies in a global SQLite LRU cache. The cache stores both the plain-text and sanitized HTML versions, and opening an uncached older message adds it while evicting the least recently used body. Messages over the 1 MiB fetch limit and messages with no readable body are skipped.
- Render sanitized HTML messages with Blitz's Rust HTML/CSS engine into bounded image tiles in the reader. Scripts, active HTML, remote images, fonts, and stylesheets are blocked; safe inline CID images are embedded locally. Plain text remains available from the reader controls and is used if HTML rendering fails.
- Show Feather's animated Loader icon while an uncached message body is being fetched.
- Settings opens a modal with General and Accounts. General controls the background sync interval. The left sidebar has a right-aligned settings icon; the Inbox header and top sync control are removed.
- Compose a text-only message in the New Mail modal and send it through the saved SMTP account. No attachments, drafts, Cc, or Bcc yet.
- Use Feather's MIT-licensed line icons. The source SVGs and license are in `assets/feather/`.

## Build and launch

Requires macOS and Rust. From the workspace root, package the release build:

```sh
./comms/scripts/package_macos.sh
```

Open `comms/target/release/Comms.app` from Finder. Launching the executable directly with `cargo run` is not the supported macOS launch path; the application bundle gives GPUI the normal Launch Services context it expects.

## Local data

- SQLite database: `~/Library/Application Support/Comms/mail.sqlite3`
- Passwords: macOS Keychain, service `com.openbot.comms`
- Inbox cache: the latest 50 headers per account, plus up to 25 most recently used message bodies across accounts (up to 1 MiB per fetched message). Cached HTML is sanitized before storage. Bodies are stored locally in SQLite with restricted file permissions, but are not encrypted by Comms. Account deletion clears that account's headers and body cache; attachments are not stored or displayed.
- Background checks run only while Comms is open. They refresh headers for every saved account on the chosen interval and share the global 25-body cache across accounts. Comms does not run while closed.

No performance comparison has been measured yet. See [the implementation plan](../COMMS-PLAN.md) for the measurement gate and deferred work.
