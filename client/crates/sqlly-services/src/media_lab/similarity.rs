//! Nearest-neighbor inspection around a gallery item and the human review
//! queue built from duplicates, label mismatches and unreadable media.

use std::collections::{BTreeMap, BTreeSet};

use arrow_array::{Array, Float32Array};
use futures::TryStreamExt;
use sqlly_lance::{CancellationToken, DistanceMetric, LanceAdapter, SearchMode, SearchRequest};

use super::{
    MediaGalleryReport, MediaItemStatus, MediaItemSummary, MediaLabError, MediaReviewEntry,
    MediaSimilarityReport, ReviewReason, SimilarMediaHit, SimilarityRelation, extract_scalar_text,
};

fn read_finite_distance(distances: Option<&Float32Array>, row: usize) -> Option<f32> {
    let arr = distances?;
    if arr.is_null(row) {
        return None;
    }
    let value = arr.value(row);
    value.is_finite().then_some(value)
}

fn classify_similarity_relation(
    anchor_id: &str,
    anchor_sha256: Option<&str>,
    hit_id: &str,
    hit_sha256: Option<&str>,
    finite_distance: Option<f32>,
    near_duplicate_threshold: Option<f32>,
) -> SimilarityRelation {
    if hit_id == anchor_id {
        SimilarityRelation::SelfItem
    } else if let (Some(a_sha), Some(b_sha)) = (anchor_sha256, hit_sha256)
        && a_sha == b_sha
    {
        SimilarityRelation::ExactByteDuplicate
    } else if let (Some(distance), Some(threshold)) = (finite_distance, near_duplicate_threshold)
        && distance <= threshold
    {
        SimilarityRelation::NearDuplicateCandidate
    } else {
        SimilarityRelation::Neighbor
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn find_similar_media_items(
    adapter: &LanceAdapter,
    gallery: &MediaGalleryReport,
    anchor_id: &str,
    vector_column: &str,
    id_column: &str,
    metric: DistanceMetric,
    top_k: usize,
    filter: Option<String>,
    near_duplicate_threshold: Option<f32>,
    cancellation: &CancellationToken,
) -> Result<MediaSimilarityReport, MediaLabError> {
    let anchor = gallery
        .items
        .iter()
        .find(|item| item.id == anchor_id)
        .ok_or_else(|| {
            MediaLabError::InvalidInput(format!("anchor item `{anchor_id}` is not in the gallery"))
        })?;
    let query_vector = anchor.vector.clone().ok_or_else(|| {
        MediaLabError::InvalidInput(format!(
            "anchor item `{anchor_id}` does not have a valid vector in `{vector_column}`"
        ))
    })?;
    if let Some(threshold) = near_duplicate_threshold
        && (!threshold.is_finite() || threshold < 0.0)
    {
        return Err(MediaLabError::InvalidInput(
            "near-duplicate distance threshold must be a non-negative finite number".to_owned(),
        ));
    }

    let mut search = SearchRequest::new(&gallery.table, vector_column, query_vector);
    search.version = Some(gallery.resolved_version);
    search.k = top_k.clamp(1, 200);
    search.mode = SearchMode::Exact;
    search.metric = metric;
    search.filter = filter;
    search.projection = vec![id_column.to_owned()];

    let result = adapter.search(search, cancellation.clone()).await?;
    let mut stream = result.stream;
    let known_by_id: BTreeMap<&str, &MediaItemSummary> = gallery
        .items
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect();

    let mut hits = Vec::new();
    let mut rank = 0usize;
    while let Some(batch) = stream.try_next().await? {
        let distances = batch
            .column_by_name("_distance")
            .and_then(|c| c.as_any().downcast_ref::<Float32Array>());
        for row in 0..batch.num_rows() {
            let Some(hit_id) = extract_scalar_text(&batch, id_column, row) else {
                continue;
            };
            rank += 1;
            let finite_distance = read_finite_distance(distances, row);
            let distance = finite_distance.unwrap_or(f32::NAN);
            let known = known_by_id.get(hit_id.as_str()).copied();
            let hit_sha = known.and_then(|k| k.sha256.clone());
            let relation = classify_similarity_relation(
                anchor_id,
                anchor.sha256.as_deref(),
                &hit_id,
                hit_sha.as_deref(),
                finite_distance,
                near_duplicate_threshold,
            );
            hits.push(SimilarMediaHit {
                rank,
                id: hit_id,
                distance,
                relation,
                label: known.and_then(|k| k.label.clone()),
                sha256: hit_sha,
            });
        }
    }

    Ok(MediaSimilarityReport {
        anchor_id: anchor_id.to_owned(),
        resolved_version: gallery.resolved_version,
        metric,
        near_duplicate_threshold,
        hits,
    })
}

pub fn build_media_review_queue(
    gallery: &MediaGalleryReport,
    similarity: Option<&MediaSimilarityReport>,
) -> Vec<MediaReviewEntry> {
    let mut entries = Vec::new();
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();

    for group in &gallery.exact_duplicate_groups {
        for duplicate_id in group.item_ids.iter().skip(1) {
            if seen.insert((duplicate_id.as_str(), "dup")) {
                entries.push(MediaReviewEntry {
                    id: duplicate_id.clone(),
                    reason: ReviewReason::ExactByteDuplicate {
                        sha256: group.sha256.clone(),
                    },
                    suggested_label: None,
                });
            }
        }
    }

    if let Some(sim) = similarity {
        for hit in &sim.hits {
            if hit.relation == SimilarityRelation::NearDuplicateCandidate
                && hit.distance.is_finite()
                && seen.insert((hit.id.as_str(), "near"))
            {
                entries.push(MediaReviewEntry {
                    id: hit.id.clone(),
                    reason: ReviewReason::NearDuplicateCandidate {
                        anchor_id: sim.anchor_id.clone(),
                        distance_milli: (f64::from(hit.distance) * 1_000.0).round() as i64,
                    },
                    suggested_label: None,
                });
            }
        }
    }

    for item in &gallery.items {
        if item.label_mismatch
            && let (Some(stored), Some(expected)) = (&item.label, &item.expected_label)
            && seen.insert((item.id.as_str(), "label"))
        {
            entries.push(MediaReviewEntry {
                id: item.id.clone(),
                reason: ReviewReason::LabelMismatch {
                    stored: stored.clone(),
                    expected: expected.clone(),
                },
                suggested_label: Some(expected.clone()),
            });
        }
        match &item.status {
            // Readable bytes in a format the gallery does not decode (audio,
            // video) carry a hash; they are unsupported, not broken.
            MediaItemStatus::CorruptOrUnsupported { .. } if item.sha256.is_some() => {}
            MediaItemStatus::BlockedRemoteUri { reason }
            | MediaItemStatus::CorruptOrUnsupported { reason } => {
                if seen.insert((item.id.as_str(), "corrupt")) {
                    entries.push(MediaReviewEntry {
                        id: item.id.clone(),
                        reason: ReviewReason::CorruptOrBlocked {
                            detail: reason.clone(),
                        },
                        suggested_label: None,
                    });
                }
            }
            MediaItemStatus::FileNotFound { path } => {
                if seen.insert((item.id.as_str(), "corrupt")) {
                    entries.push(MediaReviewEntry {
                        id: item.id.clone(),
                        reason: ReviewReason::CorruptOrBlocked {
                            detail: format!("file not found under the approved folder: {path}"),
                        },
                        suggested_label: None,
                    });
                }
            }
            MediaItemStatus::MissingApprovedRoot => {
                if seen.insert((item.id.as_str(), "corrupt")) {
                    entries.push(MediaReviewEntry {
                        id: item.id.clone(),
                        reason: ReviewReason::CorruptOrBlocked {
                            detail:
                                "approved media root is required to inspect relative file paths"
                                    .to_owned(),
                        },
                        suggested_label: None,
                    });
                }
            }
            MediaItemStatus::Valid | MediaItemStatus::NullMedia => {}
        }
    }

    entries
}

pub fn export_review_manifest_jsonl(entries: &[MediaReviewEntry]) -> Result<String, MediaLabError> {
    let mut out = String::with_capacity(entries.len().saturating_mul(160));
    for entry in entries {
        let line = serde_json::to_string(entry)
            .map_err(|err| MediaLabError::InvalidInput(err.to_string()))?;
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_or_non_finite_distance_is_not_classified_as_near_duplicate() {
        let arr = Float32Array::from(vec![
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(f32::NEG_INFINITY),
            Some(0.05),
        ]);
        assert_eq!(read_finite_distance(None, 0), None);
        assert_eq!(read_finite_distance(Some(&arr), 0), None);
        assert_eq!(read_finite_distance(Some(&arr), 1), None);
        assert_eq!(read_finite_distance(Some(&arr), 2), None);
        assert_eq!(read_finite_distance(Some(&arr), 3), None);
        assert_eq!(read_finite_distance(Some(&arr), 4), Some(0.05));

        for row in 0..4 {
            let finite = read_finite_distance(Some(&arr), row);
            assert_eq!(
                classify_similarity_relation("anchor", None, "other", None, finite, Some(0.1)),
                SimilarityRelation::Neighbor,
                "row {row} must not be classified as near-duplicate"
            );
        }
        assert_eq!(
            classify_similarity_relation(
                "anchor",
                None,
                "close",
                None,
                read_finite_distance(Some(&arr), 4),
                Some(0.1)
            ),
            SimilarityRelation::NearDuplicateCandidate
        );
    }

    #[test]
    fn review_queue_skips_near_duplicate_hits_with_non_finite_distance() {
        let gallery = MediaGalleryReport {
            table: "media".into(),
            resolved_version: 1,
            items: Vec::new(),
            exact_duplicate_groups: Vec::new(),
            label_mismatch_ids: Vec::new(),
            corrupt_or_blocked_ids: Vec::new(),
            preview_bytes_retained: 0,
            preview_budget_exhausted: false,
        };
        let similarity = MediaSimilarityReport {
            anchor_id: "a".into(),
            resolved_version: 1,
            metric: DistanceMetric::L2,
            near_duplicate_threshold: Some(0.1),
            hits: vec![
                SimilarMediaHit {
                    rank: 1,
                    id: "bad-nan".into(),
                    distance: f32::NAN,
                    relation: SimilarityRelation::NearDuplicateCandidate,
                    label: None,
                    sha256: None,
                },
                SimilarMediaHit {
                    rank: 2,
                    id: "bad-inf".into(),
                    distance: f32::NEG_INFINITY,
                    relation: SimilarityRelation::NearDuplicateCandidate,
                    label: None,
                    sha256: None,
                },
                SimilarMediaHit {
                    rank: 3,
                    id: "good".into(),
                    distance: 0.042,
                    relation: SimilarityRelation::NearDuplicateCandidate,
                    label: None,
                    sha256: None,
                },
            ],
        };
        let queue = build_media_review_queue(&gallery, Some(&similarity));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, "good");
        assert_eq!(
            queue[0].reason,
            ReviewReason::NearDuplicateCandidate {
                anchor_id: "a".into(),
                distance_milli: 42,
            }
        );
    }
}
