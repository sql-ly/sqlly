//! RAG trace schema and JSONL import (WOW-09). One JSON object per line, one
//! application request per object. The documented schema lives in
//! `docs/lance-rag-trace-schema.md`.
//!
//! A stage key that is omitted or `null` means the application did not trace
//! that stage; a traced stage with an empty `chunks` array means the stage ran
//! and produced nothing. The two are never conflated. Unknown keys are
//! rejected so a misspelled stage cannot silently read as "not traced".

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, Cursor, Read};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, RetrievalError};
use crate::fingerprint::hex_encode;
use crate::id::{DatasetId, QueryId, RecordId, TraceId};

#[path = "trace_analysis.rs"]
mod analysis;
#[path = "trace_handoff.rs"]
mod handoff;
pub use analysis::*;
pub use handoff::*;

pub const RAG_TRACE_SCHEMA: &str = "sqlly.rag_trace";
pub const RAG_TRACE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RagTrace {
    pub schema: String,
    pub schema_version: u32,
    pub trace_id: TraceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<DateTime<Utc>>,
    pub query: TraceQuery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset: Option<TraceDataset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval: Option<RetrievalStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank: Option<RerankStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<AnswerStage>,
    /// Chunks the application or a reviewer says should reach the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_chunk_ids: Option<Vec<RecordId>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceQuery {
    /// Raw query text. Optional so traces can be stored redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// SHA-256 of the query text, for matching redacted traces. A fingerprint
    /// is not an anonymization guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_id: Option<QueryId>,
    /// The query embedding the application searched with, so a replay can
    /// use the same vector instead of asking for it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<Vec<f32>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceDataset {
    pub dataset_id: DatasetId,
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceChunk {
    pub chunk_id: RecordId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
}

/// Retrieved chunks in rank order (rank 1 first).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrievalStage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub chunks: Vec<TraceChunk>,
}

/// Reranked chunks in their new order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RerankStage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub chunks: Vec<TraceChunk>,
}

/// What was assembled into the model's context, in prompt order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextStage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_used: Option<u64>,
    /// Whether the assembler reports that it truncated the context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    pub chunks: Vec<ContextChunk>,
    /// Chunks the assembler recorded as dropped. Omitted = not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<Vec<DroppedChunk>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextChunk {
    pub chunk_id: RecordId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_count: Option<u64>,
    /// The chunk itself was cut to fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    TokenBudget,
    Duplicate,
    Filtered,
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DroppedChunk {
    pub chunk_id: RecordId,
    pub reason: DropReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerStage {
    pub citations: Vec<Citation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_sha256: Option<String>,
}

/// A citation the answer made. `chunk_id` is absent when the application
/// could not map the citation to a chunk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Citation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<RecordId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl RagTrace {
    pub fn validate(&self, limits: &TraceImportLimits) -> Result<()> {
        if self.schema != RAG_TRACE_SCHEMA {
            return Err(invalid(format!(
                "schema must be `{RAG_TRACE_SCHEMA}`, found `{}`",
                self.schema
            )));
        }
        if self.schema_version != RAG_TRACE_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "RAG trace",
                expected: RAG_TRACE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.trace_id.validate("trace ID")?;
        let text = self
            .query
            .text
            .as_deref()
            .filter(|text| !text.trim().is_empty());
        if text.is_none() && self.query.text_sha256.is_none() {
            return Err(invalid("query needs `text` or `text_sha256`".into()));
        }
        if let Some(fingerprint) = &self.query.text_sha256 {
            validate_sha256(fingerprint, "query.text_sha256")?;
        }
        if let Some(vector) = &self.query.vector {
            if vector.is_empty() {
                return Err(invalid("query.vector must not be empty".into()));
            }
            if vector.iter().any(|value| !value.is_finite()) {
                return Err(invalid("query.vector has a non-finite value".into()));
            }
        }
        if let Some(dataset) = &self.dataset {
            dataset.dataset_id.validate("dataset.dataset_id")?;
            if dataset.table.trim().is_empty() {
                return Err(invalid("dataset.table must not be empty".into()));
            }
        }
        if let Some(retrieval) = &self.retrieval {
            if retrieval.top_k == Some(0) {
                return Err(invalid("retrieval.top_k must be greater than zero".into()));
            }
            validate_chunks(&retrieval.chunks, "retrieval", limits)?;
        }
        if let Some(rerank) = &self.rerank {
            validate_chunks(&rerank.chunks, "rerank", limits)?;
        }
        if let Some(context) = &self.context {
            bounded(context.chunks.len(), "context", limits)?;
            for chunk in &context.chunks {
                chunk.chunk_id.validate("context chunk_id")?;
                if let Some(fingerprint) = &chunk.content_sha256 {
                    validate_sha256(fingerprint, "context content_sha256")?;
                }
            }
            for dropped in context.dropped.iter().flatten() {
                dropped.chunk_id.validate("context dropped chunk_id")?;
            }
            bounded(
                context.dropped.as_ref().map_or(0, Vec::len),
                "dropped",
                limits,
            )?;
        }
        if let Some(answer) = &self.answer {
            bounded(answer.citations.len(), "citations", limits)?;
            for chunk_id in answer.citations.iter().filter_map(|c| c.chunk_id.as_ref()) {
                chunk_id.validate("citation chunk_id")?;
            }
        }
        for chunk_id in self.expected_chunk_ids.iter().flatten() {
            chunk_id.validate("expected chunk ID")?;
        }
        Ok(())
    }

    /// A copy safe to store or share: query text replaced by its SHA-256,
    /// and the query vector (which encodes the text) left out.
    pub fn redacted(&self) -> Self {
        let text_sha256 = match self.query.text.as_deref() {
            Some(text) if !text.trim().is_empty() => Some(sha256_hex(text)),
            _ => self.query.text_sha256.clone(),
        };
        Self {
            schema: self.schema.clone(),
            schema_version: self.schema_version,
            trace_id: self.trace_id.clone(),
            captured_at: self.captured_at,
            query: TraceQuery {
                text: None,
                text_sha256,
                query_id: self.query.query_id.clone(),
                vector: None,
            },
            dataset: self.dataset.clone(),
            retrieval: self.retrieval.clone(),
            rerank: self.rerank.clone(),
            context: self.context.clone(),
            answer: self.answer.clone(),
            expected_chunk_ids: self.expected_chunk_ids.clone(),
            labels: self.labels.clone(),
        }
    }
}

fn validate_chunks(chunks: &[TraceChunk], stage: &str, limits: &TraceImportLimits) -> Result<()> {
    bounded(chunks.len(), stage, limits)?;
    for chunk in chunks {
        chunk.chunk_id.validate("trace chunk_id")?;
        if chunk.score.is_some_and(|score| !score.is_finite()) {
            return Err(invalid(format!(
                "{stage} chunk `{}` has a non-finite score",
                chunk.chunk_id
            )));
        }
        if let Some(fingerprint) = &chunk.content_sha256 {
            validate_sha256(fingerprint, "content_sha256")?;
        }
    }
    Ok(())
}

fn bounded(count: usize, stage: &str, limits: &TraceImportLimits) -> Result<()> {
    if count > limits.max_chunks_per_stage {
        return Err(invalid(format!(
            "{stage} lists {count} entries; the limit is {}",
            limits.max_chunks_per_stage
        )));
    }
    Ok(())
}

fn validate_sha256(value: &str, field: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(format!(
            "{field} must be 64 hexadecimal characters"
        )));
    }
    Ok(())
}

pub(crate) fn sha256_hex(text: &str) -> String {
    hex_encode(&Sha256::digest(text.as_bytes()))
}

fn invalid(message: String) -> RetrievalError {
    RetrievalError::InvalidDomain(message)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceImportLimits {
    pub max_bytes: usize,
    pub max_traces: usize,
    pub max_line_bytes: usize,
    pub max_chunks_per_stage: usize,
}

impl Default for TraceImportLimits {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_traces: 10_000,
            max_line_bytes: 1024 * 1024,
            max_chunks_per_stage: 1_000,
        }
    }
}

/// Parse and validate a JSONL trace file from a buffered reader without
/// loading the entire file into memory. The import is atomic: any invalid line
/// rejects the whole stream with its 1-based line number. Blank lines are
/// skipped; CRLF line endings and a leading UTF-8 BOM are accepted.
pub fn import_rag_traces_jsonl_reader<R: BufRead>(
    mut reader: R,
    limits: &TraceImportLimits,
) -> Result<Vec<RagTrace>> {
    let mut traces = Vec::new();
    let mut ids = HashSet::new();
    let mut raw = Vec::new();
    let mut total_bytes = 0_usize;
    let mut line_number = 0_usize;
    loop {
        raw.clear();
        let remaining = limits.max_bytes.saturating_sub(total_bytes);
        let bom_allowance = if line_number == 0 { 3_usize } else { 0_usize };
        let line_cap = limits
            .max_line_bytes
            .saturating_add(bom_allowance)
            .saturating_add(2);
        let read_cap = remaining.min(line_cap).saturating_add(1);
        let bytes_read = reader
            .by_ref()
            .take(read_cap as u64)
            .read_until(b'\n', &mut raw)
            .map_err(|error| invalid(format!("reading trace input failed: {error}")))?;
        if bytes_read == 0 {
            break;
        }
        line_number += 1;
        total_bytes = total_bytes.saturating_add(bytes_read);
        if total_bytes > limits.max_bytes {
            return Err(invalid(format!(
                "trace file exceeds the {} byte limit",
                limits.max_bytes
            )));
        }
        let hit_cap_without_newline = !raw.ends_with(b"\n") && bytes_read == read_cap;
        let mut line_bytes = raw.strip_suffix(b"\n").unwrap_or(&raw);
        while let Some(stripped) = line_bytes.strip_suffix(b"\r") {
            line_bytes = stripped;
        }
        if line_number == 1 {
            line_bytes = line_bytes
                .strip_prefix(b"\xEF\xBB\xBF")
                .unwrap_or(line_bytes);
        }
        if hit_cap_without_newline || line_bytes.len() > limits.max_line_bytes {
            return Err(invalid(format!(
                "trace line {line_number} exceeds {} bytes",
                limits.max_line_bytes
            )));
        }
        let line = std::str::from_utf8(line_bytes).map_err(|error| {
            invalid(format!("trace line {line_number}: invalid UTF-8: {error}"))
        })?;
        if line.trim().is_empty() {
            continue;
        }
        if traces.len() == limits.max_traces {
            return Err(invalid(format!(
                "trace file holds more than {} traces",
                limits.max_traces
            )));
        }
        let trace: RagTrace = serde_json::from_str(line)
            .map_err(|error| invalid(format!("trace line {line_number}: {error}")))?;
        trace
            .validate(limits)
            .map_err(|error| invalid(format!("trace line {line_number}: {error}")))?;
        if !ids.insert(trace.trace_id.clone()) {
            return Err(invalid(format!(
                "trace line {line_number}: duplicate trace_id `{}`",
                trace.trace_id
            )));
        }
        traces.push(trace);
    }
    Ok(traces)
}

/// Parse and validate a JSONL trace file. The import is atomic: any invalid
/// line rejects the whole file with its 1-based line number. Blank lines are
/// skipped; CRLF line endings and a leading UTF-8 BOM are accepted.
pub fn import_rag_traces_jsonl(text: &str, limits: &TraceImportLimits) -> Result<Vec<RagTrace>> {
    if text.len() > limits.max_bytes {
        return Err(invalid(format!(
            "trace file is {} bytes; the limit is {}",
            text.len(),
            limits.max_bytes
        )));
    }
    import_rag_traces_jsonl_reader(Cursor::new(text.as_bytes()), limits)
}
