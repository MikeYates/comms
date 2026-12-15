#[path = "../src/mail.rs"]
mod mail;
#[path = "../src/storage.rs"]
mod storage;

use anyhow::{Context, Result};
use storage::AccountSettings;
use tokio::runtime::Builder;
use zeroize::Zeroizing;

fn main() {
    if let Err(error) = run() {
        eprintln!("Comms IMAP inspection failed: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let email = required_env("COMMS_TEST_EMAIL")?;
    let password = Zeroizing::new(required_env("COMMS_TEST_PASSWORD")?);
    let account = AccountSettings {
        id: "read-only-inspection".to_owned(),
        display_name: String::new(),
        username: email.clone(),
        smtp_username: email.clone(),
        email,
        imap_host: required_env("COMMS_TEST_IMAP_HOST")?,
        imap_port: 993,
        smtp_host: required_env("COMMS_TEST_SMTP_HOST")?,
        smtp_port: 465,
    };
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the mail connection runtime")?;
    let sync = runtime
        .block_on(mail::connect_and_sync(&account, &password, &password))
        .context("could not connect to the mail servers")?;
    let older_page = if let Some(oldest_recent) = sync.messages.last() {
        Some(
            runtime
                .block_on(mail::fetch_older_page(
                    &account,
                    password.as_str(),
                    oldest_recent.uid,
                    sync.uid_validity,
                ))
                .context("could not fetch the next older inbox page")?,
        )
    } else {
        None
    };

    let older_summary = older_page.as_ref().map(|page| {
        let ordered = page
            .messages
            .windows(2)
            .all(|pair| pair[0].uid > pair[1].uid);
        let precedes_recent = page.messages.first().is_none_or(|message| {
            sync.messages
                .last()
                .is_some_and(|recent| message.uid < recent.uid)
        });
        (
            page.messages.len(),
            page.has_more,
            ordered && precedes_recent,
        )
    });

    println!(
        "IMAP INBOX: {} messages reported, {} FETCH responses, {} headers parsed. No bodies fetched and no mail sent.",
        sync.server_exists,
        sync.fetch_responses,
        sync.messages.len()
    );
    if let Some((count, has_more, order_valid)) = older_summary {
        println!(
            "Older page: {count} headers, more older messages: {has_more}, descending UID order valid: {order_valid}."
        );
    }
    Ok(())
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("missing environment variable {name}"))
}
