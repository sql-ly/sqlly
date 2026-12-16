//! Pure state and derived rows for the Media Similarity Explorer: the gallery
//! form, its filters, the review queue shaping, and the thumbnail budget.
//! Nothing here touches GPUI or decodes pixels.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sqlly_lance::DistanceMetric;
use sqlly_lance::media::{MediaDescriptor, MediaKind};
use sqlly_services::media_lab::{
    MAX_GALLERY_LIMIT, MediaGalleryReport, MediaGalleryRequest, MediaItemStatus, MediaItemSummary,
    MediaSimilarityReport, MediaSourceKind, ReviewReason, SimilarMediaHit, SimilarityRelation,
    build_media_review_queue,
};

use crate::lance::lab_backend::{LabSchema, MediaSimilarityRequest};

pub const MAX_TOP_K: usize = 200;
pub const MAX_OFFSET: usize = 1_000_000;
/// Longest edge of a decoded thumbnail, in physical pixels.
pub const THUMBNAIL_EDGE: u32 = 160;
/// Images above this many pixels are described but never decoded for preview.
pub const MAX_PREVIEW_PIXELS: u64 = 4_096 * 4_096;
pub const THUMBNAIL_CACHE_ENTRIES: usize = 1_024;
pub const THUMBNAIL_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Items decoded per background batch while the gallery fills in.
pub const DECODE_BATCH: usize = 8;
/// Rows of cards decoded beyond the visible window, so scrolling a little
/// finds thumbnails ready.
pub const DECODE_LOOKAHEAD_ROWS: usize = 1;
pub const NULL_LABEL: &str = "<null>";
pub const FILTER_SCHEMA_VERSION: u32 = 1;

/// The first five filter options are fixed; the rest are label values.
const FIXED_FILTERS: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub struct MediaForm {
    pub id_column: Option<String>,
    pub source_column: Option<String>,
    pub source_kind: MediaSourceKind,
    pub approved_root: Option<String>,
    pub vector_column: Option<String>,
    pub label_column: Option<String>,
    pub expected_label_column: Option<String>,
    pub metric: DistanceMetric,
    pub limit: String,
    pub offset: String,
    pub top_k: String,
    pub near_duplicate_threshold: String,
}

impl Default for MediaForm {
    fn default() -> Self {
        Self {
            id_column: None,
            source_column: None,
            source_kind: MediaSourceKind::InlineBinaryColumn,
            approved_root: None,
            vector_column: None,
            label_column: None,
            expected_label_column: None,
            metric: DistanceMetric::Cosine,
            limit: "64".into(),
            offset: "0".into(),
            top_k: "12".into(),
            near_duplicate_threshold: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaValidation {
    IdColumnRequired,
    SourceColumnRequired,
    SameColumn,
    VectorColumnInvalid,
    LabelColumnInvalid,
    ExpectedLabelColumnInvalid,
    Limit,
    Offset,
    TopK,
    Threshold,
    ApprovedRootRequired,
    ApprovedRootRelative,
    VectorRequiredForSimilarity,
}

/// Columns that can hold media: binary blobs first, then string path columns.
pub fn source_candidates(schema: &LabSchema) -> Vec<&str> {
    let mut candidates: Vec<&str> = schema.binary_columns.iter().map(String::as_str).collect();
    for column in &schema.text_columns {
        if !candidates.contains(&column.as_str()) {
            candidates.push(column);
        }
    }
    candidates
}

/// Columns that can serve as a label: every scalar column except the id.
pub fn label_candidates<'a>(schema: &'a LabSchema, id_column: Option<&str>) -> Vec<&'a str> {
    schema
        .scalar_columns
        .iter()
        .map(String::as_str)
        .filter(|column| Some(*column) != id_column)
        .collect()
}

/// Name fragments that suggest a text column holds a media file path.
const PATH_HINTS: [&str; 4] = ["path", "uri", "url", "file"];

/// Column names that usually hold a class label, in preference order.
const LABEL_NAMES: [&str; 4] = ["label", "class", "category", "labels"];
/// Column names that usually hold the expected (ground-truth) label.
const EXPECTED_LABEL_NAMES: [&str; 4] =
    ["expected_label", "ground_truth", "gold_label", "true_label"];

/// The default label column: a conventionally named one first, then the
/// first candidate that is not an id column, never `exclude`.
fn default_label_column<'a>(
    candidates: &[&'a str],
    schema: &LabSchema,
    preferred: &[&str],
    exclude: Option<&str>,
) -> Option<&'a str> {
    let usable = |column: &&&'a str| Some(**column) != exclude;
    preferred
        .iter()
        .find_map(|name| {
            candidates
                .iter()
                .filter(usable)
                .find(|column| column.eq_ignore_ascii_case(name))
        })
        .or_else(|| {
            candidates
                .iter()
                .filter(usable)
                .find(|column| !schema.id_columns.iter().any(|id| id == **column))
        })
        .copied()
}

impl MediaForm {
    pub fn set_schema(&mut self, schema: &LabSchema, preferred_id: Option<&str>) {
        if !self
            .id_column
            .as_ref()
            .is_some_and(|selected| schema.id_columns.contains(selected))
        {
            self.id_column = preferred_id
                .filter(|id| schema.id_columns.contains(&id.to_string()))
                .or_else(|| schema.id_columns.first().map(String::as_str))
                .map(ToOwned::to_owned);
        }
        let sources = source_candidates(schema);
        if !self
            .source_column
            .as_ref()
            .is_some_and(|selected| sources.contains(&selected.as_str()))
        {
            let source = schema
                .binary_columns
                .first()
                .map(|column| (column, MediaSourceKind::InlineBinaryColumn))
                .or_else(|| {
                    // A path-like name first, then any text column that is
                    // not an identifier. Every text column can serve as an
                    // id, so only the chosen id is ruled out for the
                    // path-like match.
                    let candidates = || {
                        schema
                            .text_columns
                            .iter()
                            .filter(|column| Some(column.as_str()) != self.id_column.as_deref())
                    };
                    let path = candidates()
                        .find(|column| {
                            let name = column.to_ascii_lowercase();
                            PATH_HINTS.iter().any(|hint| name.contains(hint))
                        })
                        .or_else(|| {
                            candidates().find(|column| !schema.id_columns.contains(column))
                        })?;
                    Some((path, MediaSourceKind::ScopedPathColumn))
                });
            if let Some((column, kind)) = source {
                self.source_column = Some(column.clone());
                self.source_kind = kind;
            } else {
                self.source_column = None;
            }
        }
        if !self.vector_column.as_ref().is_some_and(|selected| {
            schema
                .vector_columns
                .iter()
                .any(|column| &column.path == selected)
        }) {
            self.vector_column = schema
                .vector_columns
                .first()
                .map(|column| column.path.clone());
        }
        let labels = label_candidates(schema, self.id_column.as_deref())
            .into_iter()
            .filter(|column| Some(*column) != self.source_column.as_deref())
            .collect::<Vec<_>>();
        if !self
            .label_column
            .as_ref()
            .is_some_and(|selected| labels.contains(&selected.as_str()))
        {
            self.label_column =
                default_label_column(&labels, schema, &LABEL_NAMES, None).map(ToOwned::to_owned);
        }
        if !self
            .expected_label_column
            .as_ref()
            .is_some_and(|selected| labels.contains(&selected.as_str()))
        {
            self.expected_label_column = default_label_column(
                &labels,
                schema,
                &EXPECTED_LABEL_NAMES,
                self.label_column.as_deref(),
            )
            .map(ToOwned::to_owned);
        }
    }

    pub fn request(
        &self,
        table: &str,
        version: Option<u64>,
        schema: &LabSchema,
    ) -> Result<MediaGalleryRequest, MediaValidation> {
        let (id_column, source_column) = self.id_and_source()?;
        let limit =
            parse_bounded(&self.limit, 1, MAX_GALLERY_LIMIT).ok_or(MediaValidation::Limit)?;
        let offset = parse_bounded(&self.offset, 0, MAX_OFFSET).ok_or(MediaValidation::Offset)?;
        if self.source_kind == MediaSourceKind::ScopedPathColumn {
            let root = self
                .approved_root
                .as_deref()
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .ok_or(MediaValidation::ApprovedRootRequired)?;
            if !Path::new(root).is_absolute() {
                return Err(MediaValidation::ApprovedRootRelative);
            }
        }
        if let Some(vector) = &self.vector_column
            && !schema
                .vector_columns
                .iter()
                .any(|column| &column.path == vector)
        {
            return Err(MediaValidation::VectorColumnInvalid);
        }
        let labels = label_candidates(schema, Some(&id_column));
        if let Some(label) = &self.label_column
            && !labels.contains(&label.as_str())
        {
            return Err(MediaValidation::LabelColumnInvalid);
        }
        if let Some(expected) = &self.expected_label_column
            && !labels.contains(&expected.as_str())
        {
            return Err(MediaValidation::ExpectedLabelColumnInvalid);
        }
        let mut request =
            MediaGalleryRequest::new(table, id_column, source_column, self.source_kind.clone());
        request.version = version;
        request.approved_root = if self.source_kind == MediaSourceKind::ScopedPathColumn {
            self.approved_root
                .as_deref()
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .map(ToOwned::to_owned)
                .map(std::path::PathBuf::from)
        } else {
            None
        };
        request.vector_column = self.vector_column.clone();
        request.label_column = self.label_column.clone();
        request.expected_label_column = self.expected_label_column.clone();
        request.limit = limit;
        request.offset = offset;
        Ok(request)
    }

    pub fn similarity_request(
        &self,
        anchor_id: &str,
        schema: &LabSchema,
    ) -> Result<MediaSimilarityRequest, MediaValidation> {
        let (id_column, _) = self.id_and_source()?;
        let Some(vector_column) = self.vector_column.clone() else {
            return Err(MediaValidation::VectorRequiredForSimilarity);
        };
        if vector_column == id_column {
            return Err(MediaValidation::SameColumn);
        }
        if !schema
            .vector_columns
            .iter()
            .any(|column| column.path == vector_column)
        {
            return Err(MediaValidation::VectorColumnInvalid);
        }
        let top_k = parse_bounded(&self.top_k, 1, MAX_TOP_K).ok_or(MediaValidation::TopK)?;
        let near_duplicate_threshold = match self.near_duplicate_threshold.trim() {
            "" => None,
            raw => Some(
                crate::localization::parse_decimal(raw)
                    .map(|value| value as f32)
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .ok_or(MediaValidation::Threshold)?,
            ),
        };
        Ok(MediaSimilarityRequest {
            anchor_id: anchor_id.to_owned(),
            vector_column,
            id_column,
            metric: self.metric,
            top_k,
            filter: None,
            near_duplicate_threshold,
        })
    }

    fn id_and_source(&self) -> Result<(String, String), MediaValidation> {
        let Some(id_column) = self.id_column.clone() else {
            return Err(MediaValidation::IdColumnRequired);
        };
        let Some(source_column) = self.source_column.clone() else {
            return Err(MediaValidation::SourceColumnRequired);
        };
        if source_column == id_column {
            return Err(MediaValidation::SameColumn);
        }
        Ok((id_column, source_column))
    }
}

fn parse_bounded(raw: &str, minimum: usize, maximum: usize) -> Option<usize> {
    crate::localization::parse_count(raw)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| (minimum..=maximum).contains(value))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryFilter {
    All,
    NeedsReview,
    LabelMismatch,
    Duplicates,
    BlockedOrCorrupt,
    Label(String),
}

impl GalleryFilter {
    /// Option index into `[fixed filters…] + label_values`.
    pub fn from_option_index(index: usize, label_values: &[String]) -> Self {
        match index {
            0 => Self::All,
            1 => Self::NeedsReview,
            2 => Self::LabelMismatch,
            3 => Self::Duplicates,
            4 => Self::BlockedOrCorrupt,
            _ => label_values
                .get(index - FIXED_FILTERS)
                .map(|label| Self::Label(label.clone()))
                .unwrap_or(Self::All),
        }
    }

    pub fn option_index(&self, label_values: &[String]) -> usize {
        match self {
            Self::All => 0,
            Self::NeedsReview => 1,
            Self::LabelMismatch => 2,
            Self::Duplicates => 3,
            Self::BlockedOrCorrupt => 4,
            Self::Label(label) => label_values
                .iter()
                .position(|value| value == label)
                .map(|position| position + FIXED_FILTERS)
                .unwrap_or(0),
        }
    }
}

pub fn label_values(items: &[MediaItemSummary]) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    let mut unlabelled = false;
    for item in items {
        match &item.label {
            Some(label) => {
                if !values.contains(label) {
                    values.push(label.clone());
                }
            }
            None => unlabelled = true,
        }
    }
    values.sort();
    if unlabelled {
        values.push(NULL_LABEL.to_owned());
    }
    values
}

/// Every review reason per item id, using the same queue the manifest exports.
pub fn review_reasons(
    gallery: &MediaGalleryReport,
    similarity: Option<&MediaSimilarityReport>,
) -> BTreeMap<String, Vec<ReviewReason>> {
    let mut reasons: BTreeMap<String, Vec<ReviewReason>> = BTreeMap::new();
    for entry in build_media_review_queue(gallery, similarity) {
        reasons.entry(entry.id).or_default().push(entry.reason);
    }
    reasons
}

pub fn matches_filter(
    item: &MediaItemSummary,
    filter: &GalleryFilter,
    reasons: &BTreeMap<String, Vec<ReviewReason>>,
) -> bool {
    match filter {
        GalleryFilter::All => true,
        GalleryFilter::NeedsReview => reasons.contains_key(&item.id),
        GalleryFilter::LabelMismatch => reasons.get(&item.id).is_some_and(|entries| {
            entries
                .iter()
                .any(|reason| matches!(reason, ReviewReason::LabelMismatch { .. }))
        }),
        GalleryFilter::Duplicates => reasons.get(&item.id).is_some_and(|entries| {
            entries.iter().any(|reason| {
                matches!(
                    reason,
                    ReviewReason::ExactByteDuplicate { .. }
                        | ReviewReason::NearDuplicateCandidate { .. }
                )
            })
        }),
        GalleryFilter::BlockedOrCorrupt => reasons.get(&item.id).is_some_and(|entries| {
            entries
                .iter()
                .any(|reason| matches!(reason, ReviewReason::CorruptOrBlocked { .. }))
        }),
        GalleryFilter::Label(label) => match label.as_str() {
            NULL_LABEL => item.label.is_none(),
            label => item.label.as_deref() == Some(label),
        },
    }
}

pub fn filter_items(
    items: &[MediaItemSummary],
    filter: &GalleryFilter,
    reasons: &BTreeMap<String, Vec<ReviewReason>>,
) -> Vec<MediaItemSummary> {
    items
        .iter()
        .filter(|item| matches_filter(item, filter, reasons))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryCard {
    pub id: String,
    pub label: Option<String>,
    pub expected_label: Option<String>,
    pub label_mismatch: bool,
    pub status: MediaItemStatus,
    /// Deferred decode failure from thumbnail decoding; resolved to the active
    /// UI language at render time rather than cached as a translated string.
    pub decode_error: Option<sqlly_core::DisplayMessage>,
    pub sha256: Option<String>,
    pub descriptor: Option<MediaDescriptor>,
    pub source_reference: Option<String>,
    pub has_preview: bool,
    /// One-based group number and group size for members of an exact-duplicate group.
    pub duplicate_group: Option<(usize, usize)>,
}

pub fn cards(items: &[MediaItemSummary], gallery: &MediaGalleryReport) -> Vec<GalleryCard> {
    items
        .iter()
        .map(|item| {
            let duplicate_group = gallery
                .exact_duplicate_groups
                .iter()
                .enumerate()
                .find(|(_, group)| group.item_ids.len() > 1 && group.item_ids.contains(&item.id))
                .map(|(index, group)| (index + 1, group.item_ids.len()));
            GalleryCard {
                id: item.id.clone(),
                label: item.label.clone(),
                expected_label: item.expected_label.clone(),
                label_mismatch: item.label_mismatch,
                status: item.status.clone(),
                decode_error: None,
                sha256: item.sha256.clone(),
                descriptor: item.descriptor.clone(),
                source_reference: item.source_reference.clone(),
                has_preview: item.preview_bytes.is_some(),
                duplicate_group,
            }
        })
        .collect()
}

/// What the view should do with an item's bytes before it decodes anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewPlan {
    Decode,
    NoMedia,
    UnsupportedFormat,
    TooLarge,
}

/// Kinds the app's `image` dependency decodes (GIF and animated WebP show
/// their first frame); BMP is described in text rather than previewed.
pub fn decodable(kind: MediaKind) -> bool {
    matches!(
        kind,
        MediaKind::Png | MediaKind::Jpeg | MediaKind::Gif | MediaKind::WebP
    )
}

pub fn preview_plan(item: &MediaItemSummary) -> PreviewPlan {
    match (&item.status, &item.preview_bytes, &item.descriptor) {
        (MediaItemStatus::Valid, Some(bytes), Some(descriptor)) if !bytes.is_empty() => {
            if !decodable(descriptor.kind) {
                PreviewPlan::UnsupportedFormat
            } else if descriptor.dimensions.is_none_or(|dimensions| {
                u64::from(dimensions.width) * u64::from(dimensions.height) > MAX_PREVIEW_PIXELS
            }) {
                PreviewPlan::TooLarge
            } else {
                PreviewPlan::Decode
            }
        }
        _ => PreviewPlan::NoMedia,
    }
}

/// The size, in whole points, at which a `width` × `height` image fills a
/// `box_width` × `box_height` frame without cropping (aspect fit), scaled
/// up as well as down so a 64-pixel image does not sit as a stamp in a
/// card built for 160.
pub fn fit_inside(width: u32, height: u32, box_width: f32, box_height: f32) -> (f32, f32) {
    if width == 0 || height == 0 || box_width <= 0.0 || box_height <= 0.0 {
        return (0.0, 0.0);
    }
    let scale = (box_width / width as f32).min(box_height / height as f32);
    (
        (width as f32 * scale).floor().max(1.0),
        (height as f32 * scale).floor().max(1.0),
    )
}

/// Largest whole-pixel size with the same aspect ratio that fits `edge`.
pub fn thumbnail_size(width: u32, height: u32, edge: u32) -> (u32, u32) {
    if width == 0 || height == 0 || edge == 0 {
        return (0, 0);
    }
    let longest = width.max(height);
    if longest <= edge {
        return (width, height);
    }
    let scale = f64::from(edge) / f64::from(longest);
    let scaled = |value: u32| ((f64::from(value) * scale).round() as u32).max(1);
    (scaled(width), scaled(height))
}

/// Tracks which decoded thumbnails are still held so the gallery stays inside
/// a fixed memory budget. The pixels live in the view; this only keeps order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailCache {
    order: Vec<String>,
    costs: BTreeMap<String, usize>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::new(THUMBNAIL_CACHE_ENTRIES, THUMBNAIL_CACHE_BYTES)
    }
}

impl ThumbnailCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            order: Vec::new(),
            costs: BTreeMap::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    /// Registers a decoded thumbnail and returns the ids evicted to make room.
    pub fn insert(&mut self, id: &str, width: u32, height: u32) -> Vec<String> {
        self.remove(id);
        let cost = width as usize * height as usize * 4;
        self.order.push(id.to_owned());
        self.costs.insert(id.to_owned(), cost);
        self.bytes += cost;
        let mut evicted = Vec::new();
        while self.bytes > self.max_bytes || self.order.len() > self.max_entries {
            let Some(oldest) = self.order.first().cloned() else {
                break;
            };
            self.remove(&oldest);
            evicted.push(oldest);
        }
        evicted
    }

    pub fn remove(&mut self, id: &str) {
        if let Some(position) = self.order.iter().position(|held| held == id) {
            self.order.remove(position);
        }
        if let Some(cost) = self.costs.remove(id) {
            self.bytes = self.bytes.saturating_sub(cost);
        }
    }

    #[cfg(test)]
    pub fn contains(&self, id: &str) -> bool {
        self.costs.contains_key(id)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.costs.clear();
        self.bytes = 0;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NeighborRow {
    pub rank: usize,
    pub id: String,
    pub relation: SimilarityRelation,
    pub distance: f32,
    pub label: Option<String>,
    pub sha256: Option<String>,
}

pub fn neighbor_rows(hits: &[SimilarMediaHit]) -> Vec<NeighborRow> {
    hits.iter()
        .map(|hit| NeighborRow {
            rank: hit.rank,
            id: hit.id.clone(),
            relation: hit.relation,
            distance: hit.distance,
            label: hit.label.clone(),
            sha256: hit.sha256.clone(),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReviewRow {
    pub id: String,
    pub reason: ReviewReason,
    pub suggested_label: Option<String>,
}

/// The other records in an exact duplicate's byte group, the group's
/// original first, so the Review queue can say "Same bytes as
/// product-0001" instead of showing the hash. Empty for other reasons.
pub fn same_bytes_as(gallery: &MediaGalleryReport, row: &ReviewRow) -> Vec<String> {
    let ReviewReason::ExactByteDuplicate { sha256 } = &row.reason else {
        return Vec::new();
    };
    gallery
        .exact_duplicate_groups
        .iter()
        .find(|group| &group.sha256 == sha256 && group.item_ids.contains(&row.id))
        .map(|group| {
            group
                .item_ids
                .iter()
                .filter(|id| **id != row.id)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn review_rows(
    gallery: &MediaGalleryReport,
    similarity: Option<&MediaSimilarityReport>,
) -> Vec<ReviewRow> {
    build_media_review_queue(gallery, similarity)
        .into_iter()
        .map(|entry| ReviewRow {
            id: entry.id,
            reason: entry.reason,
            suggested_label: entry.suggested_label,
        })
        .collect()
}

/// The Review tab's one-sentence answer: what in the loaded gallery needs a
/// look, counted from the gallery itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    NotLoaded,
    Clean {
        valid: usize,
    },
    Issues {
        duplicate_groups: usize,
        label_mismatches: usize,
        unreadable: usize,
        valid: usize,
        total: usize,
    },
}

pub fn review_verdict(gallery: Option<&MediaGalleryReport>) -> ReviewVerdict {
    let Some(gallery) = gallery else {
        return ReviewVerdict::NotLoaded;
    };
    let valid = gallery
        .items
        .iter()
        .filter(|item| item.status == MediaItemStatus::Valid)
        .count();
    // A row with no media is empty, not broken; everything else that is not
    // valid could not be read.
    let unreadable = gallery
        .items
        .iter()
        .filter(|item| {
            !matches!(
                item.status,
                MediaItemStatus::Valid | MediaItemStatus::NullMedia
            )
        })
        .count();
    let duplicate_groups = gallery.exact_duplicate_groups.len();
    let label_mismatches = gallery
        .items
        .iter()
        .filter(|item| item.label_mismatch)
        .count();
    if duplicate_groups == 0 && label_mismatches == 0 && unreadable == 0 {
        ReviewVerdict::Clean { valid }
    } else {
        ReviewVerdict::Issues {
            duplicate_groups,
            label_mismatches,
            unreadable,
            valid,
            total: gallery.items.len(),
        }
    }
}

/// Audio or video the backend recognised by its container signature and
/// deliberately did not decode (no preview, duration or timecode).
pub fn av_unsupported(status: &MediaItemStatus) -> bool {
    matches!(status, MediaItemStatus::CorruptOrUnsupported { reason }
        if reason.starts_with("audio/") || reason.starts_with("video/"))
}

/// Whether a gallery card shows its status line: only for problems. A
/// "Valid" line on every readable card drowned the duplicate and mismatch
/// lines that need attention.
pub fn card_shows_status(status: &MediaItemStatus) -> bool {
    *status != MediaItemStatus::Valid
}

pub fn card_has_status(card: &GalleryCard) -> bool {
    card_shows_status(&card.status) || card.decode_error.is_some()
}

/// Caption blocks and text lines a gallery card shows under its thumbnail:
/// the id (with the anchor tag beside it) and the label always, a problem
/// status of `status_lines` lines (the wall measures how its text wraps;
/// the card clamps it to two), and the duplicate-group line. The card wall
/// sizes every row to the tallest card it holds, so a gallery of plain
/// readable items gets short cards instead of room for captions it never
/// shows, and a one-line status never reserves a second line.
pub fn card_caption_layout(card: &GalleryCard, status_lines: usize) -> (usize, usize) {
    let mut blocks = 2;
    let mut lines = 2;
    if card_has_status(card) {
        blocks += 1;
        lines += status_lines.clamp(1, 2);
    }
    if card.duplicate_group.is_some() {
        blocks += 1;
        lines += 1;
    }
    (blocks, lines)
}

pub fn status_key(status: &MediaItemStatus) -> &'static str {
    if av_unsupported(status) {
        return "lance.media.status_av_unsupported";
    }
    match status {
        MediaItemStatus::Valid => "lance.media.status_valid",
        MediaItemStatus::NullMedia => "lance.media.status_null_media",
        MediaItemStatus::BlockedRemoteUri { .. } => "lance.media.status_blocked_remote",
        MediaItemStatus::MissingApprovedRoot => "lance.media.status_missing_root",
        MediaItemStatus::FileNotFound { .. } => "lance.media.status_file_not_found",
        MediaItemStatus::CorruptOrUnsupported { .. } => "lance.media.status_corrupt",
    }
}

/// An image the decoder could not read, in plain words: the format when
/// the file was cut short, and the decoder's own text for the details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableImage {
    /// "PNG" for "PNG image is truncated or malformed".
    pub truncated_format: Option<String>,
    /// The decoder's reason without the engine's parameter prefix.
    pub detail: String,
}

/// The unreadable-image summary for a corrupt item, or `None` for any
/// other status (audio and video that are deliberately not decoded too).
pub fn unreadable_image(status: &MediaItemStatus) -> Option<UnreadableImage> {
    let MediaItemStatus::CorruptOrUnsupported { reason } = status else {
        return None;
    };
    if av_unsupported(status) {
        return None;
    }
    let detail = reason
        .strip_prefix("invalid value for `media`: ")
        .unwrap_or(reason)
        .trim();
    let truncated_format = detail
        .split_once(" image is truncated or malformed")
        .and_then(|(kind, _)| kind.split_whitespace().next())
        .map(str::to_owned);
    Some(UnreadableImage {
        truncated_format,
        detail: detail.to_owned(),
    })
}

/// The unreadable status for an image whose header sniffed fine but whose
/// pixels would not decode, worded like the engine's own truncation message
/// so the card reads "Unreadable image (truncated JPEG)" with the decoder's
/// reason in the details.
pub fn undecodable_status(descriptor: Option<&MediaDescriptor>, reason: &str) -> MediaItemStatus {
    let kind = match descriptor.map(|descriptor| descriptor.kind) {
        Some(MediaKind::Png) => "PNG",
        Some(MediaKind::Jpeg) => "JPEG",
        Some(MediaKind::Gif) => "GIF",
        Some(MediaKind::WebP) => "WebP",
        Some(MediaKind::Bmp) => "BMP",
        None => {
            return MediaItemStatus::CorruptOrUnsupported {
                reason: reason.to_owned(),
            };
        }
    };
    MediaItemStatus::CorruptOrUnsupported {
        reason: format!("{kind} image is truncated or malformed: {reason}"),
    }
}

pub fn status_detail(status: &MediaItemStatus) -> Option<&str> {
    match status {
        MediaItemStatus::BlockedRemoteUri { reason }
        | MediaItemStatus::CorruptOrUnsupported { reason } => Some(reason),
        MediaItemStatus::FileNotFound { path } => Some(path),
        MediaItemStatus::Valid
        | MediaItemStatus::NullMedia
        | MediaItemStatus::MissingApprovedRoot => None,
    }
}

pub fn relation_key(relation: &SimilarityRelation) -> &'static str {
    match relation {
        SimilarityRelation::SelfItem => "lance.media.relation_self",
        SimilarityRelation::ExactByteDuplicate => "lance.media.relation_exact_duplicate",
        SimilarityRelation::NearDuplicateCandidate => "lance.media.relation_near_duplicate",
        SimilarityRelation::Neighbor => "lance.media.relation_neighbor",
    }
}

/// A neighbor that shows as distance 0.0000 has the anchor's own vector:
/// "Neighbor" undersold it beside the anchor row, so it says so.
pub fn neighbor_relation_key(row: &NeighborRow) -> &'static str {
    const SHOWN_AS_ZERO: f32 = 0.00005;
    if row.relation == SimilarityRelation::Neighbor && row.distance.abs() < SHOWN_AS_ZERO {
        return "lance.media.relation_same_vector";
    }
    relation_key(&row.relation)
}

pub fn review_reason_key(reason: &ReviewReason) -> &'static str {
    match reason {
        ReviewReason::ExactByteDuplicate { .. } => "lance.media.review_exact_duplicate",
        ReviewReason::NearDuplicateCandidate { .. } => "lance.media.review_near_duplicate",
        ReviewReason::LabelMismatch { .. } => "lance.media.review_label_mismatch",
        ReviewReason::CorruptOrBlocked { .. } => "lance.media.review_corrupt_blocked",
    }
}

/// A reusable gallery filter saved next to the review manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFilter {
    pub schema_version: u32,
    pub table: String,
    pub id_column: String,
    pub source_column: String,
    pub source_kind: MediaSourceKind,
    #[serde(default)]
    pub approved_root: Option<String>,
    #[serde(default)]
    pub vector_column: Option<String>,
    #[serde(default)]
    pub label_column: Option<String>,
    #[serde(default)]
    pub expected_label_column: Option<String>,
    pub filter: ReviewFilterKind,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFilterKind {
    All,
    NeedsReview,
    LabelMismatch,
    Duplicates,
    BlockedOrCorrupt,
    Label,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterError {
    InvalidJson(String),
    UnsupportedSchemaVersion(u32),
    MissingLabel,
}

impl ReviewFilter {
    pub fn capture(table: &str, form: &MediaForm, filter: &GalleryFilter) -> Self {
        Self {
            schema_version: FILTER_SCHEMA_VERSION,
            table: table.to_owned(),
            id_column: form.id_column.clone().unwrap_or_default(),
            source_column: form.source_column.clone().unwrap_or_default(),
            source_kind: form.source_kind.clone(),
            approved_root: form.approved_root.clone(),
            vector_column: form.vector_column.clone(),
            label_column: form.label_column.clone(),
            expected_label_column: form.expected_label_column.clone(),
            filter: match filter {
                GalleryFilter::All => ReviewFilterKind::All,
                GalleryFilter::NeedsReview => ReviewFilterKind::NeedsReview,
                GalleryFilter::LabelMismatch => ReviewFilterKind::LabelMismatch,
                GalleryFilter::Duplicates => ReviewFilterKind::Duplicates,
                GalleryFilter::BlockedOrCorrupt => ReviewFilterKind::BlockedOrCorrupt,
                GalleryFilter::Label(_) => ReviewFilterKind::Label,
            },
            label: match filter {
                GalleryFilter::Label(label) => Some(label.clone()),
                _ => None,
            },
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn parse(raw: &str) -> Result<Self, FilterError> {
        let filter: Self = serde_json::from_str(raw)
            .map_err(|error| FilterError::InvalidJson(error.to_string()))?;
        if filter.schema_version != FILTER_SCHEMA_VERSION {
            return Err(FilterError::UnsupportedSchemaVersion(filter.schema_version));
        }
        if filter.filter == ReviewFilterKind::Label && filter.label.is_none() {
            return Err(FilterError::MissingLabel);
        }
        Ok(filter)
    }

    pub fn gallery_filter(&self) -> GalleryFilter {
        match self.filter {
            ReviewFilterKind::All => GalleryFilter::All,
            ReviewFilterKind::NeedsReview => GalleryFilter::NeedsReview,
            ReviewFilterKind::LabelMismatch => GalleryFilter::LabelMismatch,
            ReviewFilterKind::Duplicates => GalleryFilter::Duplicates,
            ReviewFilterKind::BlockedOrCorrupt => GalleryFilter::BlockedOrCorrupt,
            ReviewFilterKind::Label => self
                .label
                .clone()
                .map(GalleryFilter::Label)
                .unwrap_or(GalleryFilter::All),
        }
    }

    /// Applies the saved columns to the form; the id column still has to
    /// exist in the dataset, which the view checks against the loaded schema.
    pub fn apply_to(&self, form: &mut MediaForm) {
        form.source_kind = self.source_kind.clone();
        if !self.id_column.is_empty() {
            form.id_column = Some(self.id_column.clone());
        }
        if !self.source_column.is_empty() {
            form.source_column = Some(self.source_column.clone());
        }
        form.approved_root = self.approved_root.clone();
        form.vector_column = self.vector_column.clone();
        form.label_column = self.label_column.clone();
        form.expected_label_column = self.expected_label_column.clone();
    }
}

/// How many fixed-width cards fit across `available` pixels with `gap`
/// between them; never zero, so a very narrow pane still shows one column.
pub fn cards_per_row(available: f32, card_width: f32, gap: f32) -> usize {
    if !(available.is_finite() && card_width > 0.0) {
        return 1;
    }
    (((available + gap) / (card_width + gap)).floor() as usize).max(1)
}

/// Whether a column's name already says its role (`vector`, `image_vector`,
/// `item_id`), so a summary can show the bare name instead of a stutter
/// like "vector vector".
pub fn names_its_role(column: &str, role: &str) -> bool {
    column
        .to_ascii_lowercase()
        .contains(&role.to_ascii_lowercase())
}

/// The width each of `per_row` cards gets so the row ends at the wall's
/// right edge instead of leaving a ragged gap; never narrower than
/// `card_width`.
pub fn card_fill_width(available: f32, card_width: f32, gap: f32, per_row: usize) -> f32 {
    let per_row = per_row.max(1) as f32;
    let filled = (available - gap * (per_row - 1.0)) / per_row;
    if filled.is_finite() {
        filled.max(card_width)
    } else {
        card_width
    }
}

/// Number of wall rows needed for `cards` cards at `per_row` per row.
pub fn row_count(cards: usize, per_row: usize) -> usize {
    cards.div_ceil(per_row.max(1))
}

/// Card indices whose thumbnails should be decoded: the visible rows plus
/// [`DECODE_LOOKAHEAD_ROWS`] after them, clamped to the card count.
pub fn decode_window(
    visible_rows: std::ops::Range<usize>,
    per_row: usize,
    cards: usize,
) -> std::ops::Range<usize> {
    let per_row = per_row.max(1);
    let start = visible_rows.start.saturating_mul(per_row).min(cards);
    let end = visible_rows
        .end
        .saturating_add(DECODE_LOOKAHEAD_ROWS)
        .saturating_mul(per_row)
        .min(cards);
    start..end.max(start)
}

#[cfg(test)]
#[path = "media_explorer_model_tests.rs"]
mod tests;
