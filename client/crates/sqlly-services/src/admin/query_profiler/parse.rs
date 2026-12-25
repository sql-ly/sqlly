//! Reading a ring buffer document into events.
//!
//! The document is split into `<event>` pieces first and each piece is parsed
//! on its own, so one event holding a character XML forbids costs that event
//! at most, never the whole read. Pieces already seen are skipped unparsed.

use std::hash::{Hash as _, Hasher as _};

/// Statement text kept per event.
pub const MAX_STATEMENT_BYTES: usize = 64 * 1024;
/// Text kept for a field that has no column of its own.
const MAX_FIELD_BYTES: usize = 8 * 1024;
const MAX_FIELDS: usize = 40;

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ProfilerEvent {
    /// Position in this capture, from 1. Never reused.
    pub id: u64,
    /// When the event was raised, as the server wrote it (UTC, ISO 8601).
    pub timestamp: String,
    /// Event name, such as `rpc_completed`.
    pub name: String,
    /// Statement, error message or deadlock report.
    pub text: String,
    /// `text` was longer than [`MAX_STATEMENT_BYTES`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_cut: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logical_reads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physical_reads: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_number: Option<i64>,
    /// Everything else the event carried, in document order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<(String, String)>,
}

impl ProfilerEvent {
    pub fn time(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        chrono::DateTime::parse_from_rfc3339(&self.timestamp)
            .ok()
            .map(|time| time.with_timezone(&chrono::Utc))
    }

    pub(super) fn stored_bytes(&self) -> usize {
        let text = |value: &Option<String>| value.as_ref().map_or(0, String::len);
        std::mem::size_of::<Self>()
            + self.timestamp.len()
            + self.name.len()
            + self.text.len()
            + text(&self.database)
            + text(&self.application)
            + text(&self.login)
            + text(&self.host)
            + text(&self.object_name)
            + self
                .fields
                .iter()
                .map(|(name, value)| name.len() + value.len() + 48)
                .sum::<usize>()
    }
}

/// One read of the ring, split but not yet parsed.
#[derive(Debug, Clone, Default)]
pub struct RingSnapshot<'a> {
    pub(super) pieces: Vec<&'a str>,
    /// Events the ring has taken in since the session started.
    pub total_processed: Option<u64>,
    /// The document left events out to stay under the server's 4 MB limit.
    pub truncated: bool,
}

impl RingSnapshot<'_> {
    /// Events in this read.
    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }
}

/// Split a ring buffer document. `None` when it is not one.
pub fn read_ring(document: &str) -> Option<RingSnapshot<'_>> {
    let start = document.find("<RingBufferTarget")?;
    let head_end = start + document[start..].find('>')?;
    let head = &document[start..head_end];
    let attribute = |name: &str| {
        let from = head.find(&format!(" {name}=\""))? + name.len() + 3;
        head[from..].split('"').next()
    };
    let mut snapshot = RingSnapshot {
        pieces: Vec::new(),
        total_processed: attribute("totalEventsProcessed").and_then(|v| v.parse().ok()),
        truncated: attribute("truncated").is_some_and(|v| v != "0"),
    };
    // `<event ` cannot appear inside captured text: there it is `&lt;event`.
    let mut rest = &document[head_end..];
    while let Some(at) = rest.find("<event ") {
        let Some(end) = rest[at..].find("</event>") else {
            break;
        };
        let end = at + end + "</event>".len();
        snapshot.pieces.push(&rest[at..end]);
        rest = &rest[end..];
    }
    Some(snapshot)
}

pub(super) fn piece_key(piece: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    piece.hash(&mut hasher);
    hasher.finish()
}

/// Whether the event carries the server's own sequence number, which makes
/// its document piece unique within the session.
pub(super) fn has_sequence(piece: &str) -> bool {
    piece.contains("name=\"event_sequence\"")
}

pub(super) fn parse_event(piece: &str) -> Option<ProfilerEvent> {
    match roxmltree::Document::parse(piece) {
        Ok(document) => Some(event_from(&document)),
        Err(_) => {
            let cleaned = replace_forbidden_references(piece);
            let document = roxmltree::Document::parse(&cleaned).ok()?;
            Some(event_from(&document))
        }
    }
}

fn event_from(document: &roxmltree::Document<'_>) -> ProfilerEvent {
    let root = document.root_element();
    let mut event = ProfilerEvent {
        timestamp: root.attribute("timestamp").unwrap_or_default().to_string(),
        name: root.attribute("name").unwrap_or_default().to_string(),
        ..Default::default()
    };
    let mut sql_text = None;
    let mut message = None;
    for node in root.children().filter(|n| n.is_element()) {
        let name = node.attribute("name").unwrap_or_default();
        let Some(value) = node.children().find(|n| n.has_tag_name("value")) else {
            continue;
        };
        // Mapped fields carry their number in `value` and its word in `text`.
        let word = node
            .children()
            .find(|n| n.has_tag_name("text"))
            .and_then(|n| n.text())
            .filter(|t| !t.is_empty());
        // A deadlock report is XML inside the value: keep it as markup.
        let raw = match value.children().find(|n| n.is_element()) {
            Some(inner) => document.input_text()[inner.range()].to_string(),
            None => value.text().unwrap_or_default().to_string(),
        };
        let number = || raw.trim().parse::<i64>().ok();
        let text = |raw: &str| (!raw.is_empty()).then(|| cut(raw, MAX_FIELD_BYTES).0.to_string());
        match name {
            "duration" => event.duration_us = number(),
            "cpu_time" => event.cpu_us = number(),
            "logical_reads" => event.logical_reads = number(),
            "physical_reads" => event.physical_reads = number(),
            "writes" => event.writes = number(),
            "row_count" => event.row_count = number(),
            "session_id" => event.session_id = number(),
            "error_number" => event.error_number = number(),
            "database_name" => event.database = text(&raw),
            "client_app_name" => event.application = text(&raw),
            "client_hostname" => event.host = text(&raw),
            "server_principal_name" | "username" => {
                event.login = text(&raw).or(event.login.take());
            }
            "object_name" => event.object_name = text(&raw),
            "batch_text" | "statement" | "xml_report" => {
                let (kept, was_cut) = cut(&raw, MAX_STATEMENT_BYTES);
                event.text = kept.to_string();
                event.text_cut = was_cut;
            }
            "sql_text" => sql_text = Some(raw),
            "message" => message = Some(raw),
            "event_sequence" => {}
            _ => {
                let shown = word.unwrap_or(&raw);
                if !shown.is_empty() && event.fields.len() < MAX_FIELDS {
                    event
                        .fields
                        .push((name.to_string(), cut(shown, MAX_FIELD_BYTES).0.to_string()));
                }
            }
        }
    }
    // Errors and timeouts: the statement that hit them is the text; the
    // message sits beside it.
    if event.text.is_empty()
        && let Some(sql) = sql_text.take().or_else(|| message.clone())
    {
        let (kept, was_cut) = cut(&sql, MAX_STATEMENT_BYTES);
        event.text = kept.to_string();
        event.text_cut = was_cut;
    }
    for (name, value) in [("message", message), ("sql_text", sql_text)] {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            event.fields.insert(
                0,
                (name.to_string(), cut(&value, MAX_FIELD_BYTES).0.to_string()),
            );
        }
    }
    event
}

/// `text` limited to `max` bytes on a character boundary.
fn cut(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// SQL text may hold characters XML 1.0 has no way to write, and the server
/// then writes a reference no parser accepts. Show U+FFFD instead.
fn replace_forbidden_references(piece: &str) -> String {
    let mut out = String::with_capacity(piece.len());
    let mut rest = piece;
    while let Some(at) = rest.find("&#") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after.find(';').filter(|end| *end <= 8);
        let code = end.and_then(|end| {
            let digits = &after[..end];
            match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => digits.parse().ok(),
            }
        });
        match (end, code) {
            (Some(end), Some(code)) => {
                let allowed = matches!(code, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD)
                    || (0x10000..=0x10FFFF).contains(&code);
                if allowed {
                    out.push_str(&rest[at..at + 2 + end + 1]);
                } else {
                    out.push('\u{FFFD}');
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str("&amp;#");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => c,
            c if c.is_control() || c == '\u{FFFE}' || c == '\u{FFFF}' => '\u{FFFD}',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RPC: &str = r#"<event name="rpc_completed" package="sqlserver" timestamp="2026-12-24T09:15:02.417Z"><data name="cpu_time"><type name="uint64" package="package0"/><value>1200</value></data><data name="duration"><type name="uint64" package="package0"/><value>3456</value></data><data name="physical_reads"><value>1</value></data><data name="logical_reads"><value>42</value></data><data name="writes"><value>0</value></data><data name="result"><type name="rpc_return_result" package="sqlserver"/><value>0</value><text>OK</text></data><data name="row_count"><value>7</value></data><data name="object_name"><value>sp_executesql</value></data><data name="statement"><value>exec sp_executesql N'SELECT 1 WHERE @p &lt; 2',N'@p int',@p=1</value></data><action name="event_sequence" package="package0"><value>19</value></action><action name="client_app_name" package="sqlserver"><value>Orders &amp; Co</value></action><action name="session_id" package="sqlserver"><value>61</value></action><action name="database_name" package="sqlserver"><value>shop</value></action><action name="server_principal_name" package="sqlserver"><value>app</value></action></event>"#;

    #[test]
    fn reads_the_header_and_splits_events() {
        let document = format!(
            r#"<RingBufferTarget truncated="1" processingTime="0" totalEventsProcessed="284" eventCount="2" droppedCount="0" memoryUsed="64139">{RPC}{RPC}</RingBufferTarget>"#
        );
        let ring = read_ring(&document).unwrap();
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.total_processed, Some(284));
        assert!(ring.truncated);
        assert!(read_ring("").is_none());
        assert!(
            read_ring(r#"<RingBufferTarget truncated="0" totalEventsProcessed="0"/>"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn maps_a_remote_procedure_call() {
        let event = parse_event(RPC).unwrap();
        assert_eq!(event.name, "rpc_completed");
        assert_eq!(
            event.text,
            "exec sp_executesql N'SELECT 1 WHERE @p < 2',N'@p int',@p=1"
        );
        assert_eq!(event.duration_us, Some(3456));
        assert_eq!(event.cpu_us, Some(1200));
        assert_eq!(event.logical_reads, Some(42));
        assert_eq!(event.row_count, Some(7));
        assert_eq!(event.session_id, Some(61));
        assert_eq!(event.application.as_deref(), Some("Orders & Co"));
        assert_eq!(event.login.as_deref(), Some("app"));
        assert_eq!(event.database.as_deref(), Some("shop"));
        assert_eq!(event.fields, [("result".to_string(), "OK".to_string())]);
        assert!(event.time().is_some());
    }

    #[test]
    fn an_error_shows_its_statement_and_keeps_the_message() {
        let event = parse_event(
            r#"<event name="error_reported" timestamp="2026-12-24T09:15:02Z"><data name="error_number"><value>208</value></data><data name="message"><value>Invalid object name 'x'.</value></data><action name="sql_text"><value>SELECT * FROM x</value></action></event>"#,
        )
        .unwrap();
        assert_eq!(event.text, "SELECT * FROM x");
        assert_eq!(event.error_number, Some(208));
        assert_eq!(event.fields[0].1, "Invalid object name 'x'.");
    }

    #[test]
    fn a_deadlock_report_stays_markup() {
        let event = parse_event(
            r#"<event name="xml_deadlock_report" timestamp="t"><data name="xml_report"><value><deadlock><victim-list/></deadlock></value></data></event>"#,
        )
        .unwrap();
        assert_eq!(event.text, "<deadlock><victim-list/></deadlock>");
        assert!(event.time().is_none());
    }

    #[test]
    fn characters_xml_forbids_do_not_lose_the_event() {
        let event = parse_event(
            "<event name=\"sql_batch_completed\"><data name=\"batch_text\"><value>a&#x01;b&#x41;&#10;c</value></data></event>",
        )
        .unwrap();
        assert_eq!(event.text, "a\u{FFFD}bA\nc");
    }

    #[test]
    fn long_statements_are_cut_on_a_character() {
        let long = "é".repeat(MAX_STATEMENT_BYTES);
        let event = parse_event(&format!(
            "<event name=\"sql_batch_completed\"><data name=\"batch_text\"><value>x{long}</value></data></event>"
        ))
        .unwrap();
        assert!(event.text_cut);
        assert!(event.text.len() <= MAX_STATEMENT_BYTES);
    }
}
