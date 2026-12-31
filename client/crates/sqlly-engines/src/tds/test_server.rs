//! A small SQL Server for tests: it keeps track of the open transactions and
//! tells the client about them the way the real one does. It listens on this
//! machine only.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::compat::TokioAsyncWriteCompatExt;

use super::client::TdsClient;

/// What the server does with a COMMIT.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum OnCommit {
    #[default]
    Answer,
    /// It carries it out and ends the connection without an answer.
    Cut,
    /// It answers with an error and rolls back.
    Refuse,
}

/// What the server was sent and did.
#[derive(Default)]
pub struct Seen {
    pub texts: Vec<String>,
    pub committed: usize,
    pub rolled_back: usize,
    pub on_commit: OnCommit,
    /// The server answers a ROLLBACK with an error and does nothing.
    pub keeps_open: bool,
    /// The server answers every change of the setting with an error.
    pub keeps_implicit: bool,
    /// `SET IMPLICIT_TRANSACTIONS ON`.
    pub implicit: bool,
    /// How many levels are open (`@@TRANCOUNT`).
    pub open: i32,
}

impl Seen {
    /// Answers one statement. `leaves_open` is a procedure that begins a
    /// transaction and never ends it.
    fn answer(&mut self, statement: &str, out: &mut Vec<u8>) {
        let words = statement.split_whitespace().collect::<Vec<_>>().join(" ");
        let words = words.to_uppercase();
        let has = |part: &str| words.contains(part);
        if has("ROLLBACK") && self.keeps_open {
            error(out, 3971);
            return done(out, 0, None);
        }
        if has("ROLLBACK") {
            if std::mem::take(&mut self.open) > 0 {
                self.rolled_back += 1;
                out.extend(environment(10, false));
            }
            return done(out, 0, None);
        }
        if has("@@TRANCOUNT") {
            return rows(out, &[self.open]);
        }
        if has("SET IMPLICIT_TRANSACTIONS") {
            if self.keeps_implicit {
                error(out, 195);
            } else {
                self.implicit = has(" ON");
            }
            return done(out, 0, None);
        }
        if has("COMMIT") && self.on_commit == OnCommit::Refuse {
            error(out, 41305);
            if std::mem::take(&mut self.open) > 0 {
                self.rolled_back += 1;
                out.extend(environment(10, false));
            }
            return done(out, 0, None);
        }
        if has("COMMIT") {
            // Only the last COMMIT saves anything.
            if self.open > 0 {
                self.open -= 1;
                if self.open == 0 {
                    self.committed += 1;
                    out.extend(environment(9, false));
                }
            }
            return done(out, 0, None);
        }
        if words.starts_with("SET ") {
            return done(out, 0, None);
        }
        let begins = has("BEGIN TRAN") || has("LEAVES_OPEN");
        let before = self.open;
        // The statement that begins a transaction adds a level of its own.
        self.open += i32::from(begins) + i32::from(self.implicit && before == 0);
        if before == 0 && self.open > 0 {
            out.extend(environment(8, true));
        }
        if has("SELECT") || has("OUTPUT INSERTED") {
            rows(out, &[1]);
        } else if has("UPDATE") || has("DELETE") {
            done(out, 0xC5, Some(1));
        } else {
            done(out, 0, None);
        }
    }
}

/// `ENVCHANGE`: a transaction has begun (8), was committed (9) or rolled
/// back (10).
fn environment(kind: u8, begun: bool) -> Vec<u8> {
    let mut body = vec![kind];
    let number = [8, 1, 0, 0, 0, 0, 0, 0, 0];
    if begun {
        body.extend(number);
        body.push(0);
    } else {
        body.push(0);
        body.extend(number);
    }
    token(0xE3, &body)
}

fn token(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend((body.len() as u16).to_le_bytes());
    out.extend(body);
    out
}

/// `DONE` with "more to come"; the last one of an answer is [`end`].
fn done(out: &mut Vec<u8>, command: u16, count: Option<u64>) {
    let status: u16 = if count.is_some() { 0x11 } else { 0x01 };
    out.push(0xFD);
    out.extend(status.to_le_bytes());
    out.extend(command.to_le_bytes());
    out.extend(count.unwrap_or(0).to_le_bytes());
}

fn end(out: &mut Vec<u8>) {
    out.push(0xFD);
    out.extend([0; 12]);
}

/// `ERROR` of severity 16.
fn error(out: &mut Vec<u8>, number: u32) {
    let mut body = number.to_le_bytes().to_vec();
    body.extend([1, 16, 1, 0, b'e', 0, 0, 0]);
    body.extend(1u32.to_le_bytes());
    out.extend(token(0xAA, &body));
}

/// One result set with an `int` column.
fn rows(out: &mut Vec<u8>, values: &[i32]) {
    out.push(0x81);
    out.extend(1u16.to_le_bytes());
    out.extend([0; 4]);
    out.extend(1u16.to_le_bytes());
    out.extend([0x26, 4, 0]);
    for value in values {
        out.extend([0xD1, 4]);
        out.extend(value.to_le_bytes());
    }
    done(out, 0xC1, Some(values.len() as u64));
}

/// One message, over as many packets as it takes: its kind and content.
async fn receive(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut content = Vec::new();
    loop {
        let mut header = [0; 8];
        stream.read_exact(&mut header).await.ok()?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let mut part = vec![0; length.checked_sub(8)?];
        stream.read_exact(&mut part).await.ok()?;
        content.extend(part);
        if header[1] & 1 == 1 {
            return Some((header[0], content));
        }
    }
}

async fn send(stream: &mut TcpStream, content: &[u8], last: bool) -> Option<()> {
    let length = u16::try_from(content.len() + 8).ok()?.to_be_bytes();
    let mut packet = vec![4, u8::from(last), length[0], length[1], 0, 57, 1, 0];
    packet.extend(content);
    stream.write_all(&packet).await.ok()
}

fn utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    String::from_utf16_lossy(&units)
}

async fn serve(mut stream: TcpStream, seen: Arc<Mutex<Seen>>) -> Option<()> {
    while let Some((kind, content)) = receive(&mut stream).await {
        let mut out = Vec::new();
        let mut last = true;
        match kind {
            // The version, and that there is no encryption here.
            0x12 => out.extend([0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 0xFF, 16, 0, 0, 0, 0, 0, 2]),
            0x10 => {
                let mut body = vec![1, 0x74, 0, 0, 4, 1, b't', 0];
                body.extend([0; 4]);
                out.extend(token(0xAD, &body));
                end(&mut out);
            }
            _ => {
                let text = if kind == 1 {
                    let headers = u32::from_le_bytes(content[..4].try_into().ok()?);
                    utf16(&content[headers as usize..])
                } else {
                    // A call with parameters; the text starts anywhere in it.
                    utf16(&content) + &utf16(&content[1..])
                };
                let mut seen = seen.lock().unwrap();
                if kind == 1 {
                    for statement in text.split(';').filter(|s| !s.trim().is_empty()) {
                        seen.answer(statement, &mut out);
                    }
                } else {
                    let before = seen.open;
                    seen.answer(&text, &mut out);
                    // A call has to end with as many transactions as it found.
                    if seen.open != before {
                        error(&mut out, 266);
                    }
                }
                // The rest of the answer never comes.
                last = !text.to_uppercase().contains("ENDLESS");
                if last {
                    end(&mut out);
                } else {
                    rows(&mut out, &[1]);
                }
                let cut = text.contains("COMMIT") && seen.on_commit == OnCommit::Cut;
                seen.texts.push(text);
                if cut {
                    return None;
                }
            }
        }
        send(&mut stream, &out, last).await?;
    }
    Some(())
}

/// A server for one connection, and that connection.
pub async fn connected() -> (TdsClient, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let state = seen.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve(stream, state).await;
    });
    let mut profile = sqlly_core::ConnectionProfile::sql_login(
        "t",
        "127.0.0.1",
        "sa",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "pw".into(),
        },
    );
    profile.port = port;
    let dial = crate::ssh::TunnelManager::global()
        .dial(&profile)
        .await
        .unwrap();
    let mut config = tiberius::Config::new();
    config.encryption(tiberius::EncryptionLevel::NotSupported);
    config.authentication(tiberius::AuthMethod::sql_server("sa", "pw"));
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let connection = tiberius::Client::connect(config, stream.compat_write())
        .await
        .expect("the test server answers the login");
    (TdsClient::new(connection, dial), seen)
}
