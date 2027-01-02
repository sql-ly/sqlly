//! A copy of the log for a log system: syslog over TCP or TLS, or a webhook.
//!
//! The log on disk is the queue. Each target keeps the place it has read up
//! to and moves it only after a batch was taken, so a target that is down, a
//! restart or a crash loses nothing: sending goes on from there. The price is
//! that a batch may arrive twice; entry numbers and hashes tell. Nothing here
//! runs on the path that records an entry.
//!
//! Syslog has no acknowledgement (RFC 5425 says so). A batch counts as sent
//! when the collector kept the connection open until every byte was out, and
//! closed it after we did. One that closes early, or never, gets the batch
//! again.
//!
//! Where the chain does not continue at the target's place, the target is
//! told with an `audit.chain_break` line, and every line after it still goes
//! out.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sqlly_ai::outbound::{Client, Feature, NotSent, Verdict, admit, error_text, is_blocked};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use uuid::Uuid;

use super::store::{GENESIS, Snapshot, unseal};
use super::{AuditAction, AuditEntry, AuditError, Trail};
use crate::notebook_security::messages::private_fs;

const TARGETS_FILE: &str = "targets.json";
const KEYRING_SERVICE: &str = "SQLLY.audit-forward";
const BATCH_LINES: usize = 500;
const BATCH_BYTES: usize = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);
/// How long a syslog collector may take to close after the last byte.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// How long to look for a collector that hangs up before we do.
const EARLY_CLOSE_WAIT: Duration = Duration::from_millis(300);
const POLL: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookFormat {
    /// One entry per line, as stored.
    JsonLines,
    /// Splunk HTTP Event Collector, `/services/collector/event`.
    SplunkHec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetKind {
    Syslog {
        host: String,
        port: u16,
        tls: bool,
        /// PEM file of the authority that signed the collector's
        /// certificate; the public ones otherwise.
        ca_file: Option<PathBuf>,
    },
    /// The address can hold a token, so it is in the credential store and
    /// only its host is here.
    Webhook { host: String, format: WebhookFormat },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub id: Uuid,
    #[serde(flatten)]
    pub kind: TargetKind,
}

impl Target {
    /// `tls://siem.example.com:6514`, or a webhook's host.
    pub fn label(&self) -> String {
        match &self.kind {
            TargetKind::Syslog {
                host, port, tls, ..
            } => {
                let scheme = if *tls { "tls" } else { "tcp" };
                if host.contains(':') {
                    format!("{scheme}://[{host}]:{port}")
                } else {
                    format!("{scheme}://{host}:{port}")
                }
            }
            TargetKind::Webhook { host, .. } => format!("https://{host}"),
        }
    }
}

/// What a webhook needs and nobody else may read.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookSecret {
    pub url: String,
    /// The whole value of the `Authorization` header.
    pub authorization: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ForwardError {
    #[error(transparent)]
    Log(#[from] AuditError),
    #[error("{0}")]
    BadAddress(String),
    #[error("the webhook's address is not in the credential store: {0}")]
    Secret(String),
    #[error("not sent: {0}")]
    Unreachable(String),
    #[error("the webhook answered {0}")]
    Refused(u16),
    #[error("another SQLly process is sending to this target now")]
    Busy,
}

/// Where webhook secrets are kept.
pub trait SecretStore: Send + Sync {
    fn load(&self, id: Uuid) -> Result<WebhookSecret, ForwardError>;
    fn save(&self, id: Uuid, secret: &WebhookSecret) -> Result<(), ForwardError>;
    fn remove(&self, id: Uuid) -> Result<(), ForwardError>;
}

pub struct KeyringSecrets;

fn entry(id: Uuid) -> Result<keyring::Entry, ForwardError> {
    keyring::Entry::new(KEYRING_SERVICE, &id.to_string())
        .map_err(|e| ForwardError::Secret(e.to_string()))
}

impl SecretStore for KeyringSecrets {
    fn load(&self, id: Uuid) -> Result<WebhookSecret, ForwardError> {
        let text = entry(id)?
            .get_password()
            .map_err(|e| ForwardError::Secret(e.to_string()))?;
        serde_json::from_str(&text)
            .map_err(|_| ForwardError::Secret("it cannot be read".to_string()))
    }

    fn save(&self, id: Uuid, secret: &WebhookSecret) -> Result<(), ForwardError> {
        let text =
            serde_json::to_string(secret).map_err(|e| ForwardError::Secret(e.to_string()))?;
        entry(id)?
            .set_password(&text)
            .map_err(|e| ForwardError::Secret(e.to_string()))
    }

    fn remove(&self, id: Uuid) -> Result<(), ForwardError> {
        match entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(ForwardError::Secret(e.to_string())),
        }
    }
}

/// Read an address as people type it: `tcp://host[:601]`,
/// `tls://host[:6514]` or `https://…`. `authorization` is a token or the
/// whole header value.
pub fn parse_address(
    text: &str,
    ca_file: Option<PathBuf>,
    format: WebhookFormat,
    authorization: Option<String>,
) -> Result<(TargetKind, Option<WebhookSecret>), ForwardError> {
    let text = text.trim();
    let bad = |why: &str| ForwardError::BadAddress(why.to_string());
    let url = url::Url::parse(text)
        .map_err(|_| bad("use tcp://host:port, tls://host:port or https://…"))?;
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| bad("the address has no host"))?
        .trim_matches(['[', ']'])
        .to_string();
    match url.scheme() {
        "udp" => Err(bad(
            "syslog over UDP loses entries without a trace, so it is not offered; use tcp:// or tls://",
        )),
        scheme @ ("tcp" | "tls") => {
            let tls = scheme == "tls";
            if !url.username().is_empty()
                || !matches!(url.path(), "" | "/")
                || url.query().is_some()
            {
                return Err(bad("a syslog address is only a host and a port"));
            }
            if ca_file.is_some() && !tls {
                return Err(bad("a CA file needs a tls:// address"));
            }
            let port = url.port().unwrap_or(if tls { 6514 } else { 601 });
            Ok((
                TargetKind::Syslog {
                    host,
                    port,
                    tls,
                    ca_file,
                },
                None,
            ))
        }
        "https" => Ok((
            TargetKind::Webhook { host, format },
            Some(WebhookSecret {
                url: text.to_string(),
                authorization: authorization
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .map(|a| match format {
                        // A bare token gets the word its receiver expects.
                        _ if a.contains(' ') => a,
                        WebhookFormat::SplunkHec => format!("Splunk {a}"),
                        WebhookFormat::JsonLines => format!("Bearer {a}"),
                    }),
            }),
        )),
        "http" => Err(bad(
            "a webhook needs https://, or anyone on the way can read the log",
        )),
        _ => Err(bad("use tcp://host:port, tls://host:port or https://…")),
    }
}

pub fn load_targets(trail: &Trail) -> Result<Vec<Target>, AuditError> {
    let path = trail.dir().join(TARGETS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| AuditError::io(&path, &e.into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(AuditError::io(&path, &e)),
    }
}

fn save_targets(trail: &Trail, targets: &[Target]) -> Result<(), AuditError> {
    let path = trail.dir().join(TARGETS_FILE);
    serde_json::to_vec_pretty(targets)
        .map_err(std::io::Error::from)
        .and_then(|bytes| private_fs::write_atomic(&path, &bytes))
        .map_err(|e| AuditError::io(&path, &e))
}

/// Whether both lead to one receiver, which would get every entry twice.
fn same_place(
    known: &Target,
    new: &Target,
    secrets: &dyn SecretStore,
    secret: Option<&WebhookSecret>,
) -> bool {
    if known.label() != new.label() {
        return false;
    }
    // One host can have several webhooks.
    secret.is_none_or(|new| {
        secrets
            .load(known.id)
            .is_ok_and(|known| known.url == new.url)
    })
}

/// Add a target, which then gets the whole log from its first entry.
pub fn add_target(
    trail: &Trail,
    secrets: &dyn SecretStore,
    kind: TargetKind,
    secret: Option<&WebhookSecret>,
) -> Result<Target, ForwardError> {
    let target = Target {
        id: Uuid::new_v4(),
        kind,
    };
    let mut targets = load_targets(trail)?;
    if targets
        .iter()
        .any(|t| same_place(t, &target, secrets, secret))
    {
        return Err(ForwardError::BadAddress(format!(
            "the log goes to {} already; remove that one first",
            target.label()
        )));
    }
    trail.append(
        AuditEntry::new(AuditAction::Delivery)
            .subject(format!("Log copy to {} added", target.label())),
    )?;
    if let Some(secret) = secret {
        secrets.save(target.id, secret)?;
    }
    targets.push(target.clone());
    save_targets(trail, &targets)?;
    Ok(target)
}

pub fn remove_target(
    trail: &Trail,
    secrets: &dyn SecretStore,
    id: Uuid,
) -> Result<(), ForwardError> {
    let mut targets = load_targets(trail)?;
    let Some(at) = targets.iter().position(|t| t.id == id) else {
        return Ok(());
    };
    let target = targets.remove(at);
    trail.append(
        AuditEntry::new(AuditAction::Delivery)
            .subject(format!("Log copy to {} removed", target.label())),
    )?;
    save_targets(trail, &targets)?;
    if matches!(target.kind, TargetKind::Webhook { .. }) {
        secrets.remove(id)?;
    }
    let _ = std::fs::remove_file(state_path(trail, id));
    Ok(())
}

/// The place in the log a target has everything up to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Cursor {
    segment: u32,
    offset: u64,
    seq: u64,
    hash: String,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            segment: 1,
            offset: 0,
            seq: 0,
            hash: GENESIS.to_string(),
        }
    }
}

/// How a target is doing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    cursor: Cursor,
    pub last_sent: Option<DateTime<Utc>>,
    /// Why the last attempt failed; `None` after one that worked.
    pub last_error: Option<String>,
}

impl Status {
    /// The newest entry the target has.
    pub fn sent_up_to(&self) -> u64 {
        self.cursor.seq
    }
}

fn state_path(trail: &Trail, id: Uuid) -> PathBuf {
    trail.dir().join(format!("forward-{id}.json"))
}

/// A missing or damaged state starts over: twice is better than never.
pub fn status(trail: &Trail, id: Uuid) -> Status {
    std::fs::read(state_path(trail, id))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_status(trail: &Trail, id: Uuid, status: &Status) -> Result<(), AuditError> {
    let path = state_path(trail, id);
    serde_json::to_vec(status)
        .map_err(std::io::Error::from)
        .and_then(|bytes| private_fs::write_atomic(&path, &bytes))
        .map_err(|e| AuditError::io(&path, &e))
}

#[derive(Debug, PartialEq, Eq)]
struct Batch {
    lines: Vec<String>,
    end: Cursor,
}

/// The next lines after `cursor`; `None` when the target has them all.
fn next_batch(trail: &Trail, cursor: &Cursor) -> Result<Option<Batch>, AuditError> {
    let snapshot = trail.snapshot()?;
    if snapshot
        .head
        .as_ref()
        .is_some_and(|h| h.seq == cursor.seq && h.hash == cursor.hash)
    {
        return Ok(None);
    }
    if !place_is_valid(&snapshot, cursor)? {
        return Ok(Some(Batch {
            lines: vec![chain_break(
                cursor,
                "the log is shorter than it was; it is sent again from the start",
                None,
            )],
            end: Cursor::default(),
        }));
    }
    let mut lines = Vec::new();
    let mut bytes = 0;
    let mut end = cursor.clone();
    for (segment, path, len) in &snapshot.files {
        if *segment < end.segment {
            continue;
        }
        if *segment > end.segment {
            end.segment = *segment;
            end.offset = 0;
        }
        let io = |e: std::io::Error| AuditError::io(path, &e);
        let mut reader = open_at(path, end.offset, *len).map_err(io)?;
        let mut line = Vec::new();
        loop {
            line.clear();
            reader.read_until(b'\n', &mut line).map_err(io)?;
            // Nothing more, or a line still being written.
            let Some(body) = line.strip_suffix(b"\n") else {
                break;
            };
            let link = unseal(body);
            let follows = link.as_ref().is_some_and(|(link, hash)| {
                link.hash == *hash && link.seq == end.seq + 1 && link.prev == end.hash
            });
            if !follows {
                if !lines.is_empty() {
                    return Ok(Some(Batch { lines, end }));
                }
                lines.push(match link {
                    Some(_) => chain_break(cursor, "the next line does not continue it", None),
                    None => chain_break(cursor, "the next line is not an audit entry", Some(body)),
                });
            }
            if let Some((link, _)) = link {
                lines.push(String::from_utf8_lossy(body).into_owned());
                end.seq = link.seq;
                end.hash = link.hash;
            }
            end.offset += line.len() as u64;
            bytes += line.len();
            if !follows || lines.len() >= BATCH_LINES || bytes >= BATCH_BYTES {
                return Ok(Some(Batch { lines, end }));
            }
        }
    }
    Ok((!lines.is_empty()).then_some(Batch { lines, end }))
}

/// Whether the file still reaches `cursor`, at the end of a line.
fn place_is_valid(snapshot: &Snapshot, cursor: &Cursor) -> Result<bool, AuditError> {
    if cursor.offset == 0 {
        return Ok(true);
    }
    let Some((_, path, len)) = snapshot
        .files
        .iter()
        .find(|(segment, ..)| *segment == cursor.segment)
    else {
        return Ok(false);
    };
    if cursor.offset > *len {
        return Ok(false);
    }
    let mut last = [0];
    open_at(path, cursor.offset - 1, *len)
        .and_then(|mut file| file.read_exact(&mut last))
        .map_err(|e| AuditError::io(path, &e))?;
    Ok(last[0] == b'\n')
}

fn open_at(path: &Path, from: u64, len: u64) -> std::io::Result<impl BufRead + use<>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    Ok(BufReader::new(file).take(len.saturating_sub(from)))
}

fn chain_break(after: &Cursor, why: &str, text: Option<&[u8]>) -> String {
    let mut line = serde_json::json!({
        "event": "audit.chain_break",
        "at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "after_seq": after.seq,
        "after_hash": after.hash,
        "detail": why,
    });
    if let Some(text) = text {
        let text: String = String::from_utf8_lossy(text).chars().take(2_000).collect();
        line["text"] = text.into();
    }
    line.to_string()
}

/// Send everything `target` does not have yet. Returns the lines sent.
pub async fn push(
    trail: &Trail,
    target: &Target,
    secrets: Arc<dyn SecretStore>,
) -> Result<u64, ForwardError> {
    let mut state = status(trail, target.id);
    // Asked before anything else: an idle target costs one small read.
    if read_batch(trail, &state.cursor).await?.is_none() {
        return Ok(0);
    }
    let lock_path = trail.dir().join(format!("forward-{}.lock", target.id));
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| AuditError::io(&lock_path, &e))?;
    if lock.try_lock().is_err() {
        return Err(ForwardError::Busy);
    }
    // Another process may have sent some in between.
    state = status(trail, target.id);
    let mut sent = 0;
    let result = send_all(trail, target, secrets, &mut state, &mut sent).await;
    state.last_error = result.as_ref().err().map(ToString::to_string);
    save_status(trail, target.id, &state)?;
    result.map(|()| sent)
}

async fn send_all(
    trail: &Trail,
    target: &Target,
    secrets: Arc<dyn SecretStore>,
    state: &mut Status,
    sent: &mut u64,
) -> Result<(), ForwardError> {
    let sender = Sender::new(target, secrets).await?;
    while let Some(batch) = read_batch(trail, &state.cursor).await? {
        sender.send(&batch.lines).await?;
        *sent += batch.lines.len() as u64;
        state.cursor = batch.end;
        state.last_sent = Some(Utc::now());
        state.last_error = None;
        save_status(trail, target.id, state)?;
    }
    Ok(())
}

async fn read_batch(trail: &Trail, cursor: &Cursor) -> Result<Option<Batch>, ForwardError> {
    let (trail, cursor) = (trail.clone(), cursor.clone());
    let batch = tokio::task::spawn_blocking(move || next_batch(&trail, &cursor))
        .await
        .map_err(|e| ForwardError::Unreachable(e.to_string()))??;
    Ok(batch)
}

enum Sender {
    Syslog {
        target: sqlly_remote::transport::TlsTarget,
        /// `None` for plain TCP.
        tls: Option<Arc<sqlly_remote::transport::TlsClientConfig>>,
        /// Trust the public authorities.
        public_tls: bool,
    },
    Webhook {
        http: Client,
        secret: WebhookSecret,
        format: WebhookFormat,
    },
}

impl Sender {
    async fn new(target: &Target, secrets: Arc<dyn SecretStore>) -> Result<Self, ForwardError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        match &target.kind {
            TargetKind::Syslog {
                host,
                port,
                tls,
                ca_file,
            } => Ok(Self::Syslog {
                target: sqlly_remote::transport::TlsTarget::new(host.clone(), *port),
                tls: match ca_file {
                    Some(file) if *tls => Some(Arc::new(private_ca(file)?)),
                    _ => None,
                },
                public_tls: *tls && ca_file.is_none(),
            }),
            TargetKind::Webhook { format, .. } => {
                let id = target.id;
                // The credential store can wait for the person to unlock it.
                let secret = tokio::task::spawn_blocking(move || secrets.load(id))
                    .await
                    .map_err(|e| ForwardError::Secret(e.to_string()))??;
                let http = Client::new(Feature::AuditCopies, |builder| {
                    builder
                        .timeout(TIMEOUT)
                        // A redirect would carry the token to another host.
                        .redirect(reqwest::redirect::Policy::none())
                })
                .map_err(|e| ForwardError::Unreachable(e.to_string()))?;
                Ok(Self::Webhook {
                    http,
                    secret,
                    format: *format,
                })
            }
        }
    }

    async fn send(&self, lines: &[String]) -> Result<(), ForwardError> {
        match self {
            Self::Syslog {
                target,
                tls,
                public_tls,
            } => {
                if admit(Feature::AuditCopies, &target.host) == Verdict::Block {
                    return Err(ForwardError::Unreachable(NotSent::Offline.to_string()));
                }
                let bytes = syslog_frames(lines);
                let work = async {
                    use sqlly_remote::transport::{connect_tls, connect_tls_with};
                    let failed = ForwardError::Unreachable;
                    if let Some(config) = tls {
                        let stream = connect_tls_with(target, Arc::clone(config))
                            .await
                            .map_err(|e| failed(e.to_string()))?;
                        deliver(stream, &bytes).await
                    } else if *public_tls {
                        let stream = connect_tls(target)
                            .await
                            .map_err(|e| failed(e.to_string()))?;
                        deliver(stream, &bytes).await
                    } else {
                        let address = (target.host.as_str(), target.port);
                        let stream = tokio::net::TcpStream::connect(address)
                            .await
                            .map_err(|e| failed(e.to_string()))?;
                        deliver(stream, &bytes).await
                    }
                };
                tokio::time::timeout(TIMEOUT, work)
                    .await
                    .unwrap_or_else(|_| Err(ForwardError::Unreachable("it took too long".into())))
            }
            Self::Webhook {
                http,
                secret,
                format,
            } => {
                let (media_type, body) = match format {
                    WebhookFormat::JsonLines => ("application/x-ndjson", lines.join("\n") + "\n"),
                    WebhookFormat::SplunkHec => ("application/json", splunk_events(lines)),
                };
                let mut request = http
                    .post(secret.url.as_str())
                    .header("Content-Type", media_type)
                    .body(body);
                if let Some(value) = &secret.authorization {
                    request = request.header("Authorization", value.as_str());
                }
                // Without the address: it can hold a token.
                let response = request.send().await.map_err(|e| {
                    ForwardError::Unreachable(if is_blocked(&e) {
                        error_text(&e)
                    } else {
                        e.without_url().to_string()
                    })
                })?;
                let status = response.status();
                if status.is_success() {
                    Ok(())
                } else {
                    Err(ForwardError::Refused(status.as_u16()))
                }
            }
        }
    }
}

fn private_ca(file: &Path) -> Result<sqlly_remote::transport::TlsClientConfig, ForwardError> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;

    let bad = |why: String| ForwardError::BadAddress(format!("CA file {}: {why}", file.display()));
    let pem = std::fs::read(file).map_err(|e| bad(e.to_string()))?;
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&pem) {
        let certificate = certificate.map_err(|e| bad(e.to_string()))?;
        roots.add(certificate).map_err(|e| bad(e.to_string()))?;
    }
    if roots.is_empty() {
        return Err(bad("it holds no certificate".into()));
    }
    Ok(rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Write everything, say that was all, and wait for the other side to close.
/// A collector that went away in between shows up here as an error.
async fn deliver<S>(mut stream: S, bytes: &[u8]) -> Result<(), ForwardError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let failed = |e: std::io::Error| ForwardError::Unreachable(e.to_string());
    stream.write_all(bytes).await.map_err(failed)?;
    stream.flush().await.map_err(failed)?;
    let early = tokio::time::timeout(EARLY_CLOSE_WAIT, until_closed(&mut stream)).await;
    if let Ok(closed) = early {
        closed.map_err(failed)?;
        return Err(ForwardError::Unreachable(
            "the collector closed the connection too early".into(),
        ));
    }
    stream.shutdown().await.map_err(failed)?;
    match tokio::time::timeout(CLOSE_WAIT, until_closed(&mut stream)).await {
        Ok(closed) => closed.map_err(failed),
        Err(_) => Err(ForwardError::Unreachable(
            "the collector did not close the connection, so it may not have taken the entries"
                .into(),
        )),
    }
}

/// Read and drop what the other side says until it closes.
async fn until_closed<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<()> {
    let mut rest = [0; 256];
    loop {
        match stream.read(&mut rest).await {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            // Closed without TLS's own goodbye, which many do.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// RFC 5424 messages with RFC 5425 framing (a length, a space, the message).
/// Facility 13, "log audit"; refusals and chain breaks are warnings.
fn syslog_frames(lines: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    for line in lines {
        let warning = line.contains("\"action\":\"refusal\"") || line.contains("audit.chain_break");
        let priority = 13 * 8 + if warning { 4 } else { 6 };
        let message = format!(
            "<{priority}>1 {now} - sqlly {} audit - {line}",
            std::process::id()
        );
        out.extend_from_slice(format!("{} ", message.len()).as_bytes());
        out.extend_from_slice(message.as_bytes());
    }
    out
}

/// One object per entry, one after the other, with the entry's own time.
fn splunk_events(lines: &[String]) -> String {
    #[derive(Deserialize)]
    struct Moment {
        at: DateTime<Utc>,
    }
    let mut body = String::new();
    for line in lines {
        let at = serde_json::from_str::<Moment>(line).map_or_else(|_| Utc::now(), |m| m.at);
        let ms = at.timestamp_millis();
        body.push_str(&format!(
            "{{\"time\":{}.{:03},\"source\":\"sqlly\",\"sourcetype\":\"sqlly:audit\",\"event\":{line}}}\n",
            ms.div_euclid(1000),
            ms.rem_euclid(1000),
        ));
    }
    body
}

/// The targets for one round. While their file cannot be read nothing is sent,
/// and `report` hears of it once, until it can be read again.
fn targets_now(
    trail: &Trail,
    reported: &mut bool,
    report: &(dyn Fn(&AuditError) + Send + Sync),
) -> Vec<Target> {
    match load_targets(trail) {
        Ok(targets) => {
            *reported = false;
            targets
        }
        Err(error) => {
            if !std::mem::replace(reported, true) {
                tracing::error!(%error, "the audit log is not copied: the list of targets cannot be read");
                report(&error);
            }
            Vec::new()
        }
    }
}

/// When a target that failed is tried again.
struct Pause {
    failed: DateTime<Utc>,
    until: Instant,
    length: Duration,
}

impl Pause {
    fn after(last: Option<&Self>) -> Self {
        let length = last.map_or(POLL, |last| (last.length * 2).min(MAX_BACKOFF));
        Self {
            failed: Utc::now(),
            until: Instant::now() + length,
            length,
        }
    }

    /// Whether `status` leaves the target waiting. "Send now" can have
    /// reached it in the meantime, and then nothing has to wait.
    fn holds(&self, status: &Status) -> bool {
        Instant::now() < self.until && status.last_sent.is_none_or(|sent| sent < self.failed)
    }
}

/// Keep every target up to date until the task is dropped. Failures wait
/// longer each time, up to five minutes, and show in [`status`]. `report`
/// hears when the list of targets cannot be read, which stops all of them.
pub async fn run(
    trail: Trail,
    secrets: Arc<dyn SecretStore>,
    report: impl Fn(&AuditError) + Send + Sync,
) {
    let mut waiting: HashMap<Uuid, Pause> = HashMap::new();
    let mut reported = false;
    let mut was_offline = false;
    loop {
        // What waited only for offline mode to end goes out at once.
        let offline = sqlly_ai::outbound::offline();
        if was_offline && !offline {
            waiting.clear();
        }
        was_offline = offline;
        for target in targets_now(&trail, &mut reported, &report) {
            if waiting
                .get(&target.id)
                .is_some_and(|pause| pause.holds(&status(&trail, target.id)))
            {
                continue;
            }
            match push(&trail, &target, Arc::clone(&secrets)).await {
                Ok(_) => {
                    waiting.remove(&target.id);
                }
                Err(ForwardError::Busy) => {}
                Err(error) => {
                    tracing::warn!(collector = %target.label(), %error, "the audit log copy was not sent; it will be tried again");
                    let pause = Pause::after(waiting.get(&target.id));
                    waiting.insert(target.id, pause);
                }
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
#[path = "forward_tests.rs"]
mod tests;
