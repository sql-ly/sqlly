//! Email through the user's own mail server.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rustls::pki_types::ServerName;
use sqlly_ai::outbound::{Feature, NotSent, Verdict, admit};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::secret::{MailSecurity, Mailbox};
use super::smtp::{Login, Wire};
use super::{DeliveryError, Failed, Message, layout, secret};
use crate::media_lab::is_forbidden_address;
use crate::report::markdown;
use crate::report::text::{html_escape, safe_link};

fn not_sent(reason: impl Into<String>) -> DeliveryError {
    DeliveryError::NotSent(reason.into())
}

/// An address that cannot break out of a command or header line.
fn check_address(address: &str) -> Result<(), DeliveryError> {
    let fine = address.len() <= 254
        && address
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && host.len() > 2)
        && address
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>' | b',' | b';' | b'"'));
    if fine {
        Ok(())
    } else {
        Err(not_sent(format!(
            "'{}' is not a mail address SQLly can send to",
            address.escape_debug()
        )))
    }
}

pub(super) fn check_mailbox(mailbox: &Mailbox) -> Result<(), DeliveryError> {
    check_address(&mailbox.from)?;
    if mailbox.host.trim().is_empty() {
        return Err(not_sent("the mail server's host is missing"));
    }
    if mailbox.user.is_some() != mailbox.password.is_some() {
        return Err(not_sent("the mail sign-in needs both user and password"));
    }
    if mailbox.security == MailSecurity::None && (mailbox.user.is_some() || !mailbox.allow_private)
    {
        return Err(not_sent(
            "mail without encryption is only sent inside a private network (allow_private) and without a password",
        ));
    }
    Ok(())
}

/// Non-ASCII header text in encoded words of at most 75 characters.
fn header_text(text: &str) -> String {
    let text = crate::report::text::one_line(text);
    if text.is_ascii() && text.len() < 900 && !text.chars().any(char::is_control) {
        return text;
    }
    let mut words = Vec::new();
    let mut piece = String::new();
    let mut flush = |piece: &mut String| {
        if !piece.is_empty() {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&*piece);
            words.push(format!("=?UTF-8?B?{encoded}?="));
            piece.clear();
        }
    };
    for c in text.chars().filter(|c| !c.is_control()) {
        // 45 bytes make 60 base64 characters.
        if piece.len() + c.len_utf8() > 45 {
            flush(&mut piece);
        }
        piece.push(c);
    }
    flush(&mut piece);
    words.join("\r\n ")
}

/// Base64 in lines of 76 characters.
fn wrapped(bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 38 + 2);
    let mut rest = encoded.as_str();
    while rest.len() > 76 {
        let (line, tail) = rest.split_at(76);
        out.push_str(line);
        out.push_str("\r\n");
        rest = tail;
    }
    out.push_str(rest);
    out.push_str("\r\n");
    out
}

/// A file name safe inside a quoted header value.
fn file_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect()
}

fn media_type(text: &str) -> &str {
    let fine = text.split_once('/').is_some()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'+' | b'.'));
    if fine {
        text
    } else {
        "application/octet-stream"
    }
}

/// The whole message. `id` makes the boundaries and the Message-ID.
fn compose(from: &str, to: &[String], message: &Message, date: &str, id: &str) -> String {
    let blocks = markdown::parse(&message.markdown).blocks;
    let link = message.link.as_deref().and_then(safe_link);
    let mut plain = format!("{}\n\n{}\n", message.title, layout::text(&blocks));
    let mut page = format!(
        "<html><body style=\"font-family:sans-serif\"><h2>{}</h2>\n{}",
        html_escape(&message.title),
        layout::html(&blocks)
    );
    for (index, file) in message.attachments.iter().enumerate() {
        if file.media_type.starts_with("image/") {
            page.push_str(&format!(
                "<p><img src=\"cid:file{index}.{id}@sqlly\" alt=\"{}\"></p>\n",
                html_escape(&file.file_name)
            ));
        }
    }
    if let Some(link) = &link {
        plain.push_str(&format!("\n{link}\n"));
        let link = html_escape(link);
        page.push_str(&format!("<p><a href=\"{link}\">{link}</a></p>\n"));
    }
    page.push_str("</body></html>\n");

    let domain = from.split_once('@').map_or("sqlly", |(_, host)| host);
    let mut out = format!(
        "Date: {date}\r\nFrom: <{from}>\r\nTo: {}\r\nMessage-ID: <{id}@{domain}>\r\nSubject: {}\r\nAuto-Submitted: auto-generated\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"mixed-{id}\"\r\n\r\n",
        to.iter()
            .map(|address| format!("<{address}>"))
            .collect::<Vec<_>>()
            .join(",\r\n "),
        header_text(&message.title),
    );
    out.push_str(&format!(
        "--mixed-{id}\r\nContent-Type: multipart/alternative; boundary=\"text-{id}\"\r\n\r\n"
    ));
    for (kind, body) in [("plain", &plain), ("html", &page)] {
        out.push_str(&format!(
            "--text-{id}\r\nContent-Type: text/{kind}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            wrapped(body.as_bytes())
        ));
    }
    out.push_str(&format!("--text-{id}--\r\n"));
    for (index, file) in message.attachments.iter().enumerate() {
        out.push_str(&format!(
            "--mixed-{id}\r\nContent-Type: {}\r\nContent-Transfer-Encoding: base64\r\nContent-ID: <file{index}.{id}@sqlly>\r\nContent-Disposition: attachment; filename=\"{}\"\r\n\r\n{}",
            media_type(&file.media_type),
            file_name(&file.file_name),
            wrapped(&file.bytes)
        ));
    }
    out.push_str(&format!("--mixed-{id}--\r\n"));
    out
}

fn connector() -> Result<TlsConnector, DeliveryError> {
    let failed = |e: rustls::Error| not_sent(format!("encryption could not be set up: {e}"));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    // The computer's own certificate store, so a company's mail server works.
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone()).map_err(failed)?;
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(failed)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn encrypt(
    host: &str,
    stream: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, DeliveryError> {
    let name = ServerName::try_from(host.to_string())
        .map_err(|_| not_sent("the mail server's host is not a valid name"))?;
    let connecting = connector()?.connect(name, stream);
    match tokio::time::timeout(Duration::from_secs(30), connecting).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(not_sent(format!(
            "the encrypted connection to the mail server failed: {e}"
        ))),
        Err(_) => Err(not_sent("the mail server did not finish the encryption")),
    }
}

/// Connect to an address that was checked, never to the name again.
async fn connect(mailbox: &Mailbox) -> Result<TcpStream, Failed> {
    let port = mailbox.port.unwrap_or(match mailbox.security {
        MailSecurity::Tls => 465,
        MailSecurity::Starttls => 587,
        MailSecurity::None => 25,
    });
    let later = |reason: &str| Failed {
        error: not_sent(reason),
        again_after: Some(Duration::from_secs(2)),
    };
    let host = mailbox.host.trim();
    if admit(Feature::Webhooks, host) == Verdict::Block {
        return Err(DeliveryError::NotSent(NotSent::Offline.to_string()).into());
    }
    let addresses: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| later("the mail server's name could not be found"))?
        .collect();
    if !mailbox.allow_private && addresses.iter().any(|a| is_forbidden_address(a.ip())) {
        return Err(not_sent(
            "the mail server is a private or local address; allow it for this channel if that is what you want",
        )
        .into());
    }
    match tokio::time::timeout(
        Duration::from_secs(20),
        TcpStream::connect(addresses.as_slice()),
    )
    .await
    {
        Ok(Ok(stream)) => Ok(stream),
        _ => Err(later("could not connect to the mail server")),
    }
}

async fn hand_over<S: AsyncRead + AsyncWrite + Unpin>(
    wire: &mut Wire<S>,
    mailbox: &Mailbox,
    to: &[String],
    content: &str,
) -> Result<(), DeliveryError> {
    let offers = wire.hello().await?;
    if let (Some(user), Some(password)) = (&mailbox.user, &mailbox.password) {
        wire.log_in(&offers, &Login { user, password }).await?;
    }
    wire.send(&mailbox.from, to, content).await
}

pub(super) async fn send(saved: &str, to: &[String], message: &Message) -> Result<(), Failed> {
    let mailbox = secret::mailbox(saved)?;
    check_mailbox(&mailbox)?;
    if to.is_empty() {
        return Err(not_sent("the channel names no recipient").into());
    }
    for address in to {
        check_address(address)?;
    }
    let content = compose(
        &mailbox.from,
        to,
        message,
        &chrono::Utc::now().to_rfc2822(),
        &uuid::Uuid::new_v4().simple().to_string(),
    );
    let stream = connect(&mailbox).await?;
    let host = mailbox.host.trim();
    match mailbox.security {
        MailSecurity::Tls => {
            let mut wire = Wire::new(encrypt(host, stream).await?);
            wire.greeting().await?;
            hand_over(&mut wire, &mailbox, to, &content).await?;
        }
        MailSecurity::Starttls => {
            let mut wire = Wire::new(stream);
            wire.greeting().await?;
            let offers = wire.hello().await?;
            let stream = wire.start_tls(&offers).await?;
            let mut wire = Wire::new(encrypt(host, stream).await?);
            hand_over(&mut wire, &mailbox, to, &content).await?;
        }
        MailSecurity::None => {
            let mut wire = Wire::new(stream);
            wire.greeting().await?;
            hand_over(&mut wire, &mailbox, to, &content).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::Attachment;

    #[tokio::test]
    async fn offline_no_mail_server_is_looked_up() {
        let _offline = sqlly_ai::outbound::OfflineHere::start();
        let mailbox = secret::mailbox(
            r#"{"host":"mail.example.invalid","security":"tls","from":"a@example.com"}"#,
        )
        .ok()
        .unwrap();
        let failed = connect(&mailbox).await.unwrap_err();
        assert_eq!(
            failed.error,
            DeliveryError::NotSent(NotSent::Offline.to_string())
        );
        assert_eq!(failed.again_after, None);
    }

    #[test]
    fn an_address_cannot_add_commands_or_recipients() {
        assert!(check_address("ops@example.com").is_ok());
        for bad in [
            "ops@example.com>\r\nRCPT TO:<evil@example.com",
            "ops@example.com, evil@example.com",
            "ops example.com",
            "@example.com",
            "",
        ] {
            assert!(check_address(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_password_never_goes_over_an_open_line() {
        let mailbox = |json: &str| secret::mailbox(json).ok().unwrap();
        let open = mailbox(
            r#"{"host":"mail","security":"none","user":"u","password":"p","from":"a@example.com","allow_private":true}"#,
        );
        assert!(check_mailbox(&open).is_err());
        let internal = mailbox(
            r#"{"host":"mail","security":"none","from":"a@example.com","allow_private":true}"#,
        );
        assert!(check_mailbox(&internal).is_ok());
    }

    #[test]
    fn a_title_cannot_add_headers() {
        let message = Message {
            title: "Orders\r\nBcc: evil@example.com – späť".into(),
            markdown: "body".into(),
            attachments: vec![Attachment {
                file_name: "a\".png\r\nX: y".into(),
                media_type: "image/png\r\nX: y".into(),
                bytes: vec![0; 200],
            }],
            ..Message::default()
        };
        let mail = compose(
            "jobs@example.com",
            &["ops@example.com".into()],
            &message,
            "Sun, 27 Dec 2026 10:00:00 +0000",
            "abc",
        );
        assert!(!mail.contains("\r\nBcc:"), "{mail}");
        assert!(!mail.contains("\r\nX: y"), "{mail}");
        assert!(mail.lines().all(|line| line.len() < 900));
        assert!(mail.ends_with("--mixed-abc--\r\n"));
        assert!(mail.is_ascii());
    }

    #[test]
    fn long_foreign_titles_become_short_encoded_words() {
        let encoded = header_text(&"ünïcödé ".repeat(20));
        assert!(
            encoded.split("\r\n ").all(|word| word.len() <= 75),
            "{encoded}"
        );
    }
}
