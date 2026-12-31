//! What the ingestion service exchanges: the storage it lends, the message
//! that queues a file, and the messages it leaves about failures.
//!
//! <https://learn.microsoft.com/kusto/api/netfx/kusto-ingest-client-rest>

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use super::source::Secret;
use crate::RawTable;

/// The largest message a storage queue takes.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// A lent container or queue: an address and the signature that opens it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lent {
    /// `https://…/container`, safe to show.
    pub address: String,
    signature: Secret,
}

impl Lent {
    fn parse(root: &str) -> Option<Self> {
        let (address, signature) = root.trim().split_once('?')?;
        let url = url::Url::parse(address).ok()?;
        (url.scheme() == "https" && url.host_str().is_some() && !signature.is_empty()).then(|| {
            Self {
                address: address.trim_end_matches('/').to_string(),
                signature: Secret::new(signature),
            }
        })
    }

    /// The full address of `path` below this. Holds the signature: for the
    /// request only.
    pub fn signed(&self, path: &str) -> String {
        let slash = if path.is_empty() { "" } else { "/" };
        format!("{}{slash}{path}?{}", self.address, self.signature.expose())
    }
}

/// What `.get ingestion resources` lends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub containers: Vec<Lent>,
    pub queues: Vec<Lent>,
    pub failure_queues: Vec<Lent>,
}

impl Resources {
    /// `None` when the answer lends no usable container or no queue.
    pub fn read(table: &RawTable) -> Option<Self> {
        let mut out = Self::default();
        for row in 0..table.rows.len() {
            let Some(kind) = table.text(row, &["ResourceTypeName"]) else {
                continue;
            };
            let list = match kind.as_str() {
                "TempStorage" => &mut out.containers,
                "SecuredReadyForAggregationQueue" => &mut out.queues,
                "FailedIngestionsQueue" => &mut out.failure_queues,
                _ => continue,
            };
            list.extend(
                table
                    .text(row, &["StorageRoot"])
                    .and_then(|root| Lent::parse(&root)),
            );
        }
        (!out.containers.is_empty() && !out.queues.is_empty()).then_some(out)
    }
}

/// The token of `.get kusto identity token`, which every message must carry.
pub fn read_identity(table: &RawTable) -> Option<Secret> {
    table
        .text(0, &["AuthorizationContext"])
        .filter(|token| !token.is_empty())
        .map(Secret::new)
}

/// One file to queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedFile {
    /// A UUID; failures are reported under it.
    pub source_id: String,
    pub database: String,
    pub table: String,
    /// The size before compression, which batching counts.
    pub raw_bytes: u64,
    pub format: String,
    pub tag: String,
    /// The mapping's kind (`Parquet`, `Avro`) and its JSON.
    pub mapping: Option<(String, String)>,
}

impl QueuedFile {
    /// The request body that queues the file at `blob`, which includes the
    /// signature. `None` when it would be too large.
    pub fn message(&self, blob: &str, identity: &Secret) -> Option<String> {
        let mut properties = json!({
            "authorizationContext": identity.expose(),
            "format": self.format,
            "tags": json!([self.tag]).to_string(),
        });
        if let Some((kind, mapping)) = &self.mapping {
            properties["ingestionMappingType"] = json!(kind);
            properties["ingestionMapping"] = json!(mapping);
        }
        let message = json!({
            "Id": self.source_id,
            "BlobPath": blob,
            "RawDataSize": self.raw_bytes,
            "DatabaseName": self.database,
            "TableName": self.table,
            "RetainBlobOnSuccess": false,
            "FlushImmediately": false,
            "ReportLevel": 0,
            "ReportMethod": 0,
            "AdditionalProperties": properties,
        });
        let encoded = BASE64.encode(message.to_string());
        (encoded.len() <= MAX_MESSAGE_BYTES)
            .then(|| format!("<QueueMessage><MessageText>{encoded}</MessageText></QueueMessage>"))
    }
}

/// A failure the ingestion service reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueFailure {
    pub source_id: String,
    pub code: String,
    pub details: String,
    /// `None` when the message does not say.
    pub permanent: Option<bool>,
}

/// The failures in the answer to a peek at a failure queue. Messages that do
/// not read are skipped: other tools post here too.
pub fn read_failures(xml: &str) -> Vec<QueueFailure> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<MessageText>") {
        rest = &rest[start + "<MessageText>".len()..];
        let Some(end) = rest.find("</MessageText>") else {
            break;
        };
        let text = &rest[..end];
        rest = &rest[end..];
        let json: Option<Value> = BASE64
            .decode(text.trim())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .or_else(|| serde_json::from_str(&text.replace("&quot;", "\"")).ok());
        let Some(json) = json else { continue };
        let field = |name: &str| match json.get(name) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let source_id = field("IngestionSourceId");
        if source_id.is_empty() {
            continue;
        }
        let permanent = match field("FailureStatus").as_str() {
            "Permanent" => Some(true),
            "Transient" => Some(false),
            _ => None,
        };
        out.push(QueueFailure {
            source_id,
            code: field("ErrorCode"),
            details: field("Details"),
            permanent,
        });
    }
    out
}

/// The ingestion service's host for a cluster's: `ingest-<host>`.
pub fn ingest_host(host: &str) -> String {
    if host.starts_with("ingest-") {
        host.to_string()
    } else {
        format!("ingest-{host}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resources() -> Resources {
        Resources::read(&RawTable::from_text(
            &["ResourceTypeName", "StorageRoot"],
            &[
                &[
                    "SecuredReadyForAggregationQueue",
                    "https://s.queue.core.windows.net/q?sig=SECRETQUEUE",
                ],
                &[
                    "TempStorage",
                    "https://s.blob.core.windows.net/c?sig=SECRETBLOB",
                ],
                &["TempStorage", "http://plain.example/c?sig=x"],
                &[
                    "FailedIngestionsQueue",
                    "https://s.queue.core.windows.net/f?sig=SECRETFAIL",
                ],
                &["Something new", "x"],
            ],
        ))
        .unwrap()
    }

    #[test]
    fn lent_storage_never_shows_its_signature() {
        let lent = resources();
        assert_eq!(lent.containers.len(), 1);
        assert_eq!(
            lent.containers[0].signed("a.csv.gz"),
            "https://s.blob.core.windows.net/c/a.csv.gz?sig=SECRETBLOB"
        );
        assert!(!format!("{lent:?}").contains("SECRET"));
        let half = RawTable::from_text(
            &["ResourceTypeName", "StorageRoot"],
            &[&["TempStorage", "https://s/c?sig=x"]],
        );
        assert_eq!(Resources::read(&half), None);
        assert_eq!(Resources::read(&RawTable::from_text(&["x"], &[])), None);
    }

    #[test]
    fn a_message_says_what_the_service_needs() {
        let file = QueuedFile {
            source_id: "id-1".into(),
            database: "db \"x\"".into(),
            table: "T<1>".into(),
            raw_bytes: 1234,
            format: "csv".into(),
            tag: "sqlly-load:1".into(),
            mapping: Some(("Avro".into(), "[]".into())),
        };
        let body = file
            .message("https://b/c?sig=1", &Secret::new("identity"))
            .unwrap();
        let encoded = body
            .strip_prefix("<QueueMessage><MessageText>")
            .and_then(|b| b.strip_suffix("</MessageText></QueueMessage>"))
            .unwrap();
        let json: Value = serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
        assert_eq!(json["DatabaseName"], "db \"x\"");
        assert_eq!(json["RawDataSize"], 1234);
        assert_eq!(
            json["AdditionalProperties"]["authorizationContext"],
            "identity"
        );
        assert_eq!(json["AdditionalProperties"]["tags"], "[\"sqlly-load:1\"]");
        assert_eq!(json["AdditionalProperties"]["ingestionMappingType"], "Avro");
        let long = Secret::new("x".repeat(MAX_MESSAGE_BYTES));
        assert_eq!(file.message("https://b/c", &long), None);
    }

    #[test]
    fn failures_read_and_strangers_are_skipped() {
        let failure = BASE64.encode(
            r#"{"IngestionSourceId":"id-1","ErrorCode":"BadRequest_TableNotExist","FailureStatus":"Permanent","Details":"no table"}"#,
        );
        let xml = format!(
            "<QueueMessagesList><QueueMessage><MessageText>{failure}</MessageText></QueueMessage>\
             <QueueMessage><MessageText>!!</MessageText></QueueMessage>\
             <QueueMessage><MessageText>cut"
        );
        let found = read_failures(&xml);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].permanent, Some(true));
        assert_eq!(found[0].code, "BadRequest_TableNotExist");
        assert!(read_failures("").is_empty());
    }

    #[test]
    fn the_ingest_host_is_derived_once() {
        assert_eq!(
            ingest_host("c.kusto.windows.net"),
            "ingest-c.kusto.windows.net"
        );
        assert_eq!(
            ingest_host("ingest-c.kusto.windows.net"),
            "ingest-c.kusto.windows.net"
        );
    }
}
