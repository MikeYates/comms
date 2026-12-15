use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const INBOX_PAGE_SIZE: usize = 50;
pub const MESSAGE_BODY_CACHE_CAPACITY: i64 = 25;
pub const DEFAULT_SYNC_INTERVAL_MINUTES: u32 = 5;
pub const SYNC_INTERVAL_OPTIONS_MINUTES: [u32; 4] = [1, 5, 15, 30];
const MESSAGE_BODY_CACHE_MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct AccountSettings {
    pub id: String,
    pub display_name: String,
    pub email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub smtp_username: String,
}

#[derive(Clone, Debug)]
pub struct MessageSummary {
    pub account_id: String,
    pub mailbox: String,
    pub uid: u32,
    pub uid_validity: u32,
    pub sender: String,
    pub subject: String,
    pub date: String,
    pub size_bytes: Option<u32>,
    pub is_seen: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageBody {
    pub plain_text: String,
    pub html: Option<String>,
    pub needs_refresh: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxFolder {
    pub mailbox: String,
    pub label: String,
}

pub struct MailStore {
    connection: Connection,
}

impl MailStore {
    pub fn open_default() -> Result<Self> {
        let path = database_path()?;
        let parent = path
            .parent()
            .context("database path has no parent directory")?;
        fs::create_dir_all(parent).context("could not create the Comms data directory")?;
        set_private_permissions(parent, 0o700)?;

        let connection = Connection::open(&path).context("could not open the Comms database")?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .context("could not set the database timeout")?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .context("could not enable the SQLite write-ahead log")?;
        connection
            .pragma_update(None, "synchronous", "NORMAL")
            .context("could not configure SQLite durability")?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .context("could not enable SQLite foreign keys")?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS app_settings (
                setting_key TEXT PRIMARY KEY NOT NULL,
                setting_value INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY NOT NULL,
                display_name TEXT NOT NULL,
                email TEXT NOT NULL,
                imap_host TEXT NOT NULL,
                imap_port INTEGER NOT NULL,
                smtp_host TEXT NOT NULL,
                smtp_port INTEGER NOT NULL,
                username TEXT NOT NULL,
                smtp_username TEXT NOT NULL,
                last_sync_at INTEGER,
                uid_validity INTEGER
            );
            CREATE TABLE IF NOT EXISTS mailboxes (
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                mailbox TEXT NOT NULL,
                display_name TEXT NOT NULL,
                position INTEGER NOT NULL,
                PRIMARY KEY (account_id, mailbox)
            );
            CREATE TABLE IF NOT EXISTS messages (
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                mailbox TEXT NOT NULL,
                uid_validity INTEGER NOT NULL,
                uid INTEGER NOT NULL,
                sender TEXT NOT NULL,
                subject TEXT NOT NULL,
                message_date TEXT NOT NULL,
                size_bytes INTEGER,
                is_seen INTEGER NOT NULL,
                PRIMARY KEY (account_id, mailbox, uid_validity, uid)
            );
            CREATE INDEX IF NOT EXISTS messages_inbox_order
                ON messages(account_id, mailbox, uid_validity, uid DESC);
            CREATE TABLE IF NOT EXISTS message_bodies (
                account_id TEXT NOT NULL,
                mailbox TEXT NOT NULL,
                uid_validity INTEGER NOT NULL,
                uid INTEGER NOT NULL,
                body_plain TEXT NOT NULL,
                body_html TEXT,
                body_parser_version INTEGER NOT NULL DEFAULT 0,
                last_accessed_at INTEGER NOT NULL,
                PRIMARY KEY (account_id, mailbox, uid_validity, uid),
                FOREIGN KEY (account_id, mailbox, uid_validity, uid)
                    REFERENCES messages(account_id, mailbox, uid_validity, uid)
                    ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS message_bodies_lru
                ON message_bodies(last_accessed_at DESC);",
            )
            .context("could not create the Comms mail schema")?;
        let has_html_column = {
            let mut statement = connection
                .prepare("PRAGMA table_info(message_bodies)")
                .context("could not inspect the message cache schema")?;
            let mut rows = statement.query([])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                if row.get::<_, String>(1)? == "body_html" {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_html_column {
            connection
                .execute("ALTER TABLE message_bodies ADD COLUMN body_html TEXT", [])
                .context("could not add HTML message caching")?;
        }
        let has_parser_version_column = {
            let mut statement = connection
                .prepare("PRAGMA table_info(message_bodies)")
                .context("could not inspect the message cache parser version")?;
            let mut rows = statement.query([])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                if row.get::<_, String>(1)? == "body_parser_version" {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_parser_version_column {
            connection
                .execute(
                    "ALTER TABLE message_bodies
                     ADD COLUMN body_parser_version INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .context("could not add message cache versioning")?;
        }
        connection
            .execute(
                "DELETE FROM message_bodies
                 WHERE rowid IN (
                    SELECT rowid FROM message_bodies
                    ORDER BY last_accessed_at DESC, rowid DESC
                    LIMIT -1 OFFSET ?1
                 )",
                [MESSAGE_BODY_CACHE_CAPACITY],
            )
            .context("could not enforce the local message cache limit")?;
        set_private_permissions(&path, 0o600)?;

        Ok(Self { connection })
    }

    pub fn save_sync(
        &mut self,
        account: &AccountSettings,
        mailbox: &str,
        uid_validity: u32,
        messages: &[MessageSummary],
    ) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO accounts (
                id, display_name, email, imap_host, imap_port,
                smtp_host, smtp_port, username, smtp_username,
                last_sync_at, uid_validity
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(id) DO UPDATE SET
                display_name=excluded.display_name,
                email=excluded.email,
                imap_host=excluded.imap_host,
                imap_port=excluded.imap_port,
                smtp_host=excluded.smtp_host,
                smtp_port=excluded.smtp_port,
                username=excluded.username,
                smtp_username=excluded.smtp_username,
                last_sync_at=excluded.last_sync_at,
                uid_validity=CASE WHEN ?12='INBOX' THEN excluded.uid_validity ELSE accounts.uid_validity END",
            params![
                account.id,
                account.display_name,
                account.email,
                account.imap_host,
                account.imap_port,
                account.smtp_host,
                account.smtp_port,
                account.username,
                account.smtp_username,
                now_unix_seconds(),
                uid_validity,
                mailbox,
            ],
        )?;

        transaction.execute(
            "DELETE FROM messages
             WHERE account_id=?1 AND mailbox=?2 AND uid_validity != ?3",
            params![account.id, mailbox, uid_validity],
        )?;
        for message in messages {
            transaction.execute(
                "INSERT INTO messages (
                    account_id, mailbox, uid_validity, uid, sender, subject,
                    message_date, size_bytes, is_seen
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                ON CONFLICT(account_id, mailbox, uid_validity, uid) DO UPDATE SET
                    sender=excluded.sender,
                    subject=excluded.subject,
                    message_date=excluded.message_date,
                    size_bytes=excluded.size_bytes,
                    is_seen=excluded.is_seen",
                params![
                    account.id,
                    mailbox,
                    message.uid_validity,
                    message.uid,
                    message.sender,
                    message.subject,
                    message.date,
                    message.size_bytes,
                    message.is_seen,
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn save_mailboxes(&mut self, account_id: &str, mailboxes: &[MailboxFolder]) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute("DELETE FROM mailboxes WHERE account_id=?1", [account_id])?;
        for (position, folder) in mailboxes.iter().enumerate() {
            transaction.execute(
                "INSERT INTO mailboxes (account_id, mailbox, display_name, position)
                 VALUES (?1, ?2, ?3, ?4)",
                params![account_id, folder.mailbox, folder.label, position as i64],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn load_mailboxes(&self, account_id: &str) -> Result<Vec<MailboxFolder>> {
        let mut statement = self.connection.prepare(
            "SELECT mailbox, display_name FROM mailboxes
             WHERE account_id=?1 ORDER BY position, display_name",
        )?;
        let rows = statement.query_map([account_id], |row| {
            Ok(MailboxFolder {
                mailbox: row.get(0)?,
                label: row.get(1)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("could not load the account folders")
    }

    pub fn load_accounts(&self) -> Result<Vec<AccountSettings>> {
        let mut statement = self.connection.prepare(
            "SELECT id, display_name, email, imap_host, imap_port,
                    smtp_host, smtp_port, username, smtp_username
             FROM accounts ORDER BY last_sync_at DESC, rowid DESC",
        )?;
        let accounts = statement.query_map([], |row| {
            Ok(AccountSettings {
                id: row.get(0)?,
                display_name: row.get(1)?,
                email: row.get(2)?,
                imap_host: row.get(3)?,
                imap_port: row.get(4)?,
                smtp_host: row.get(5)?,
                smtp_port: row.get(6)?,
                username: row.get(7)?,
                smtp_username: row.get(8)?,
            })
        })?;
        accounts
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("could not load saved accounts")
    }

    pub fn load_sync_interval_minutes(&self) -> Result<u32> {
        let saved = self
            .connection
            .query_row(
                "SELECT setting_value FROM app_settings WHERE setting_key='sync_interval_minutes'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .context("could not load the background sync interval")?;
        Ok(saved
            .and_then(|minutes| u32::try_from(minutes).ok())
            .filter(|minutes| SYNC_INTERVAL_OPTIONS_MINUTES.contains(minutes))
            .unwrap_or(DEFAULT_SYNC_INTERVAL_MINUTES))
    }

    pub fn save_sync_interval_minutes(&mut self, minutes: u32) -> Result<()> {
        if !SYNC_INTERVAL_OPTIONS_MINUTES.contains(&minutes) {
            bail!("unsupported background sync interval");
        }
        self.connection
            .execute(
                "INSERT INTO app_settings (setting_key, setting_value)
                 VALUES ('sync_interval_minutes', ?1)
                 ON CONFLICT(setting_key) DO UPDATE SET setting_value=excluded.setting_value",
                [minutes],
            )
            .context("could not save the background sync interval")?;
        Ok(())
    }

    pub fn delete_account(&mut self, account_id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM accounts WHERE id=?1", [account_id])
            .context("could not delete the saved account")?;
        Ok(())
    }

    pub fn load_all_inbox(&self) -> Result<Vec<MessageSummary>> {
        let mut statement = self.connection.prepare(
            "SELECT account_id, mailbox, uid, uid_validity, sender, subject,
                    message_date, size_bytes, is_seen
             FROM messages WHERE mailbox='INBOX'",
        )?;
        let rows = statement.query_map([], summary_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("could not load the unified inbox")
    }

    pub fn load_mailbox(&self, account_id: &str, mailbox: &str) -> Result<Vec<MessageSummary>> {
        let mut statement = self.connection.prepare(
            "SELECT account_id, mailbox, uid, uid_validity, sender, subject,
                    message_date, size_bytes, is_seen
             FROM messages
             WHERE account_id=?1 AND mailbox=?2
             ORDER BY uid DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![account_id, mailbox, INBOX_PAGE_SIZE as i64],
            summary_from_row,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("could not load the cached folder")
    }

    pub fn load_message_body(
        &mut self,
        account_id: &str,
        mailbox: &str,
        uid_validity: u32,
        uid: u32,
    ) -> Result<Option<MessageBody>> {
        let body = self
            .connection
            .query_row(
                "SELECT body_plain, body_html, body_parser_version FROM message_bodies
                 WHERE account_id=?1 AND mailbox=?2 AND uid_validity=?3 AND uid=?4",
                params![account_id, mailbox, uid_validity, uid],
                |row| {
                    Ok(MessageBody {
                        plain_text: row.get(0)?,
                        html: row.get(1)?,
                        needs_refresh: row.get::<_, i64>(2)? < 1,
                    })
                },
            )
            .optional()
            .context("could not read the local message cache")?;
        if body.is_some() {
            self.connection
                .execute(
                    "UPDATE message_bodies SET last_accessed_at=?5
                     WHERE account_id=?1 AND mailbox=?2 AND uid_validity=?3 AND uid=?4",
                    params![account_id, mailbox, uid_validity, uid, now_unix_millis()],
                )
                .context("could not update the local message cache")?;
        }
        Ok(body)
    }

    pub fn save_message_body(
        &mut self,
        account_id: &str,
        mailbox: &str,
        uid_validity: u32,
        uid: u32,
        body: &MessageBody,
    ) -> Result<()> {
        if body
            .plain_text
            .len()
            .saturating_add(body.html.as_ref().map_or(0, String::len))
            > MESSAGE_BODY_CACHE_MAX_BYTES
        {
            return Ok(());
        }
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO message_bodies (
                account_id, mailbox, uid_validity, uid, body_plain, body_html,
                body_parser_version, last_accessed_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)
            ON CONFLICT(account_id, mailbox, uid_validity, uid) DO UPDATE SET
                body_plain=excluded.body_plain,
                body_html=excluded.body_html,
                body_parser_version=1,
                last_accessed_at=excluded.last_accessed_at",
            params![
                account_id,
                mailbox,
                uid_validity,
                uid,
                body.plain_text,
                body.html,
                now_unix_millis()
            ],
        )?;
        transaction.execute(
            "DELETE FROM message_bodies
             WHERE rowid IN (
                SELECT rowid FROM message_bodies
                ORDER BY last_accessed_at DESC, rowid DESC
                LIMIT -1 OFFSET ?1
             )",
            [MESSAGE_BODY_CACHE_CAPACITY],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn cached_message_body_uids(
        &self,
        account_id: &str,
        mailbox: &str,
        uid_validity: u32,
    ) -> Result<HashSet<u32>> {
        let mut statement = self.connection.prepare(
            "SELECT uid FROM message_bodies
             WHERE account_id=?1 AND mailbox=?2 AND uid_validity=?3
               AND body_parser_version >= 1",
        )?;
        let rows =
            statement.query_map(params![account_id, mailbox, uid_validity], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<HashSet<u32>>>()
            .context("could not list cached message bodies")
    }
}

fn summary_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        account_id: row.get(0)?,
        mailbox: row.get(1)?,
        uid: row.get(2)?,
        uid_validity: row.get(3)?,
        sender: row.get(4)?,
        subject: row.get(5)?,
        date: row.get(6)?,
        size_bytes: row.get(7)?,
        is_seen: row.get(8)?,
    })
}

fn database_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("macOS home directory is not available")?;
    Ok(Path::new(&home)
        .join("Library")
        .join("Application Support")
        .join("Comms")
        .join("mail.sqlite3"))
}

fn set_private_permissions(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("could not restrict permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}
