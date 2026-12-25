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

fn fallback_distance_for_metric(metric: DistanceMetric) -> f32 {
    match metric {
        // Cosine/dot distance of 1.0 corresponds to zero/undefined similarity.
        DistanceMetric::Cosine | DistanceMetric::Dot => 1.0,
        // L2/Hamming distance is unbounded; use a finite sentinel so JSON never sees NaN/Inf.
        DistanceMetric::L2 | DistanceMetric::Hamming => f32::MAX,
    }
}

fn resolve_hit_distance(
    distances: Option<&Float32Array>,
    row: usize,
    metric: DistanceMetric,
) -> (Option<f32>, f32) {
    let finite = read_finite_distance(distances, row);
    (
        finite,
        finite.unwrap_or_else(|| fallback_distance_for_metric(metric)),
    )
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
    if query_vector.is_empty() || query_vector.iter().any(|v| !v.is_finite()) {
        return Err(MediaLabError::InvalidInput(format!(
            "anchor item `{anchor_id}` does not have a valid finite vector in `{vector_column}`"
        )));
    }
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
            let (finite_distance, distance) = resolve_hit_distance(distances, row, metric);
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

    #[test]
    fn resolve_hit_distance_replaces_null_and_non_finite_with_finite_fallback_and_serializes_to_json()
     {
        let arr = Float32Array::from(vec![
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(f32::NEG_INFINITY),
            Some(0.25),
        ]);
        for metric in [
            DistanceMetric::Cosine,
            DistanceMetric::Dot,
            DistanceMetric::L2,
        ] {
            let mut hits = Vec::new();
            for row in 0..arr.len() {
                let (finite, distance) = resolve_hit_distance(Some(&arr), row, metric);
                assert!(
                    distance.is_finite(),
                    "fallback distance for {metric:?} row {row} must be finite, got {distance}"
                );
                if row < 4 {
                    assert_eq!(finite, None);
                } else {
                    assert_eq!(finite, Some(0.25));
                    assert_eq!(distance, 0.25);
                }
                let relation = classify_similarity_relation(
                    "anchor",
                    None,
                    &format!("hit-{row}"),
                    None,
                    finite,
                    Some(0.1),
                );
                hits.push(SimilarMediaHit {
                    rank: row + 1,
                    id: format!("hit-{row}"),
                    distance,
                    relation,
                    label: None,
                    sha256: None,
                });
            }
            let report = MediaSimilarityReport {
                anchor_id: "anchor".into(),
                resolved_version: 1,
                metric,
                near_duplicate_threshold: Some(0.1),
                hits,
            };
            let json = serde_json::to_string(&report).expect("report serializes to JSON");
            assert!(
                !json.contains("NaN") && !json.contains("Infinity"),
                "serialized JSON must not contain non-finite tokens: {json}"
            );
            let roundtrip: MediaSimilarityReport =
                serde_json::from_str(&json).expect("serialized JSON round-trips into f32 fields");
            assert_eq!(roundtrip, report);
        }
    }

    #[tokio::test]
    async fn find_similar_media_items_handles_zero_norm_and_nan_vectors_with_finite_json() {
        use std::sync::Arc;

        use arrow_array::{
            FixedSizeListArray, RecordBatch, RecordBatchIterator, RecordBatchReader, StringArray,
        };
        use arrow_schema::{DataType, Field, Schema};

        let dir = tempfile::tempdir().unwrap();
        let conn = lancedb::connect(dir.path().to_str().unwrap())
            .execute()
            .await
            .unwrap();

        let item_field = Arc::new(Field::new("item", DataType::Float32, false));
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new(
                "vec",
                DataType::FixedSizeList(Arc::clone(&item_field), 3),
                false,
            ),
        ]));
        let ids = StringArray::from(vec!["unit", "zero", "nan_vec"]);
        let values = Float32Array::from(vec![
            1.0_f32,
            0.0,
            0.0, // unit
            0.0,
            0.0,
            0.0, // zero-norm (cosine distance is 0/0 = NaN in LanceDB)
            f32::NAN,
            1.0,
            0.0, // NaN-containing vector
        ]);
        let vecs = FixedSizeListArray::new(item_field, 3, Arc::new(values), None);
        let batch = RecordBatch::try_new(schema, vec![Arc::new(ids), Arc::new(vecs)]).unwrap();
        let reader: Box<dyn RecordBatchReader + Send> = Box::new(RecordBatchIterator::new(
            vec![Ok(batch.clone())].into_iter(),
            batch.schema(),
        ));
        conn.create_table("media", reader).execute().await.unwrap();
        let adapter = LanceAdapter::open_embedded(dir.path()).await.unwrap();
        let cancel = CancellationToken::new();

        let make_item = |id: &str, vec: Vec<f32>| MediaItemSummary {
            id: id.into(),
            source_reference: None,
            status: MediaItemStatus::Valid,
            descriptor: None,
            sha256: None,
            label: None,
            expected_label: None,
            label_mismatch: false,
            vector: Some(vec),
            preview_bytes: None,
        };
        let gallery = MediaGalleryReport {
            table: "media".into(),
            resolved_version: 1,
            items: vec![
                make_item("unit", vec![1.0, 0.0, 0.0]),
                make_item("zero", vec![0.0, 0.0, 0.0]),
                make_item("nan_vec", vec![f32::NAN, 1.0, 0.0]),
            ],
            exact_duplicate_groups: Vec::new(),
            label_mismatch_ids: Vec::new(),
            corrupt_or_blocked_ids: Vec::new(),
            preview_bytes_retained: 0,
            preview_budget_exhausted: false,
        };

        // 1. Valid anchor against table containing zero-norm and NaN vectors.
        let report = find_similar_media_items(
            &adapter,
            &gallery,
            "unit",
            "vec",
            "id",
            DistanceMetric::Cosine,
            10,
            None,
            Some(0.1),
            &cancel,
        )
        .await
        .unwrap();
        assert!(!report.hits.is_empty());
        for hit in &report.hits {
            assert!(
                hit.distance.is_finite(),
                "hit `{}` had non-finite distance {}",
                hit.id,
                hit.distance
            );
        }
        let json = serde_json::to_string(&report).unwrap();
        let roundtrip: MediaSimilarityReport = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, report);

        // 2. Zero-norm anchor under cosine distance produces finite fallback distances.
        let zero_report = find_similar_media_items(
            &adapter,
            &gallery,
            "zero",
            "vec",
            "id",
            DistanceMetric::Cosine,
            10,
            None,
            Some(0.1),
            &cancel,
        )
        .await
        .unwrap();
        for hit in &zero_report.hits {
            assert!(
                hit.distance.is_finite(),
                "zero-norm query hit `{}` had non-finite distance {}",
                hit.id,
                hit.distance
            );
        }
        let zero_json = serde_json::to_string(&zero_report).unwrap();
        let zero_roundtrip: MediaSimilarityReport = serde_json::from_str(&zero_json).unwrap();
        assert_eq!(zero_roundtrip, zero_report);

        // 3. NaN-containing anchor is rejected with InvalidInput.
        let nan_err = find_similar_media_items(
            &adapter,
            &gallery,
            "nan_vec",
            "vec",
            "id",
            DistanceMetric::Cosine,
            10,
            None,
            Some(0.1),
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(matches!(nan_err, MediaLabError::InvalidInput(_)));
    }
}
