#[path = "../src/credentials.rs"]
mod credentials;
#[path = "../src/mail.rs"]
mod mail;
#[path = "../src/storage.rs"]
mod storage;

use anyhow::{Context, Result};
use storage::{AccountSettings, MailStore};
use tokio::runtime::Builder;
use zeroize::Zeroizing;

fn main() {
    if let Err(error) = run() {
        eprintln!("Comms connection check failed: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let email = required_env("COMMS_TEST_EMAIL")?;
    let password = Zeroizing::new(required_env("COMMS_SPACEMAIL_PASSWORD")?);
    let imap_host = required_env("COMMS_TEST_IMAP_HOST")?;
    let smtp_host = required_env("COMMS_TEST_SMTP_HOST")?;
    let account = AccountSettings {
        id: uuid::Uuid::new_v4().to_string(),
        display_name: String::new(),
        email: email.clone(),
        imap_host,
        imap_port: 993,
        smtp_host,
        smtp_port: 465,
        username: email.clone(),
        smtp_username: email,
    };

    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the mail connection runtime")?;
    let sync = runtime
        .block_on(mail::connect_and_sync(&account, &password, &password))
        .context("could not connect and read the inbox")?;

    credentials::save(&account, password.as_str(), password.as_str())
        .context("could not save the connection password to macOS Keychain")?;
    if let Err(error) = MailStore::open_default()
        .and_then(|mut store| store.save_sync(&account, sync.uid_validity, &sync.messages))
    {
        credentials::delete(&account);
        return Err(error).context("could not save the inbox headers locally");
    }

    println!(
        "Connection succeeded; cached {} recent inbox headers (maximum 50). No message bodies were fetched and no mail was sent.",
        sync.messages.len()
    );
    Ok(())
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("missing environment variable {name}"))
}
