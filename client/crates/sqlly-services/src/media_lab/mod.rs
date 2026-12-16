#![cfg(not(target_arch = "wasm32"))]

//! Multimodal Similarity Explorer backend: a bounded media gallery, neighbor
//! inspection, review queue, opt-in remote fetch, model-driven text/image
//! search and audio/video metadata from real columns.

mod http_encoder;
mod labels;
mod multimodal;
mod remote;
mod similarity;
mod temporal;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use arrow_array::{Array, BinaryArray, LargeBinaryArray};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sqlly_lance::media::{
    DEFAULT_MEDIA_BYTE_LIMIT, MediaDescriptor, check_complete, inspect_bytes_with_limit,
    read_scoped_image, remote_media_unavailable,
};
use sqlly_lance::{
    CancellationToken, DistanceMetric, LanceAdapter, LanceError, RecordBatch, ScanRequest,
};
use thiserror::Error;

use crate::lance_util::{ScalarIdReader, VectorColumnReader};

pub use http_encoder::{
    HTTP_ENCODER_PROVIDER, HttpEncoderConfigError, HttpEncoderSettings, HttpMultimodalEncoder,
    MAX_HTTP_ENCODER_DIMENSIONS,
};
pub use labels::{
    IdLiteralKind, LabelChange, LabelCorrectionRequest, MAX_LABEL_CORRECTION_IDS, id_in_predicate,
    label_changes, label_update_intent, quote_lance_identifier, quote_lance_string, unique_ids,
};
pub use multimodal::{
    DeterministicFixtureEncoder, EncoderError, InputModality, MAX_MULTIMODAL_K,
    MAX_QUERY_IMAGE_BYTES, MAX_QUERY_TEXT_CHARS, ModelLocality, MultimodalCaveat,
    MultimodalEncoder, MultimodalHit, MultimodalModelDeclaration, MultimodalQuery,
    MultimodalSearchReport, MultimodalSearchRequest, check_multimodal_compatibility,
    search_media_with_model,
};
pub use remote::{
    CheckedRemoteUrl, DEFAULT_REMOTE_TIMEOUT_SECS, MAX_REMOTE_ALLOWLIST, RemoteBlockReason,
    RemoteMediaPolicy, build_remote_media_client, check_remote_media_url, fetch_remote_media,
    fetch_remote_media_with_client, is_forbidden_address,
};
pub use similarity::{
    build_media_review_queue, export_review_manifest_jsonl, find_similar_media_items,
};
pub use temporal::{
    AvContainer, TemporalMediaItem, TemporalMediaRequest, TemporalValue, sniff_av_container,
    temporal_media_metadata,
};

pub const DEFAULT_GALLERY_LIMIT: usize = 64;
pub const MAX_GALLERY_LIMIT: usize = 512;
pub const DEFAULT_THUMBNAIL_BUDGET_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_ITEM_BYTE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum MediaLabError {
    #[error("invalid media explorer input: {0}")]
    InvalidInput(String),
    #[error(transparent)]
    Lance(#[from] LanceError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSourceKind {
    InlineBinaryColumn,
    ScopedPathColumn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaGalleryRequest {
    pub table: String,
    pub version: Option<u64>,
    pub id_column: String,
    pub source_column: String,
    pub source_kind: MediaSourceKind,
    pub approved_root: Option<PathBuf>,
    pub vector_column: Option<String>,
    pub label_column: Option<String>,
    pub expected_label_column: Option<String>,
    pub limit: usize,
    pub offset: usize,
    pub per_item_byte_limit: usize,
    pub total_preview_byte_budget: usize,
    /// Remote URLs stay blocked unless this policy enables fetching.
    #[serde(default)]
    pub remote_policy: RemoteMediaPolicy,
}

impl MediaGalleryRequest {
    pub fn new(
        table: impl Into<String>,
        id_column: impl Into<String>,
        source_column: impl Into<String>,
        source_kind: MediaSourceKind,
    ) -> Self {
        Self {
            table: table.into(),
            version: None,
            id_column: id_column.into(),
            source_column: source_column.into(),
            source_kind,
            approved_root: None,
            vector_column: None,
            label_column: None,
            expected_label_column: None,
            limit: DEFAULT_GALLERY_LIMIT,
            offset: 0,
            per_item_byte_limit: DEFAULT_ITEM_BYTE_LIMIT,
            total_preview_byte_budget: DEFAULT_THUMBNAIL_BUDGET_BYTES,
            remote_policy: RemoteMediaPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaItemStatus {
    Valid,
    NullMedia,
    BlockedRemoteUri {
        reason: String,
    },
    MissingApprovedRoot,
    /// The relative path names no file under the approved folder; usually
    /// the folder is one level off (the paths already start with `images/`).
    FileNotFound {
        path: String,
    },
    CorruptOrUnsupported {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaItemSummary {
    pub id: String,
    pub source_reference: Option<String>,
    pub status: MediaItemStatus,
    pub descriptor: Option<MediaDescriptor>,
    pub sha256: Option<String>,
    pub label: Option<String>,
    pub expected_label: Option<String>,
    pub label_mismatch: bool,
    pub vector: Option<Vec<f32>>,
    #[serde(skip)]
    pub preview_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactDuplicateGroup {
    pub sha256: String,
    pub byte_length: usize,
    pub item_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaGalleryReport {
    pub table: String,
    pub resolved_version: u64,
    pub items: Vec<MediaItemSummary>,
    pub exact_duplicate_groups: Vec<ExactDuplicateGroup>,
    pub label_mismatch_ids: Vec<String>,
    pub corrupt_or_blocked_ids: Vec<String>,
    pub preview_bytes_retained: usize,
    pub preview_budget_exhausted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimilarityRelation {
    SelfItem,
    ExactByteDuplicate,
    NearDuplicateCandidate,
    Neighbor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimilarMediaHit {
    pub rank: usize,
    pub id: String,
    pub distance: f32,
    pub relation: SimilarityRelation,
    pub label: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaSimilarityReport {
    pub anchor_id: String,
    pub resolved_version: u64,
    pub metric: DistanceMetric,
    pub near_duplicate_threshold: Option<f32>,
    pub hits: Vec<SimilarMediaHit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    ExactByteDuplicate {
        sha256: String,
    },
    NearDuplicateCandidate {
        anchor_id: String,
        distance_milli: i64,
    },
    LabelMismatch {
        stored: String,
        expected: String,
    },
    CorruptOrBlocked {
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaReviewEntry {
    pub id: String,
    pub reason: ReviewReason,
    pub suggested_label: Option<String>,
}

pub async fn inspect_media_gallery(
    adapter: &LanceAdapter,
    request: &MediaGalleryRequest,
    cancellation: &CancellationToken,
) -> Result<MediaGalleryReport, MediaLabError> {
    if request.limit == 0 || request.limit > MAX_GALLERY_LIMIT {
        return Err(MediaLabError::InvalidInput(format!(
            "gallery limit must be in 1..={MAX_GALLERY_LIMIT}"
        )));
    }
    if request.per_item_byte_limit == 0 || request.per_item_byte_limit > DEFAULT_MEDIA_BYTE_LIMIT {
        return Err(MediaLabError::InvalidInput(format!(
            "per-item byte limit must be in 1..={DEFAULT_MEDIA_BYTE_LIMIT}"
        )));
    }
    request
        .remote_policy
        .validate()
        .map_err(MediaLabError::InvalidInput)?;
    let schema = adapter
        .schema(&request.table, request.version, cancellation)
        .await?;
    let mut projection = vec![request.id_column.clone(), request.source_column.clone()];
    for extra in [
        request.vector_column.as_ref(),
        request.label_column.as_ref(),
        request.expected_label_column.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !projection.iter().any(|existing| existing == extra) {
            projection.push(extra.clone());
        }
    }
    for col in &projection {
        if schema.arrow_schema.field_with_name(col).is_err() {
            return Err(MediaLabError::Lance(LanceError::UnknownColumn {
                table: request.table.clone(),
                column: col.clone(),
            }));
        }
    }

    let mut scan = ScanRequest::new(&request.table);
    scan.version = Some(schema.resolved_version);
    scan.projection = projection;
    scan.limit = request.limit;
    scan.offset = request.offset;

    let result = adapter.scan(scan, cancellation.clone()).await?;
    let resolved_version = result
        .provenance
        .tables
        .first()
        .map_or(schema.resolved_version, |t| t.version);
    let mut stream = result.stream;

    let mut report = MediaGalleryReport {
        table: request.table.clone(),
        resolved_version,
        items: Vec::new(),
        exact_duplicate_groups: Vec::new(),
        label_mismatch_ids: Vec::new(),
        corrupt_or_blocked_ids: Vec::new(),
        preview_bytes_retained: 0,
        preview_budget_exhausted: false,
    };
    let mut hash_groups: BTreeMap<(String, usize), Vec<String>> = BTreeMap::new();
    let shared_remote_client = if request.remote_policy.allow_fetch {
        Some(
            build_remote_media_client(&request.remote_policy)
                .map_err(|err| MediaLabError::InvalidInput(err.to_string()))?,
        )
    } else {
        None
    };

    while let Some(batch) = stream.try_next().await? {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        let mut rows = read_batch_rows(&batch, request)?;
        // Remote fetches are async and opt-in; run with bounded concurrency
        // over one shared SSRF-validating client and race with cancellation.
        let remote_jobs: Vec<(usize, String)> = rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| match &row.source {
                SourceInput::Remote(url) => Some((idx, url.clone())),
                _ => None,
            })
            .collect();
        if !remote_jobs.is_empty() {
            let client = shared_remote_client
                .as_ref()
                .expect("remote rows only exist when remote_policy.allow_fetch is true");
            let policy = &request.remote_policy;
            let limit = request.per_item_byte_limit;
            let fetch_all = stream::iter(remote_jobs)
                .map(|(idx, url)| async move {
                    let fetched = fetch_remote_media_with_client(client, &url, policy, limit).await;
                    (idx, fetched)
                })
                .buffer_unordered(8)
                .collect::<Vec<_>>();
            let results = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(LanceError::Cancelled.into()),
                results = fetch_all => results,
            };
            for (idx, fetched) in results {
                rows[idx].source = match fetched {
                    Ok(bytes) => SourceInput::Bytes(bytes),
                    Err(reason) => SourceInput::Blocked(reason.to_string()),
                };
            }
        }
        let root = request.approved_root.clone();
        let limit = request.per_item_byte_limit;
        let token = cancellation.clone();
        let remaining_budget = request
            .total_preview_byte_budget
            .saturating_sub(report.preview_bytes_retained);
        let (processed, budget_exhausted) = tokio::task::spawn_blocking(move || {
            let mut budget_left = remaining_budget;
            let mut exhausted = false;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                if token.is_cancelled() {
                    return None;
                }
                let mut item = process_row(row, root.as_deref(), limit);
                // Drop excess preview bytes immediately inside the worker so
                // large batches never hold gigabytes of unretained buffers.
                if let Some(bytes) = &item.bytes {
                    if bytes.len() <= budget_left {
                        budget_left -= bytes.len();
                    } else {
                        item.bytes = None;
                        exhausted = true;
                    }
                }
                out.push(item);
            }
            Some((out, exhausted))
        })
        .await
        .map_err(|err| MediaLabError::InvalidInput(format!("media worker failed: {err}")))?
        .ok_or(MediaLabError::Lance(LanceError::Cancelled))?;

        if budget_exhausted {
            report.preview_budget_exhausted = true;
        }
        for row in processed {
            push_item(
                &mut report,
                &mut hash_groups,
                row,
                request.total_preview_byte_budget,
            );
        }
    }

    report.exact_duplicate_groups = hash_groups
        .into_iter()
        .filter(|(_, ids)| ids.len() >= 2)
        .map(|((sha256, byte_length), item_ids)| ExactDuplicateGroup {
            sha256,
            byte_length,
            item_ids,
        })
        .collect();
    Ok(report)
}

/// Everything the worker needs for one row, copied out of the Arrow batch.
struct RowInput {
    id: String,
    label: Option<String>,
    expected_label: Option<String>,
    vector: Option<Vec<f32>>,
    source_reference: Option<String>,
    source: SourceInput,
}

enum SourceInput {
    Null,
    Bytes(Vec<u8>),
    Path(String),
    Remote(String),
    Blocked(String),
    MissingRoot,
}

struct ProcessedRow {
    input: RowInput,
    status: MediaItemStatus,
    descriptor: Option<MediaDescriptor>,
    sha256: Option<String>,
    byte_length: usize,
    bytes: Option<Vec<u8>>,
}

fn read_batch_rows(
    batch: &RecordBatch,
    request: &MediaGalleryRequest,
) -> Result<Vec<RowInput>, MediaLabError> {
    let id_reader = ScalarIdReader::from_batch(batch, &request.id_column);
    let label_reader = request
        .label_column
        .as_deref()
        .map(|col| ScalarIdReader::from_batch(batch, col));
    let expected_label_reader = request
        .expected_label_column
        .as_deref()
        .map(|col| ScalarIdReader::from_batch(batch, col));
    let vector_reader = request
        .vector_column
        .as_deref()
        .map(|col| VectorColumnReader::from_batch(batch, col));
    let source_col = batch
        .column_by_name(&request.source_column)
        .ok_or_else(|| {
            MediaLabError::InvalidInput(format!("missing media column `{}`", request.source_column))
        })?;
    let source_text_reader = match request.source_kind {
        MediaSourceKind::ScopedPathColumn => Some(ScalarIdReader::from_array(source_col.as_ref())),
        MediaSourceKind::InlineBinaryColumn => None,
    };
    let source_bin = source_col.as_any().downcast_ref::<BinaryArray>();
    let source_large_bin = source_col.as_any().downcast_ref::<LargeBinaryArray>();

    let mut rows = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let id = id_reader.get_string(row).ok_or_else(|| {
            MediaLabError::InvalidInput(format!(
                "ID column `{}` contains null or unsupported type at row {row}",
                request.id_column
            ))
        })?;
        let label = label_reader.as_ref().and_then(|r| r.get_string(row));
        let expected_label = expected_label_reader
            .as_ref()
            .and_then(|r| r.get_string(row));
        let vector = vector_reader.as_ref().and_then(|r| {
            let slice = r.get_slice(row)?;
            slice.iter().all(|v| v.is_finite()).then(|| slice.to_vec())
        });
        let (source_reference, source) = if source_col.is_null(row) {
            (None, SourceInput::Null)
        } else {
            match request.source_kind {
                MediaSourceKind::InlineBinaryColumn => {
                    if let Some(bin) = source_bin {
                        (None, SourceInput::Bytes(bin.value(row).to_vec()))
                    } else if let Some(bin) = source_large_bin {
                        (None, SourceInput::Bytes(bin.value(row).to_vec()))
                    } else {
                        return Err(MediaLabError::InvalidInput(format!(
                            "column `{}` is `{:?}`, expected Binary or LargeBinary",
                            request.source_column,
                            source_col.data_type()
                        )));
                    }
                }
                MediaSourceKind::ScopedPathColumn => {
                    let Some(raw_path) = source_text_reader.as_ref().and_then(|r| r.get(row))
                    else {
                        return Err(MediaLabError::InvalidInput(format!(
                            "column `{}` must be a string path column",
                            request.source_column
                        )));
                    };
                    let trimmed = raw_path.trim().to_owned();
                    let source = if looks_like_remote_or_scheme_uri(&trimmed) {
                        if request.remote_policy.allow_fetch {
                            SourceInput::Remote(trimmed.clone())
                        } else {
                            SourceInput::Blocked(remote_media_unavailable().to_string())
                        }
                    } else if request.approved_root.is_none() {
                        SourceInput::MissingRoot
                    } else {
                        SourceInput::Path(trimmed.clone())
                    };
                    (Some(trimmed), source)
                }
            }
        };
        rows.push(RowInput {
            id,
            label,
            expected_label,
            vector,
            source_reference,
            source,
        });
    }
    Ok(rows)
}

/// Blocking: scoped file reads, format sniffing and SHA-256.
fn process_row(mut input: RowInput, root: Option<&Path>, limit: usize) -> ProcessedRow {
    let source = std::mem::replace(&mut input.source, SourceInput::Null);
    let bytes = match source {
        SourceInput::Null => return ProcessedRow::status(input, MediaItemStatus::NullMedia),
        SourceInput::MissingRoot => {
            return ProcessedRow::status(input, MediaItemStatus::MissingApprovedRoot);
        }
        SourceInput::Blocked(reason) => {
            return ProcessedRow::status(input, MediaItemStatus::BlockedRemoteUri { reason });
        }
        SourceInput::Remote(_) => {
            let reason = "remote fetch did not run".to_owned();
            return ProcessedRow::status(input, MediaItemStatus::BlockedRemoteUri { reason });
        }
        SourceInput::Path(path) => {
            let root = root.expect("path rows exist only with an approved root");
            match read_scoped_image(root, Path::new(&path), limit) {
                Ok(bytes) => bytes,
                Err(LanceError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    return ProcessedRow::status(input, MediaItemStatus::FileNotFound { path });
                }
                Err(err) => {
                    return ProcessedRow::status(
                        input,
                        MediaItemStatus::CorruptOrUnsupported {
                            reason: err.to_string(),
                        },
                    );
                }
            }
        }
        SourceInput::Bytes(bytes) => bytes,
    };
    // A file cut off mid-stream still has a good header; checking the
    // structure through to the end flags it as unreadable here instead of
    // counting it as read cleanly and failing later in the preview.
    let inspected = inspect_bytes_with_limit(&bytes, limit).and_then(|descriptor| {
        check_complete(descriptor.kind, &bytes)?;
        Ok(descriptor)
    });
    match inspected {
        Ok(descriptor) => ProcessedRow {
            input,
            status: MediaItemStatus::Valid,
            descriptor: Some(descriptor),
            sha256: Some(hex_sha256(&bytes)),
            byte_length: bytes.len(),
            bytes: Some(bytes),
        },
        Err(err) => match temporal::sniff_av_container(&bytes) {
            // Readable audio/video: hashed for exact-duplicate detection but
            // never decoded.
            Some(container) if bytes.len() <= limit => ProcessedRow {
                status: MediaItemStatus::CorruptOrUnsupported {
                    reason: format!(
                        "{} media is not decoded; preview, duration and timecode are unavailable unless the dataset stores them",
                        container.mime()
                    ),
                },
                descriptor: None,
                sha256: Some(hex_sha256(&bytes)),
                byte_length: bytes.len(),
                bytes: None,
                input,
            },
            _ => ProcessedRow::status(
                input,
                MediaItemStatus::CorruptOrUnsupported {
                    reason: err.to_string(),
                },
            ),
        },
    }
}

impl ProcessedRow {
    fn status(input: RowInput, status: MediaItemStatus) -> Self {
        Self {
            input,
            status,
            descriptor: None,
            sha256: None,
            byte_length: 0,
            bytes: None,
        }
    }
}

fn push_item(
    report: &mut MediaGalleryReport,
    hash_groups: &mut BTreeMap<(String, usize), Vec<String>>,
    row: ProcessedRow,
    budget: usize,
) {
    let ProcessedRow {
        input,
        status,
        descriptor,
        sha256,
        byte_length,
        bytes,
    } = row;
    let label_mismatch = matches!(
        (&input.label, &input.expected_label),
        (Some(actual), Some(expected)) if actual != expected
    );
    if label_mismatch {
        report.label_mismatch_ids.push(input.id.clone());
    }
    let undecoded_av =
        matches!(status, MediaItemStatus::CorruptOrUnsupported { .. }) && sha256.is_some();
    if !matches!(status, MediaItemStatus::Valid | MediaItemStatus::NullMedia) && !undecoded_av {
        report.corrupt_or_blocked_ids.push(input.id.clone());
    }
    if let Some(digest) = &sha256 {
        hash_groups
            .entry((digest.clone(), byte_length))
            .or_default()
            .push(input.id.clone());
    }
    let preview_bytes = match bytes {
        Some(bytes) if report.preview_bytes_retained.saturating_add(bytes.len()) <= budget => {
            report.preview_bytes_retained += bytes.len();
            Some(bytes)
        }
        Some(_) => {
            report.preview_budget_exhausted = true;
            None
        }
        None => None,
    };
    report.items.push(MediaItemSummary {
        id: input.id,
        source_reference: input.source_reference,
        status,
        descriptor,
        sha256,
        label: input.label,
        expected_label: input.expected_label,
        label_mismatch,
        vector: input.vector,
        preview_bytes,
    });
}

fn looks_like_remote_or_scheme_uri(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("s3://")
        || lower.starts_with("gs://")
        || lower.starts_with("az://")
        || lower.starts_with("file://")
        || lower.starts_with("data:")
        || lower.starts_with("ftp://")
}

pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    crate::lance_util::sha256_hex(bytes)
}

pub(crate) fn extract_scalar_text(batch: &RecordBatch, column: &str, row: usize) -> Option<String> {
    ScalarIdReader::from_batch(batch, column).get_string(row)
}
