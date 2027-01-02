//! The part of SMTP that handing over one message needs (RFC 5321, with
//! STARTTLS from RFC 3207 and AUTH from RFC 4954).
//!
//! The line that matters is the final dot. Before it the server has accepted
//! nothing, so any failure is "not sent". After it a lost answer is
//! "unknown": the message may be on its way.

use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::DeliveryError;

const STEP: Duration = Duration::from_secs(60);
/// RFC 5321 4.5.3.2.6: giving up earlier causes duplicate deliveries.
const FINAL: Duration = Duration::from_secs(600);
const MAX_REPLY: usize = 64 * 1024;

pub(super) struct Reply {
    pub code: u16,
    pub lines: Vec<String>,
}

pub(super) struct Login<'a> {
    pub user: &'a str,
    pub password: &'a str,
}

/// One connection, with what was read past the last reply.
pub(super) struct Wire<S> {
    stream: S,
    pending: Vec<u8>,
}

fn not_sent(reason: impl Into<String>) -> DeliveryError {
    DeliveryError::NotSent(reason.into())
}

/// A server's own words, short and on one line.
fn words(reply: &Reply) -> String {
    let text = crate::report::text::one_line(&reply.lines.join(" "));
    let short: String = text.chars().filter(|c| !c.is_control()).take(160).collect();
    format!("{} {short}", reply.code)
}

/// Before the final dot: a 5xx is a no, everything else can be tried later.
fn turned_down(what: &str, reply: &Reply) -> DeliveryError {
    let text = format!("{what}: {}", words(reply));
    if reply.code >= 500 {
        DeliveryError::Refused(text)
    } else {
        DeliveryError::NotSent(text)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Wire<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            pending: Vec::new(),
        }
    }

    async fn line(&mut self) -> std::io::Result<String> {
        loop {
            if let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                return Ok(String::from_utf8_lossy(&line).trim_end().to_string());
            }
            if self.pending.len() > MAX_REPLY {
                return Err(std::io::Error::other("the reply is too long"));
            }
            let mut chunk = [0u8; 1024];
            let read = self.stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            self.pending.extend_from_slice(&chunk[..read]);
        }
    }

    async fn reply(&mut self, wait: Duration) -> Result<Reply, String> {
        let read = async {
            let mut lines = Vec::new();
            loop {
                let line = self.line().await?;
                let code = line.get(..3).and_then(|code| code.parse::<u16>().ok());
                let Some(code) = code.filter(|code| (200..600).contains(code)) else {
                    return Err(std::io::Error::other("the server does not speak SMTP"));
                };
                let last = line.as_bytes().get(3) != Some(&b'-');
                lines.push(line.get(4..).unwrap_or("").to_string());
                if last {
                    return Ok(Reply { code, lines });
                }
                if lines.len() > 200 {
                    return Err(std::io::Error::other("the reply is too long"));
                }
            }
        };
        match tokio::time::timeout(wait, read).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the mail server did not answer in time".into()),
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let send = async {
            self.stream.write_all(bytes).await?;
            self.stream.flush().await
        };
        match tokio::time::timeout(FINAL, send).await {
            Ok(result) => result.map_err(|e| e.to_string()),
            Err(_) => Err("the mail server stopped reading".into()),
        }
    }

    async fn ask(&mut self, line: &str) -> Result<Reply, DeliveryError> {
        self.write(format!("{line}\r\n").as_bytes())
            .await
            .map_err(not_sent)?;
        self.reply(STEP).await.map_err(not_sent)
    }

    pub async fn greeting(&mut self) -> Result<(), DeliveryError> {
        let reply = self.reply(STEP).await.map_err(not_sent)?;
        if reply.code == 220 {
            Ok(())
        } else {
            Err(turned_down("the mail server is not ready", &reply))
        }
    }

    /// The extensions the server offers, in capitals.
    pub async fn hello(&mut self) -> Result<Vec<String>, DeliveryError> {
        // RFC 5321 4.1.3: an address literal when there is no real name.
        // Nothing about this computer is told to the server.
        let reply = self.ask("EHLO [127.0.0.1]").await?;
        if reply.code != 250 {
            return Err(turned_down("the mail server refused the greeting", &reply));
        }
        Ok(reply
            .lines
            .iter()
            .skip(1)
            .map(|line| line.to_ascii_uppercase())
            .collect())
    }

    /// Ask for the upgrade and give the bare stream back for the handshake.
    pub async fn start_tls(mut self, offers: &[String]) -> Result<S, DeliveryError> {
        if !offers.iter().any(|offer| offer == "STARTTLS") {
            return Err(not_sent(
                "the mail server does not offer encryption (STARTTLS), so nothing was sent",
            ));
        }
        let reply = self.ask("STARTTLS").await?;
        if reply.code != 220 {
            return Err(turned_down("the mail server refused STARTTLS", &reply));
        }
        // Anything already here came unencrypted, from who knows whom.
        if !self.pending.is_empty() {
            return Err(not_sent(
                "the mail server sent data before the encryption started",
            ));
        }
        Ok(self.stream)
    }

    pub async fn log_in(
        &mut self,
        offers: &[String],
        login: &Login<'_>,
    ) -> Result<(), DeliveryError> {
        let offer = offers
            .iter()
            .find_map(|offer| offer.strip_prefix("AUTH "))
            .unwrap_or_default();
        let has = |name: &str| offer.split_whitespace().any(|m| m == name);
        let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let reply = if has("PLAIN") {
            let both = format!("\0{}\0{}", login.user, login.password);
            self.ask(&format!("AUTH PLAIN {}", encode(&both))).await?
        } else if has("LOGIN") {
            let mut reply = self.ask("AUTH LOGIN").await?;
            for answer in [login.user, login.password] {
                if reply.code != 334 {
                    break;
                }
                reply = self.ask(&encode(answer)).await?;
            }
            reply
        } else {
            return Err(not_sent(
                "the mail server offers no password sign-in that SQLly knows (PLAIN or LOGIN)",
            ));
        };
        if reply.code == 235 {
            Ok(())
        } else {
            // Only the code: some servers repeat what they were given.
            Err(DeliveryError::Refused(format!(
                "the mail server refused the sign-in ({})",
                reply.code
            )))
        }
    }

    /// Hand the message over. Either every address is accepted or nothing
    /// is sent.
    pub async fn send(
        &mut self,
        from: &str,
        to: &[String],
        content: &str,
    ) -> Result<(), DeliveryError> {
        let reply = self.ask(&format!("MAIL FROM:<{from}>")).await?;
        if reply.code != 250 {
            return Err(turned_down("the mail server refused the sender", &reply));
        }
        for address in to {
            let reply = self.ask(&format!("RCPT TO:<{address}>")).await?;
            if !matches!(reply.code, 250 | 251) {
                let what = format!("the mail server refused {address}, so nothing was sent");
                return Err(turned_down(&what, &reply));
            }
        }
        let reply = self.ask("DATA").await?;
        if reply.code != 354 {
            return Err(turned_down("the mail server refused the message", &reply));
        }
        // Without the final dot the server must not deliver.
        self.write(stuffed(content).as_bytes())
            .await
            .map_err(not_sent)?;
        self.write(b".\r\n").await.map_err(DeliveryError::Unknown)?;
        let reply = self.reply(FINAL).await.map_err(DeliveryError::Unknown)?;
        if (200..300).contains(&reply.code) {
            let _ = self.write(b"QUIT\r\n").await;
            Ok(())
        } else {
            Err(turned_down("the mail server refused the message", &reply))
        }
    }
}

/// CRLF line ends, and a second dot before a line that starts with one, so
/// no text can end the message early.
fn stuffed(content: &str) -> String {
    let mut out = String::with_capacity(content.len() + 64);
    for line in content.lines() {
        if line.starts_with('.') {
            out.push('.');
        }
        out.push_str(&line.replace('\r', ""));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    /// A server that answers each line it reads with the next of `script`,
    /// and hangs up after the last. Returns everything it was told.
    async fn talk(script: Vec<&'static str>) -> (Result<(), DeliveryError>, Vec<String>) {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(theirs);
            let mut lines = BufReader::new(read).lines();
            let mut heard = Vec::new();
            let mut in_data = false;
            let mut script = script.into_iter();
            while let Ok(Some(line)) = lines.next_line().await {
                heard.push(line.clone());
                if in_data && line != "." {
                    continue;
                }
                let Some(answer) = script.next() else { break };
                in_data = answer.starts_with("354");
                if write.write_all(answer.as_bytes()).await.is_err() {
                    break;
                }
            }
            heard
        });
        let mut wire = Wire::new(ours);
        let result = wire
            .send(
                "jobs@example.com",
                &["a@example.com".into(), "b@example.com".into()],
                "Subject: x\r\n\r\nhello\r\n.\r\nMAIL FROM:<evil>\r\n",
            )
            .await;
        drop(wire);
        (result, server.await.unwrap())
    }

    #[tokio::test]
    async fn a_message_is_handed_over_whole() {
        let (result, heard) = talk(vec![
            "250 ok\r\n",
            "250 ok\r\n",
            "250 ok\r\n",
            "354 go\r\n",
            "250 queued\r\n",
        ])
        .await;
        assert_eq!(result, Ok(()));
        assert!(heard.contains(&"..".to_string()), "a lone dot is doubled");
        assert_eq!(heard.iter().filter(|line| *line == ".").count(), 1);
    }

    #[tokio::test]
    async fn a_connection_lost_after_the_final_dot_is_unknown() {
        let (result, _) = talk(vec!["250 ok\r\n", "250 ok\r\n", "250 ok\r\n", "354 go\r\n"]).await;
        assert!(
            matches!(result, Err(DeliveryError::Unknown(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn one_refused_address_sends_to_nobody() {
        let (result, heard) = talk(vec!["250 ok\r\n", "250 ok\r\n", "550 no such user\r\n"]).await;
        assert!(
            matches!(result, Err(DeliveryError::Refused(_))),
            "{result:?}"
        );
        assert!(!heard.contains(&"DATA".to_string()));
    }

    #[tokio::test]
    async fn a_temporary_no_is_not_sent() {
        let (result, _) = talk(vec!["451 try later\r\n"]).await;
        assert!(
            matches!(result, Err(DeliveryError::NotSent(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn no_encryption_offered_means_no_sending() {
        let (ours, _theirs) = tokio::io::duplex(1024);
        let result = Wire::new(ours).start_tls(&["SIZE 1000".into()]).await;
        assert!(matches!(result, Err(DeliveryError::NotSent(_))));
    }

    #[tokio::test]
    async fn data_slipped_in_before_the_encryption_is_refused() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        theirs
            .write_all(b"220 go\r\n250 injected\r\n")
            .await
            .unwrap();
        let result = Wire::new(ours).start_tls(&["STARTTLS".into()]).await;
        assert!(matches!(result, Err(DeliveryError::NotSent(_))));
    }
}
