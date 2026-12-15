use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use crate::storage::AccountSettings;

const SERVICE: &str = "com.openbot.comms";
const KEYCHAIN_RETRY_BASE: Duration = Duration::from_secs(5 * 60);
const KEYCHAIN_RETRY_MAX: Duration = Duration::from_secs(30 * 60);
const ERR_SEC_AUTH_FAILED: i32 = -25293;
const ERR_SEC_NO_ACCESS_FOR_ITEM: i32 = -25243;
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;
const ERR_SEC_USER_CANCELED: i32 = -128;
const ERR_SEC_MISSING_ENTITLEMENT: i32 = -34018;

#[derive(Clone)]
pub struct AccountSecrets {
    pub imap_password: Zeroizing<String>,
    pub smtp_password: Zeroizing<String>,
}

#[derive(Default)]
struct CachedPasswords {
    imap: Option<Zeroizing<String>>,
    smtp: Option<Zeroizing<String>>,
    imap_failure: Option<CachedFailure>,
    smtp_failure: Option<CachedFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Imap,
    Smtp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::Imap => "IMAP",
            Self::Smtp => "SMTP",
        }
    }

    fn keychain_suffix(self) -> &'static str {
        match self {
            Self::Imap => "imap",
            Self::Smtp => "smtp",
        }
    }
}

#[derive(Clone)]
pub struct KeychainAccessIssue {
    pub account_id: String,
    pub protocol: Protocol,
}

#[derive(Clone)]
struct CachedFailure {
    error: CredentialReadError,
    attempts: u32,
    retry_at: Instant,
}

#[derive(Clone)]
struct CredentialReadError {
    protocol: Protocol,
    kind: CredentialReadErrorKind,
    detail: Option<String>,
    status_code: Option<i32>,
    retry_after: Option<Duration>,
}

#[derive(Clone, Copy)]
enum CredentialReadErrorKind {
    Missing,
    NoStorageAccess,
    PlatformFailure,
    Other,
}

impl CredentialReadError {
    fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = Some(retry_after);
        self
    }

    fn requires_user_access(&self) -> bool {
        matches!(self.kind, CredentialReadErrorKind::NoStorageAccess)
            || self.status_code.is_some_and(is_keychain_access_status)
    }
}

impl std::fmt::Display for CredentialReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let protocol = self.protocol.label();
        match self.kind {
            CredentialReadErrorKind::Missing => {
                write!(f, "No saved {protocol} password was found in Keychain.")?;
            }
            CredentialReadErrorKind::NoStorageAccess => {
                write!(
                    f,
                    "Keychain access for the {protocol} password is unavailable"
                )?;
                if let Some(detail) = &self.detail {
                    write!(f, ": {detail}")?;
                }
                if let Some(status_code) = self.status_code {
                    write!(f, " (OSStatus {status_code})")?;
                }
                f.write_str(".")?;
            }
            CredentialReadErrorKind::PlatformFailure => {
                write!(
                    f,
                    "Keychain returned a platform error for the {protocol} password"
                )?;
                if let Some(detail) = &self.detail {
                    write!(f, ": {detail}")?;
                }
                if let Some(status_code) = self.status_code {
                    write!(f, " (OSStatus {status_code})")?;
                }
                f.write_str(".")?;
            }
            CredentialReadErrorKind::Other => {
                write!(f, "Keychain could not read the {protocol} password")?;
                if let Some(detail) = &self.detail {
                    write!(f, ": {detail}")?;
                }
                f.write_str(".")?;
            }
        }
        if let Some(retry_after) = self.retry_after {
            let seconds = retry_after.as_secs();
            let minutes = seconds.div_ceil(60);
            write!(
                f,
                " Keychain retry is paused for about {minutes} min; the next refresh after that will try again."
            )?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for CredentialReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Do not include password data or keyring error Debug output here.
        f.debug_struct("CredentialReadError")
            .field("protocol", &self.protocol.label())
            .field("kind", &self.kind.label())
            .field("detail", &self.detail)
            .field("status_code", &self.status_code)
            .field("retry_after", &self.retry_after)
            .finish()
    }
}

impl CredentialReadErrorKind {
    fn label(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::NoStorageAccess => "no_storage_access",
            Self::PlatformFailure => "platform_failure",
            Self::Other => "other",
        }
    }
}

impl std::error::Error for CredentialReadError {}

impl CachedPasswords {
    fn password(&self, protocol: Protocol) -> Option<&Zeroizing<String>> {
        match protocol {
            Protocol::Imap => self.imap.as_ref(),
            Protocol::Smtp => self.smtp.as_ref(),
        }
    }

    fn failure(&self, protocol: Protocol) -> Option<&CachedFailure> {
        match protocol {
            Protocol::Imap => self.imap_failure.as_ref(),
            Protocol::Smtp => self.smtp_failure.as_ref(),
        }
    }

    fn set_password(&mut self, protocol: Protocol, password: Zeroizing<String>) {
        match protocol {
            Protocol::Imap => {
                self.imap = Some(password);
                self.imap_failure = None;
            }
            Protocol::Smtp => {
                self.smtp = Some(password);
                self.smtp_failure = None;
            }
        }
    }

    fn set_failure(&mut self, protocol: Protocol, failure: CachedFailure) {
        match protocol {
            Protocol::Imap => self.imap_failure = Some(failure),
            Protocol::Smtp => self.smtp_failure = Some(failure),
        }
    }
}

/// Keeps one zeroizing copy per account and protocol for the lifetime of the
/// process. Failed reads cache only error state and retry time, never a password.
/// All background mail operations clone this same shared cache.
#[derive(Clone, Default)]
pub struct SessionCache {
    entries: Arc<Mutex<HashMap<String, CachedPasswords>>>,
}

impl SessionCache {
    /// Returns the one session cache shared by every Comms window and its
    /// background tasks in this process.
    pub fn shared() -> Self {
        static SESSION_CACHE: OnceLock<SessionCache> = OnceLock::new();
        SESSION_CACHE.get_or_init(Self::default).clone()
    }

    pub fn load(&self, account: &AccountSettings) -> Result<AccountSecrets> {
        Ok(AccountSecrets {
            imap_password: self.load_imap(account)?,
            smtp_password: self.load_smtp(account)?,
        })
    }

    pub fn load_imap(&self, account: &AccountSettings) -> Result<Zeroizing<String>> {
        self.load_protocol(account, Protocol::Imap)
    }

    pub fn load_smtp(&self, account: &AccountSettings) -> Result<Zeroizing<String>> {
        self.load_protocol(account, Protocol::Smtp)
    }

    pub fn keychain_access_issue_for(&self, account_id: &str) -> Option<KeychainAccessIssue> {
        let entries = self.entries.lock().ok()?;
        let cached = entries.get(account_id)?;
        [Protocol::Imap, Protocol::Smtp]
            .into_iter()
            .find(|protocol| {
                cached
                    .failure(*protocol)
                    .is_some_and(|failure| failure.error.requires_user_access())
            })
            .map(|protocol| KeychainAccessIssue {
                account_id: account_id.to_owned(),
                protocol,
            })
    }

    /// Clears only this protocol's failed-read cooldown and asks Keychain again.
    /// The same path is used by the UI's explicit retry action.
    pub fn retry_keychain_access(
        &self,
        account: &AccountSettings,
        protocol: Protocol,
    ) -> Result<()> {
        {
            let mut entries = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("the session credential cache is unavailable"))?;
            if let Some(cached) = entries.get_mut(&account.id) {
                match protocol {
                    Protocol::Imap => cached.imap_failure = None,
                    Protocol::Smtp => cached.smtp_failure = None,
                }
            }
        }
        self.load_protocol(account, protocol).map(|_| ())
    }

    fn load_protocol(
        &self,
        account: &AccountSettings,
        protocol: Protocol,
    ) -> Result<Zeroizing<String>> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("the session credential cache is unavailable"))?;
        let now = Instant::now();
        if let Some(cached) = entries.get(&account.id) {
            if let Some(password) = cached.password(protocol) {
                return Ok(password.clone());
            }
            if let Some(failure) = cached.failure(protocol) {
                if now < failure.retry_at {
                    return Err(failure
                        .error
                        .clone()
                        .with_retry_after(failure.retry_at.duration_since(now))
                        .into());
                }
            }
        }

        // Serialize first reads so simultaneous sync and folder requests do
        // not duplicate the Keychain lookup for one account and protocol.
        let previous_attempts = entries
            .get(&account.id)
            .and_then(|cached| cached.failure(protocol))
            .map_or(0, |failure| failure.attempts);
        match load_protocol_from_keychain(account, protocol) {
            Ok(password) => {
                entries
                    .entry(account.id.clone())
                    .or_default()
                    .set_password(protocol, password.clone());
                Ok(password)
            }
            Err(error) => {
                let attempts = previous_attempts.saturating_add(1);
                let retry_after = keychain_retry_delay(attempts);
                let retry_at = Instant::now() + retry_after;
                entries.entry(account.id.clone()).or_default().set_failure(
                    protocol,
                    CachedFailure {
                        error: error.clone(),
                        attempts,
                        retry_at,
                    },
                );
                Err(error.with_retry_after(retry_after).into())
            }
        }
    }

    pub fn save(
        &self,
        account: &AccountSettings,
        imap_password: &str,
        smtp_password: &str,
    ) -> Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("the session credential cache is unavailable"))?;
        save_to_keychain(account, imap_password, smtp_password)?;
        entries.insert(
            account.id.clone(),
            CachedPasswords {
                imap: Some(Zeroizing::new(imap_password.to_owned())),
                smtp: Some(Zeroizing::new(smtp_password.to_owned())),
                ..CachedPasswords::default()
            },
        );
        Ok(())
    }

    /// Drops only the process-memory copy. Keychain items are intentionally
    /// preserved when local account metadata is removed.
    pub fn delete(&self, account: &AccountSettings) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(&account.id);
        }
    }

    /// An explicit manual sync asks for a fresh Keychain attempt. It clears
    /// only failed-read cooldowns; successfully loaded secrets stay cached.
    pub fn retry_now(&self, account: &AccountSettings) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(cached) = entries.get_mut(&account.id) {
                cached.imap_failure = None;
                cached.smtp_failure = None;
            }
        }
    }
}

fn keychain_retry_delay(attempts: u32) -> Duration {
    let multiplier = 1_u64 << attempts.saturating_sub(1).min(3);
    KEYCHAIN_RETRY_BASE
        .saturating_mul(multiplier as u32)
        .min(KEYCHAIN_RETRY_MAX)
}

fn is_keychain_access_status(status_code: i32) -> bool {
    matches!(
        status_code,
        ERR_SEC_AUTH_FAILED
            | ERR_SEC_NO_ACCESS_FOR_ITEM
            | ERR_SEC_INTERACTION_NOT_ALLOWED
            | ERR_SEC_USER_CANCELED
            | ERR_SEC_MISSING_ENTITLEMENT
    )
}

fn save_to_keychain(
    account: &AccountSettings,
    imap_password: &str,
    smtp_password: &str,
) -> Result<()> {
    let imap_entry = keyring::Entry::new(SERVICE, &format!("{}:imap", account.id))
        .context("could not open the IMAP Keychain entry")?;
    let smtp_entry = keyring::Entry::new(SERVICE, &format!("{}:smtp", account.id))
        .context("could not open the SMTP Keychain entry")?;

    imap_entry
        .set_password(imap_password)
        .context("could not save the IMAP password to Keychain")?;
    smtp_entry
        .set_password(smtp_password)
        .context("could not save the SMTP password to Keychain")?;
    Ok(())
}

fn load_protocol_from_keychain(
    account: &AccountSettings,
    protocol: Protocol,
) -> std::result::Result<Zeroizing<String>, CredentialReadError> {
    let entry = keyring::Entry::new(
        SERVICE,
        &format!("{}:{}", account.id, protocol.keychain_suffix()),
    )
    .map_err(|error| keyring_read_error(protocol, error))?;
    let password = entry
        .get_password()
        .map_err(|error| keyring_read_error(protocol, error))?;
    Ok(Zeroizing::new(password))
}

fn keyring_read_error(protocol: Protocol, error: keyring::Error) -> CredentialReadError {
    let status_code = match &error {
        keyring::Error::NoStorageAccess(source) | keyring::Error::PlatformFailure(source) => source
            .downcast_ref::<security_framework::base::Error>()
            .map(|error| error.code()),
        _ => None,
    };
    let (kind, detail) = match error {
        keyring::Error::NoEntry => (CredentialReadErrorKind::Missing, None),
        keyring::Error::NoStorageAccess(source) => (
            CredentialReadErrorKind::NoStorageAccess,
            Some(source.to_string()),
        ),
        keyring::Error::PlatformFailure(source) => (
            CredentialReadErrorKind::PlatformFailure,
            Some(source.to_string()),
        ),
        other => (CredentialReadErrorKind::Other, Some(other.to_string())),
    };
    CredentialReadError {
        protocol,
        kind,
        detail,
        status_code,
        retry_after: None,
    }
}
