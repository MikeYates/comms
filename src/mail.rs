use ammonia::Builder as HtmlSanitizer;
use anyhow::{Context, Result, bail};
use async_imap::{
    Client, Session,
    imap_proto::Address,
    types::{Flag, NameAttribute},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::TryStreamExt;
use mailparse::{DispositionType, MailHeaderMap, ParsedMail, parse_mail};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use std::{borrow::Cow, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use webpki_roots::TLS_SERVER_ROOTS;
use zeroize::Zeroizing;

use crate::storage::{
    AccountSettings, MESSAGE_BODY_CACHE_CAPACITY, MailboxFolder, MessageBody, MessageSummary,
};

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(25);
const BODY_PREFETCH_TIMEOUT: Duration = Duration::from_secs(90);
const INBOX_PAGE_SIZE: u32 = crate::storage::INBOX_PAGE_SIZE as u32;
const MAX_MESSAGE_BYTES: usize = 1_048_576;
const MESSAGE_BODY_PREFETCH_COUNT: usize = MESSAGE_BODY_CACHE_CAPACITY as usize;
const MAX_OUTGOING_BODY_BYTES: usize = 5 * 1_048_576;

pub struct SyncResult {
    pub uid_validity: u32,
    pub server_exists: u32,
    pub fetch_responses: usize,
    pub messages: Vec<MessageSummary>,
    pub mailboxes: Vec<MailboxFolder>,
}

pub async fn connect_and_sync(
    account: &AccountSettings,
    imap_password: &Zeroizing<String>,
    smtp_password: &Zeroizing<String>,
) -> Result<SyncResult> {
    let incoming = sync_inbox_headers(account, imap_password.as_str()).await?;
    timeout(
        CONNECTION_TIMEOUT,
        check_smtp(account, smtp_password.as_str()),
    )
    .await
    .context("timed out checking the SMTP server")??;
    Ok(incoming)
}

pub async fn sync_inbox_headers(account: &AccountSettings, password: &str) -> Result<SyncResult> {
    sync_mailbox_headers(account, password, "INBOX").await
}

pub async fn sync_mailbox_headers(
    account: &AccountSettings,
    password: &str,
    mailbox_name: &str,
) -> Result<SyncResult> {
    timeout(
        CONNECTION_TIMEOUT,
        sync_mailbox_inner(account, password, mailbox_name),
    )
    .await
    .context("timed out connecting to the IMAP server")?
}

async fn sync_mailbox_inner(
    account: &AccountSettings,
    password: &str,
    mailbox_name: &str,
) -> Result<SyncResult> {
    let mut session = authenticated_imap_session(account, password).await?;
    let mailboxes = if mailbox_name.eq_ignore_ascii_case("INBOX") {
        list_server_mailboxes(&mut session).await?
    } else {
        Vec::new()
    };
    let mailbox = session
        .select(mailbox_name)
        .await
        .with_context(|| format!("could not open the IMAP folder {mailbox_name}"))?;
    let uid_validity = mailbox
        .uid_validity
        .context("the IMAP server did not provide a folder UID validity value")?;
    let server_exists = mailbox.exists;
    let mut messages = Vec::new();
    let mut fetch_responses = 0usize;

    if server_exists > 0 {
        let first_sequence = server_exists.saturating_sub(INBOX_PAGE_SIZE - 1).max(1);
        let sequence_set = format!("{first_sequence}:*");
        let fetched = session
            .fetch(&sequence_set, "(UID ENVELOPE FLAGS RFC822.SIZE)")
            .await
            .context("could not fetch recent folder headers")?;
        let fetched: Vec<_> = fetched
            .try_collect()
            .await
            .context("the server returned an invalid inbox response")?;
        fetch_responses = fetched.len();

        messages = parse_headers(fetched, uid_validity, &account.id, mailbox_name);
    }

    messages.sort_by_key(|message| std::cmp::Reverse(message.uid));
    messages.truncate(INBOX_PAGE_SIZE as usize);
    let _ = session.logout().await;
    Ok(SyncResult {
        uid_validity,
        server_exists,
        fetch_responses,
        messages,
        mailboxes,
    })
}

async fn list_server_mailboxes<S>(session: &mut Session<S>) -> Result<Vec<MailboxFolder>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + std::fmt::Debug,
{
    let listed = session
        .list(None, Some("*"))
        .await
        .context("could not list the IMAP account folders")?;
    let listed: Vec<_> = listed
        .try_collect()
        .await
        .context("the IMAP server returned an invalid folder list")?;
    let mut folders = listed
        .into_iter()
        .filter(|folder| {
            !folder
                .attributes()
                .iter()
                .any(|attribute| matches!(attribute, NameAttribute::NoSelect))
        })
        .map(|folder| {
            let name = folder.name();
            let mailbox = if name.eq_ignore_ascii_case("INBOX") {
                "INBOX".to_owned()
            } else {
                name.to_owned()
            };
            let label = mailbox_label(&mailbox, folder.attributes());
            MailboxFolder { mailbox, label }
        })
        .collect::<Vec<_>>();
    if !folders
        .iter()
        .any(|folder| folder.mailbox.eq_ignore_ascii_case("INBOX"))
    {
        folders.push(MailboxFolder {
            mailbox: "INBOX".to_owned(),
            label: "Inbox".to_owned(),
        });
    }
    folders.sort_by(|left, right| {
        folder_order(&left.label)
            .cmp(&folder_order(&right.label))
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
    });
    folders.dedup_by(|left, right| left.mailbox.eq_ignore_ascii_case(&right.mailbox));
    Ok(folders)
}

fn mailbox_label(mailbox: &str, attributes: &[NameAttribute<'_>]) -> String {
    if mailbox.eq_ignore_ascii_case("INBOX") {
        return "Inbox".to_owned();
    }
    let lower = mailbox.to_lowercase();
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::Archive))
        || lower.contains("archive")
    {
        return "Archive".to_owned();
    }
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::Sent))
        || lower.contains("sent")
    {
        return "Sent".to_owned();
    }
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::Junk))
        || lower.contains("spam")
        || lower.contains("junk")
    {
        return if lower.contains("spam") {
            "Spam".to_owned()
        } else {
            "Junk".to_owned()
        };
    }
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::Drafts))
        || lower.contains("draft")
    {
        return "Drafts".to_owned();
    }
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::Trash))
        || lower.contains("trash")
        || lower.contains("deleted")
    {
        return "Trash".to_owned();
    }
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::All))
    {
        return "All Mail".to_owned();
    }
    if attributes
        .iter()
        .any(|attribute| matches!(attribute, NameAttribute::Flagged))
    {
        return "Starred".to_owned();
    }
    mailbox
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(mailbox)
        .to_owned()
}

fn folder_order(label: &str) -> u8 {
    match label.to_ascii_lowercase().as_str() {
        "inbox" => 0,
        "archive" => 1,
        "sent" => 2,
        "drafts" => 3,
        "spam" | "junk" => 4,
        "starred" | "all mail" => 5,
        "trash" => 6,
        _ => 7,
    }
}

pub async fn fetch_message_body(
    account: &AccountSettings,
    password: &str,
    mailbox_name: &str,
    uid: u32,
    expected_uid_validity: u32,
) -> Result<MessageBody> {
    timeout(
        CONNECTION_TIMEOUT,
        fetch_message_body_inner(account, password, mailbox_name, uid, expected_uid_validity),
    )
    .await
    .context("timed out loading the selected message")?
}

pub async fn prefetch_recent_message_bodies<F, C>(
    account: &AccountSettings,
    password: &Zeroizing<String>,
    uid_validity: u32,
    messages: &[MessageSummary],
    max_bodies: usize,
    mut is_cached: C,
    mut save_body: F,
) -> Result<usize>
where
    F: FnMut(u32, MessageBody) -> Result<()> + Send,
    C: FnMut(u32) -> bool + Send,
{
    timeout(
        BODY_PREFETCH_TIMEOUT,
        prefetch_recent_message_bodies_inner(
            account,
            password.as_str(),
            uid_validity,
            messages,
            max_bodies.min(MESSAGE_BODY_PREFETCH_COUNT),
            &mut is_cached,
            &mut save_body,
        ),
    )
    .await
    .context("timed out preparing the recent message cache")?
}

async fn prefetch_recent_message_bodies_inner<F, C>(
    account: &AccountSettings,
    password: &str,
    expected_uid_validity: u32,
    messages: &[MessageSummary],
    max_bodies: usize,
    is_cached: &mut C,
    save_body: &mut F,
) -> Result<usize>
where
    F: FnMut(u32, MessageBody) -> Result<()> + Send,
    C: FnMut(u32) -> bool + Send,
{
    let mut session = authenticated_imap_session(account, password).await?;
    let mailbox = session
        .select("INBOX")
        .await
        .context("could not open the inbox to prepare recent messages")?;
    let uid_validity = mailbox
        .uid_validity
        .context("the IMAP server did not provide an inbox UID validity value")?;
    if uid_validity != expected_uid_validity {
        bail!("the inbox changed on the server; sync again before caching messages");
    }

    let mut cached = 0;
    for message in messages.iter().filter(|message| {
        message.uid_validity == expected_uid_validity
            && message
                .size_bytes
                .is_some_and(|size| size as usize <= MAX_MESSAGE_BYTES)
    }) {
        if cached >= max_bodies {
            break;
        }
        if is_cached(message.uid) {
            cached += 1;
            continue;
        }
        let uid = message.uid.to_string();
        let fetched = session
            .uid_fetch(&uid, "BODY.PEEK[]<0.1048576>")
            .await
            .with_context(|| format!("could not prefetch inbox message {}", message.uid))?;
        let fetched: Vec<_> = fetched
            .try_collect()
            .await
            .context("the server returned an invalid message response")?;
        let Some(response) = fetched
            .into_iter()
            .find(|response| response.uid == Some(message.uid))
        else {
            continue;
        };
        let Some(raw) = response.body() else {
            continue;
        };
        if raw.len() > MAX_MESSAGE_BYTES {
            continue;
        }
        let Ok(body) = parse_message_body(raw) else {
            continue;
        };
        save_body(message.uid, body)?;
        cached += 1;
    }

    let _ = session.logout().await;
    Ok(cached)
}

async fn fetch_message_body_inner(
    account: &AccountSettings,
    password: &str,
    mailbox_name: &str,
    uid: u32,
    expected_uid_validity: u32,
) -> Result<MessageBody> {
    let mut session = authenticated_imap_session(account, password).await?;
    let mailbox = session
        .select(mailbox_name)
        .await
        .with_context(|| format!("could not open the IMAP folder {mailbox_name}"))?;
    let uid_validity = mailbox
        .uid_validity
        .context("the IMAP server did not provide a folder UID validity value")?;
    if uid_validity != expected_uid_validity {
        bail!("the folder changed on the server; sync again before opening this message");
    }

    let uid_set = uid.to_string();
    let fetched = session
        .uid_fetch(&uid_set, "BODY.PEEK[]<0.1048576>")
        .await
        .context("could not fetch the selected message")?;
    let fetched: Vec<_> = fetched
        .try_collect()
        .await
        .context("the server returned an invalid message response")?;
    let message = fetched
        .into_iter()
        .find(|message| message.uid == Some(uid))
        .context("the selected message is no longer in this inbox")?;
    let raw = message
        .body()
        .context("the server returned no message content")?;
    if raw.len() > MAX_MESSAGE_BYTES {
        bail!("this message is larger than the 1 MiB reading limit");
    }

    let body = parse_message_body(raw).context("could not parse the selected message")?;
    let _ = session.logout().await;
    Ok(body)
}

fn parse_message_body(raw: &[u8]) -> Result<MessageBody> {
    if raw.len() > MAX_MESSAGE_BYTES {
        bail!("this message is larger than the 1 MiB reading limit");
    }
    let parsed = parse_mail(raw).context("could not parse the message content")?;
    let html = html_part(&parsed).map(|html| {
        let html = embed_inline_cid_images(&parsed, html);
        sanitize_email_html(html)
    });
    let plain_text = plain_text_part(&parsed)
        .map(clean_display_text)
        .or_else(|| html.as_deref().and_then(html_to_plain_text))
        .context("this message has no readable text or HTML body")?;
    Ok(MessageBody {
        plain_text,
        html,
        needs_refresh: false,
    })
}

fn plain_text_part(message: &ParsedMail<'_>) -> Option<String> {
    for part in message.parts() {
        if part.ctype.mimetype != "text/plain" {
            continue;
        }
        let disposition = part.get_content_disposition();
        if disposition.disposition == DispositionType::Attachment
            || disposition.params.contains_key("filename")
        {
            continue;
        }
        if let Ok(body) = part.get_body() {
            return Some(body);
        }
    }
    None
}

fn html_part(message: &ParsedMail<'_>) -> Option<String> {
    for part in message.parts() {
        if part.ctype.mimetype != "text/html" {
            continue;
        }
        let disposition = part.get_content_disposition();
        if disposition.disposition == DispositionType::Attachment
            || disposition.params.contains_key("filename")
        {
            continue;
        }
        if let Ok(body) = part.get_body() {
            return Some(body);
        }
    }
    None
}

fn sanitize_email_html(value: String) -> String {
    let mut sanitizer = HtmlSanitizer::default();
    sanitizer
        .add_tags(&["style"])
        .rm_clean_content_tags(&["style"])
        .add_generic_attributes(&["class", "dir", "id", "style"])
        .add_url_schemes(&["data"])
        .attribute_filter(|element, attribute, value| {
            if element == "img" && attribute == "src" {
                if is_safe_inline_image_data_url(value) {
                    Some(Cow::Borrowed(value))
                } else {
                    None
                }
            } else if value.trim_start().to_ascii_lowercase().starts_with("data:") {
                None
            } else {
                Some(Cow::Borrowed(value))
            }
        });
    sanitizer.clean(&value).to_string()
}

fn embed_inline_cid_images(message: &ParsedMail<'_>, mut html: String) -> String {
    let mut decoded_bytes = 0usize;
    for part in message.parts() {
        if !matches!(
            part.ctype.mimetype.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) {
            continue;
        }
        let Some(content_id) = part.headers.get_first_value("Content-ID") else {
            continue;
        };
        let content_id = content_id.trim().trim_matches(['<', '>']);
        if content_id.is_empty() {
            continue;
        }
        let Ok(bytes) = part.get_body_raw() else {
            continue;
        };
        if bytes.is_empty()
            || bytes.len() > 512 * 1024
            || decoded_bytes.saturating_add(bytes.len()) > 1024 * 1024
        {
            continue;
        }
        decoded_bytes += bytes.len();
        let data_url = format!(
            "data:{};base64,{}",
            part.ctype.mimetype,
            BASE64.encode(bytes)
        );
        html = replace_ascii_case_insensitive(&html, &format!("cid:{content_id}"), &data_url);
    }
    html
}

fn replace_ascii_case_insensitive(input: &str, needle: &str, replacement: &str) -> String {
    let needle = needle.to_ascii_lowercase();
    let source_lower = input.to_ascii_lowercase();
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = source_lower[cursor..].find(&needle) {
        let start = cursor + relative;
        let end = start + needle.len();
        result.push_str(&input[cursor..start]);
        result.push_str(replacement);
        cursor = end;
    }
    result.push_str(&input[cursor..]);
    result
}

fn is_safe_inline_image_data_url(value: &str) -> bool {
    let value = value.trim();
    let (metadata, data) = match value.split_once(',') {
        Some(parts) => parts,
        None => return false,
    };
    let mime = metadata
        .strip_prefix("data:")
        .and_then(|value| value.strip_suffix(";base64"))
        .map(str::to_ascii_lowercase);
    matches!(
        mime.as_deref(),
        Some("image/png") | Some("image/jpeg") | Some("image/gif") | Some("image/webp")
    ) && data.len() <= 700 * 1024
}

pub(crate) fn cached_html_from_legacy_plain_text(value: &str) -> Option<(String, String)> {
    if value.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    let prefix = lower.chars().take(2048).collect::<String>();
    if !prefix.contains("<html") || !(lower.contains("</html>") || lower.contains("</body>")) {
        return None;
    }
    let html = sanitize_email_html(value.to_owned());
    let plain_text = html_to_plain_text(&html)?;
    Some((html, plain_text))
}

fn html_to_plain_text(html: &str) -> Option<String> {
    html2text::from_read(html.as_bytes(), 78)
        .ok()
        .map(clean_display_text)
        .filter(|text| !text.trim().is_empty())
}

fn clean_display_text(value: String) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() && !matches!(character, '\n' | '\r' | '\t') {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect()
}

pub async fn send_message(
    account: &AccountSettings,
    password: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<()> {
    timeout(
        CONNECTION_TIMEOUT,
        send_message_inner(account, password, to, subject, body),
    )
    .await
    .context("timed out sending the message")?
}

async fn send_message_inner(
    account: &AccountSettings,
    password: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<()> {
    let recipients = parse_recipients(to)?;
    validate_mailbox(&account.email).context("the saved From address is invalid")?;
    if subject.chars().any(char::is_control) {
        bail!("the subject cannot contain line breaks or control characters");
    }
    if body.len() > MAX_OUTGOING_BODY_BYTES {
        bail!("the message body is larger than the 5 MiB sending limit");
    }

    let mut stream = smtp_authenticated_stream(account, password).await?;
    let response = smtp_command(&mut stream, &format!("MAIL FROM:<{}>\r\n", account.email)).await?;
    require_smtp_code(&response, 250, "SMTP sender")?;
    for recipient in &recipients {
        let response = smtp_command(&mut stream, &format!("RCPT TO:<{recipient}>\r\n")).await?;
        if response.code != 250 && response.code != 251 {
            bail!(
                "the SMTP server rejected a recipient (code {})",
                response.code
            );
        }
    }
    let response = smtp_command(&mut stream, "DATA\r\n").await?;
    require_smtp_code(&response, 354, "SMTP message data")?;

    let encoded_subject = BASE64.encode(subject.as_bytes());
    let encoded_body = base64_lines(body.as_bytes());
    let mut message = format!(
        "From: <{}>\r\nTo: {}\r\nSubject: =?UTF-8?B?{}?=\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
        account.email,
        recipients.join(", "),
        encoded_subject,
        encoded_body,
    );
    if !message.ends_with("\r\n") {
        message.push_str("\r\n");
    }
    let stuffed = dot_stuff(&message);
    stream
        .get_mut()
        .write_all(stuffed.as_bytes())
        .await
        .context("could not write the message to the SMTP server")?;
    stream
        .get_mut()
        .write_all(b".\r\n")
        .await
        .context("could not finish the SMTP message")?;
    stream
        .get_mut()
        .flush()
        .await
        .context("could not flush the SMTP message")?;
    let response = read_smtp_response(&mut stream).await?;
    require_smtp_code(&response, 250, "SMTP message delivery")?;
    let _ = smtp_command(&mut stream, "QUIT\r\n").await;
    Ok(())
}

fn parse_recipients(value: &str) -> Result<Vec<String>> {
    let recipients = value
        .split([',', ';'])
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(|address| {
            validate_mailbox(address)?;
            Ok(address.to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    if recipients.is_empty() {
        bail!("enter at least one recipient email address");
    }
    if recipients.len() > 20 {
        bail!("enter no more than 20 recipients at a time");
    }
    Ok(recipients)
}

fn validate_mailbox(address: &str) -> Result<()> {
    let mut parts = address.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    if local.is_empty()
        || domain.is_empty()
        || parts.next().is_some()
        || address.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '<' | '>' | '"' | ',' | ';')
        })
    {
        bail!("enter a valid email address");
    }
    Ok(())
}

fn base64_lines(bytes: &[u8]) -> String {
    let encoded = BASE64.encode(bytes);
    encoded
        .as_bytes()
        .chunks(76)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn dot_stuff(message: &str) -> String {
    let mut output = String::with_capacity(message.len() + 16);
    for line in message.split_inclusive("\r\n") {
        if line.starts_with('.') {
            output.push('.');
        }
        output.push_str(line);
    }
    output
}

async fn authenticated_imap_session(
    account: &AccountSettings,
    password: &str,
) -> Result<Session<TlsStream<TcpStream>>> {
    let connector = tls_connector()?;
    let tcp = TcpStream::connect((&*account.imap_host, account.imap_port))
        .await
        .context("could not reach the IMAP server")?;

    let tls = if account.imap_port == 143 {
        let mut client = Client::new(tcp);
        client
            .read_response()
            .await
            .context("could not read the IMAP greeting")?
            .context("the IMAP server closed the connection")?;
        client
            .run_command_and_check_ok("STARTTLS", None)
            .await
            .context("the IMAP server did not start TLS")?;
        connector
            .connect(server_name(&account.imap_host)?, client.into_inner())
            .await
            .context("could not establish verified TLS with the IMAP server")?
    } else {
        let tls = connector
            .connect(server_name(&account.imap_host)?, tcp)
            .await
            .context("could not establish verified TLS with the IMAP server")?;
        let mut client = Client::new(tls);
        client
            .read_response()
            .await
            .context("could not read the IMAP greeting")?
            .context("the IMAP server closed the connection")?;
        return client
            .login(&account.username, password)
            .await
            .map_err(|(_error, _client)| {
                anyhow::anyhow!("IMAP login failed; check the username and password")
            });
    };

    Client::new(tls)
        .login(&account.username, password)
        .await
        .map_err(|(_error, _client)| {
            anyhow::anyhow!("IMAP login failed; check the username and password")
        })
}

fn parse_headers(
    fetched: Vec<async_imap::types::Fetch>,
    uid_validity: u32,
    account_id: &str,
    mailbox: &str,
) -> Vec<MessageSummary> {
    fetched
        .into_iter()
        .filter_map(|message| {
            let uid = message.uid?;
            let envelope = message.envelope();
            let sender = envelope
                .and_then(|envelope| envelope.from.as_ref())
                .and_then(|addresses| addresses.first())
                .map(format_address)
                .unwrap_or_else(|| "Unknown sender".to_owned());
            let subject = envelope
                .and_then(|envelope| envelope.subject.as_deref())
                .map(decode_header)
                .filter(|subject| !subject.trim().is_empty())
                .unwrap_or_else(|| "(No subject)".to_owned());
            let date = envelope
                .and_then(|envelope| envelope.date.as_deref())
                .map(decode_header)
                .unwrap_or_default();

            Some(MessageSummary {
                account_id: account_id.to_owned(),
                mailbox: mailbox.to_owned(),
                uid,
                uid_validity,
                sender,
                subject,
                date,
                size_bytes: message.size,
                is_seen: message.flags().any(|flag| matches!(flag, Flag::Seen)),
            })
        })
        .collect()
}

fn format_address(address: &Address<'_>) -> String {
    let mailbox = address
        .mailbox
        .as_deref()
        .map(decode_header)
        .unwrap_or_default();
    let host = address
        .host
        .as_deref()
        .map(decode_header)
        .unwrap_or_default();
    let email = match (mailbox.is_empty(), host.is_empty()) {
        (false, false) => format!("{mailbox}@{host}"),
        (false, true) => mailbox,
        _ => String::new(),
    };
    let name = address
        .name
        .as_deref()
        .map(decode_header)
        .unwrap_or_default();
    match (name.is_empty(), email.is_empty()) {
        (false, false) => format!("{name} <{email}>"),
        (false, true) => name,
        (true, false) => email,
        (true, true) => "Unknown sender".to_owned(),
    }
}

pub(crate) fn decode_header(bytes: &[u8]) -> String {
    let mut raw = Vec::with_capacity(bytes.len() + 12);
    raw.extend_from_slice(b"Subject: ");
    raw.extend_from_slice(bytes);
    raw.extend_from_slice(b"\r\n");
    mailparse::parse_header(&raw)
        .map(|(header, _)| header.get_value().trim().to_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(bytes).trim().to_owned())
}

async fn check_smtp(account: &AccountSettings, password: &str) -> Result<()> {
    let mut stream = smtp_authenticated_stream(account, password).await?;
    let _ = smtp_command(&mut stream, "QUIT\r\n").await;
    Ok(())
}

async fn smtp_authenticated_stream(
    account: &AccountSettings,
    password: &str,
) -> Result<BufReader<TlsStream<TcpStream>>> {
    let connector = tls_connector()?;
    let tcp = TcpStream::connect((&*account.smtp_host, account.smtp_port))
        .await
        .context("could not reach the SMTP server")?;

    let tls = if account.smtp_port == 465 {
        connector
            .connect(server_name(&account.smtp_host)?, tcp)
            .await
            .context("could not establish verified TLS with the SMTP server")?
    } else {
        let mut stream = BufReader::new(tcp);
        let greeting = read_smtp_response(&mut stream).await?;
        if greeting.code != 220 {
            bail!(
                "the SMTP server rejected the connection (code {})",
                greeting.code
            );
        }
        let ehlo = smtp_command(&mut stream, "EHLO comms.local\r\n").await?;
        require_smtp_code(&ehlo, 250, "SMTP greeting")?;
        if !ehlo.text.to_ascii_uppercase().contains("STARTTLS") {
            bail!("the SMTP server does not offer STARTTLS on this port");
        }
        let starttls = smtp_command(&mut stream, "STARTTLS\r\n").await?;
        require_smtp_code(&starttls, 220, "SMTP STARTTLS")?;
        connector
            .connect(server_name(&account.smtp_host)?, stream.into_inner())
            .await
            .context("could not establish verified TLS with the SMTP server")?
    };

    let mut stream = BufReader::new(tls);
    if account.smtp_port == 465 {
        let greeting = read_smtp_response(&mut stream).await?;
        if greeting.code != 220 {
            bail!(
                "the SMTP server rejected the TLS connection (code {})",
                greeting.code
            );
        }
    }
    let ehlo = smtp_command(&mut stream, "EHLO comms.local\r\n").await?;
    require_smtp_code(&ehlo, 250, "SMTP greeting after TLS")?;
    let capabilities = ehlo.text.to_ascii_uppercase();
    let username = account.smtp_username.as_str();

    if capabilities.contains("AUTH PLAIN") || capabilities.contains("AUTH=PLAIN") {
        let auth_material = Zeroizing::new(format!("\0{username}\0{password}"));
        let token = Zeroizing::new(BASE64.encode(auth_material.as_bytes()));
        let command = Zeroizing::new(format!("AUTH PLAIN {}\r\n", token.as_str()));
        let response = smtp_command(&mut stream, &command).await?;
        let response = if response.code == 334 {
            let response = Zeroizing::new(format!("{}\r\n", token.as_str()));
            smtp_command(&mut stream, &response).await?
        } else {
            response
        };
        require_smtp_code(&response, 235, "SMTP authentication")?;
    } else if capabilities.contains("AUTH LOGIN") || capabilities.contains("AUTH=LOGIN") {
        let response = smtp_command(&mut stream, "AUTH LOGIN\r\n").await?;
        require_smtp_code(&response, 334, "SMTP authentication challenge")?;
        let encoded_username = Zeroizing::new(BASE64.encode(username));
        let command = Zeroizing::new(format!("{}\r\n", encoded_username.as_str()));
        let response = smtp_command(&mut stream, &command).await?;
        require_smtp_code(&response, 334, "SMTP username challenge")?;
        let encoded_password = Zeroizing::new(BASE64.encode(password));
        let command = Zeroizing::new(format!("{}\r\n", encoded_password.as_str()));
        let response = smtp_command(&mut stream, &command).await?;
        require_smtp_code(&response, 235, "SMTP authentication")?;
    } else {
        bail!("the SMTP server does not offer AUTH PLAIN or AUTH LOGIN");
    }

    Ok(stream)
}

struct SmtpResponse {
    code: u16,
    text: String,
}

async fn smtp_command<S>(stream: &mut BufReader<S>, command: &str) -> Result<SmtpResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream
        .get_mut()
        .write_all(command.as_bytes())
        .await
        .context("could not write to the SMTP server")?;
    stream
        .get_mut()
        .flush()
        .await
        .context("could not flush the SMTP command")?;
    read_smtp_response(stream).await
}

async fn read_smtp_response<S>(stream: &mut BufReader<S>) -> Result<SmtpResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut response_text = String::new();
    let mut expected_code = None;
    loop {
        let mut line = String::new();
        let count = stream
            .read_line(&mut line)
            .await
            .context("could not read the SMTP server response")?;
        if count == 0 {
            bail!("the SMTP server closed the connection");
        }
        let bytes = line.as_bytes();
        if bytes.len() < 4 || !bytes[..3].iter().all(u8::is_ascii_digit) {
            bail!("the SMTP server sent an invalid response");
        }
        let code = (u16::from(bytes[0] - b'0') * 100)
            + (u16::from(bytes[1] - b'0') * 10)
            + u16::from(bytes[2] - b'0');
        if expected_code.is_some_and(|expected| expected != code) {
            bail!("the SMTP server sent inconsistent response codes");
        }
        expected_code = Some(code);
        response_text.push_str(&line);
        if line.as_bytes().get(3) != Some(&b'-') {
            break;
        }
        if response_text.len() > 16 * 1024 {
            bail!("the SMTP response exceeded the size limit");
        }
    }
    Ok(SmtpResponse {
        code: expected_code.context("the SMTP server sent an empty response")?,
        text: response_text,
    })
}

fn require_smtp_code(response: &SmtpResponse, expected: u16, step: &str) -> Result<()> {
    if response.code != expected {
        bail!(
            "{step} was rejected by the SMTP server (code {})",
            response.code
        );
    }
    Ok(())
}

fn tls_connector() -> Result<TlsConnector> {
    let roots = RootCertStore::from_iter(TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.to_owned()).context("server host is not a valid TLS name")
}
