use super::*;

#[test]
fn cards_per_row_fits_whole_cards_and_never_returns_zero() {
    assert_eq!(cards_per_row(1000.0, 176.0, 12.0), 5);
    assert_eq!(cards_per_row(176.0, 176.0, 12.0), 1);
    assert_eq!(cards_per_row(10.0, 176.0, 12.0), 1);
    assert_eq!(cards_per_row(f32::NAN, 176.0, 12.0), 1);
    assert_eq!(cards_per_row(1000.0, 0.0, 12.0), 1);
}

#[test]
fn cards_stretch_to_end_the_row_at_the_wall_edge() {
    // 5 cards of 176 + 4 gaps of 12 = 928; the 72 left over is shared out.
    let width = card_fill_width(1000.0, 176.0, 12.0, 5);
    assert!((width - 190.4).abs() < 0.01);
    assert!((5.0 * width + 4.0 * 12.0 - 1000.0).abs() < 0.01);
    assert_eq!(card_fill_width(100.0, 176.0, 12.0, 1), 176.0);
    assert_eq!(card_fill_width(f32::NAN, 176.0, 12.0, 3), 176.0);
}

#[test]
fn a_column_that_names_its_role_needs_no_role_word() {
    assert!(names_its_role("vector", "vector"));
    assert!(names_its_role("Image_Vector", "vector"));
    assert!(names_its_role("item_id", "id"));
    assert!(!names_its_role("emb", "vector"));
    assert!(!names_its_role("category", "label"));
}

#[test]
fn row_count_rounds_up() {
    assert_eq!(row_count(0, 4), 0);
    assert_eq!(row_count(4, 4), 1);
    assert_eq!(row_count(5, 4), 2);
    assert_eq!(row_count(5, 0), 5);
}

#[test]
fn decode_window_covers_visible_rows_plus_lookahead() {
    assert_eq!(decode_window(0..2, 4, 512), 0..12);
    assert_eq!(decode_window(10..12, 4, 512), 40..52);
    assert_eq!(decode_window(126..128, 4, 510), 504..510);
    assert_eq!(decode_window(200..210, 4, 10), 10..10);
}
use crate::lance::view_model::SearchVectorColumn;

fn schema() -> LabSchema {
    LabSchema {
        resolved_version: 3,
        columns: Vec::new(),
        vector_columns: vec![SearchVectorColumn {
            path: "vector".into(),
            dimensions: 16,
        }],
        id_columns: vec!["product_id".into(), "sku".into()],
        text_columns: vec![
            "product_id".into(),
            "sku".into(),
            "source_path".into(),
            "label".into(),
        ],
        binary_columns: vec!["image".into()],
        scalar_columns: vec![
            "product_id".into(),
            "sku".into(),
            "label".into(),
            "expected_label".into(),
            "source_path".into(),
            "image".into(),
        ],
    }
}

fn item(id: &str, label: Option<&str>) -> MediaItemSummary {
    MediaItemSummary {
        id: id.to_owned(),
        source_reference: Some(format!("{id}.png")),
        status: MediaItemStatus::Valid,
        descriptor: None,
        sha256: None,
        label: label.map(ToOwned::to_owned),
        expected_label: None,
        label_mismatch: false,
        vector: None,
        preview_bytes: None,
    }
}

fn gallery(items: Vec<MediaItemSummary>) -> MediaGalleryReport {
    MediaGalleryReport {
        table: "products".into(),
        resolved_version: 3,
        items,
        exact_duplicate_groups: Vec::new(),
        label_mismatch_ids: Vec::new(),
        corrupt_or_blocked_ids: Vec::new(),
        preview_bytes_retained: 0,
        preview_budget_exhausted: false,
    }
}

#[test]
fn review_verdict_counts_what_needs_a_look() {
    assert_eq!(review_verdict(None), ReviewVerdict::NotLoaded);
    let clean = gallery(vec![item("a", Some("mug")), item("b", None)]);
    assert_eq!(
        review_verdict(Some(&clean)),
        ReviewVerdict::Clean { valid: 2 }
    );

    let mut corrupt = item("c", Some("lamp"));
    corrupt.status = MediaItemStatus::CorruptOrUnsupported {
        reason: "invalid PNG".into(),
    };
    let mut empty = item("d", None);
    empty.status = MediaItemStatus::NullMedia;
    let mut mismatch = item("e", Some("mug"));
    mismatch.label_mismatch = true;
    let mut report = gallery(vec![
        item("a", None),
        item("b", None),
        corrupt,
        empty,
        mismatch,
    ]);
    report
        .exact_duplicate_groups
        .push(sqlly_services::media_lab::ExactDuplicateGroup {
            sha256: "x".into(),
            byte_length: 3,
            item_ids: vec!["a".into(), "b".into()],
        });
    assert_eq!(
        review_verdict(Some(&report)),
        ReviewVerdict::Issues {
            duplicate_groups: 1,
            label_mismatches: 1,
            unreadable: 1,
            valid: 3,
            total: 5,
        }
    );
}

#[test]
fn schema_defaults_pick_binary_media_then_path_columns() {
    let mut form = MediaForm::default();
    form.set_schema(&schema(), Some("sku"));
    assert_eq!(form.id_column.as_deref(), Some("sku"));
    assert_eq!(form.source_column.as_deref(), Some("image"));
    assert_eq!(form.source_kind, MediaSourceKind::InlineBinaryColumn);
    assert_eq!(form.vector_column.as_deref(), Some("vector"));
    assert_eq!(form.label_column.as_deref(), Some("label"));
    assert_eq!(
        form.expected_label_column.as_deref(),
        Some("expected_label")
    );

    let mut path_schema = schema();
    path_schema.binary_columns.clear();
    let mut form = MediaForm::default();
    form.set_schema(&path_schema, None);
    assert_eq!(form.source_column.as_deref(), Some("source_path"));
    assert_eq!(form.source_kind, MediaSourceKind::ScopedPathColumn);
}

#[test]
fn a_path_column_is_inferred_when_every_text_column_could_be_an_id() {
    // The Lance backend lists every text column as an id candidate.
    let text = [
        "item_id",
        "category",
        "label",
        "source_path",
        "media_status",
    ];
    let mut schema = schema();
    schema.binary_columns.clear();
    schema.id_columns = text.iter().map(|name| name.to_string()).collect();
    schema.text_columns = schema.id_columns.clone();
    let mut form = MediaForm::default();
    form.set_schema(&schema, None);
    assert_eq!(form.id_column.as_deref(), Some("item_id"));
    assert_eq!(form.source_column.as_deref(), Some("source_path"));
    assert_eq!(form.source_kind, MediaSourceKind::ScopedPathColumn);
}

#[test]
fn gallery_request_validates_columns_limits_and_the_approved_root() {
    let mut form = MediaForm::default();
    form.set_schema(&schema(), None);
    let request = form.request("products", Some(3), &schema()).unwrap();
    assert_eq!(request.table, "products");
    assert_eq!(request.version, Some(3));
    assert_eq!(request.id_column, "product_id");
    assert_eq!(request.source_column, "image");
    assert_eq!(request.limit, 64);
    assert_eq!(request.offset, 0);
    assert!(request.approved_root.is_none());

    form.limit = "999".into();
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(MediaValidation::Limit)
    );
    form.limit = "64".into();
    form.offset = "-1".into();
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(MediaValidation::Offset)
    );
    form.offset = "0".into();
    form.source_column = form.id_column.clone();
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(MediaValidation::SameColumn)
    );
    form.source_column = Some("source_path".into());
    form.source_kind = MediaSourceKind::ScopedPathColumn;
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(MediaValidation::ApprovedRootRequired)
    );
    form.approved_root = Some("relative/dir".into());
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(MediaValidation::ApprovedRootRelative)
    );
    // "/tmp/demo-media" is not absolute on Windows, so use a real path for the platform.
    let root = std::env::temp_dir().join("demo-media");
    form.approved_root = Some(format!(" {} ", root.display()));
    let request = form.request("products", None, &schema()).unwrap();
    assert_eq!(request.approved_root.as_deref(), Some(root.as_path()));
    form.vector_column = Some("missing".into());
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(MediaValidation::VectorColumnInvalid)
    );
}

#[test]
fn source_and_label_candidates_skip_the_id_and_media_columns() {
    assert_eq!(
        source_candidates(&schema()),
        vec!["image", "product_id", "sku", "source_path", "label"]
    );
    assert_eq!(
        label_candidates(&schema(), Some("sku")),
        vec![
            "product_id",
            "label",
            "expected_label",
            "source_path",
            "image"
        ]
    );
    let mut form = MediaForm::default();
    form.set_schema(&schema(), None);
    form.source_column = Some("source_path".into());
    form.source_kind = MediaSourceKind::ScopedPathColumn;
    form.approved_root = Some(std::env::temp_dir().display().to_string());
    let request = form.request("products", None, &schema()).unwrap();
    assert_eq!(request.source_column, "source_path");
    assert_eq!(request.source_kind, MediaSourceKind::ScopedPathColumn);
}

#[test]
fn similarity_request_needs_a_vector_and_validates_top_k_and_threshold() {
    let mut form = MediaForm::default();
    form.set_schema(&schema(), None);
    form.vector_column = None;
    assert_eq!(
        form.similarity_request("product-0001", &schema()).err(),
        Some(MediaValidation::VectorRequiredForSimilarity)
    );
    form.vector_column = Some("vector".into());
    form.top_k = "0".into();
    assert_eq!(
        form.similarity_request("product-0001", &schema()).err(),
        Some(MediaValidation::TopK)
    );
    form.top_k = "12".into();
    form.near_duplicate_threshold = "-0.5".into();
    assert_eq!(
        form.similarity_request("product-0001", &schema()).err(),
        Some(MediaValidation::Threshold)
    );
    form.near_duplicate_threshold = " 0.25 ".into();
    let request = form.similarity_request("product-0001", &schema()).unwrap();
    assert_eq!(request.anchor_id, "product-0001");
    assert_eq!(request.top_k, 12);
    assert_eq!(request.near_duplicate_threshold, Some(0.25));
    assert_eq!(request.metric, DistanceMetric::Cosine);
}

#[test]
fn filters_follow_the_review_queue_and_label_values() {
    let mut items = vec![
        item("a", Some("shoe")),
        item("b", Some("shoe")),
        item("c", None),
    ];
    // The review queue reads the per-item mismatch flag.
    items[1].expected_label = Some("boot".into());
    items[1].label_mismatch = true;
    let mut report = gallery(items.clone());
    report.label_mismatch_ids = vec!["b".into()];
    let reasons = review_reasons(&report, None);
    assert!(matches_filter(
        &items[1],
        &GalleryFilter::NeedsReview,
        &reasons
    ));
    assert!(!matches_filter(
        &items[0],
        &GalleryFilter::NeedsReview,
        &reasons
    ));
    let values = label_values(&items);
    assert_eq!(values, vec!["shoe".to_owned(), NULL_LABEL.to_owned()]);
    assert_eq!(
        filter_items(&items, &GalleryFilter::Label("shoe".into()), &reasons).len(),
        2
    );
    assert_eq!(
        filter_items(&items, &GalleryFilter::Label(NULL_LABEL.into()), &reasons).len(),
        1
    );
    assert_eq!(filter_items(&items, &GalleryFilter::All, &reasons).len(), 3);
    let label_filter = GalleryFilter::from_option_index(FIXED_FILTERS, &values);
    assert_eq!(label_filter, GalleryFilter::Label("shoe".into()));
    assert_eq!(label_filter.option_index(&values), FIXED_FILTERS);
    assert_eq!(
        GalleryFilter::from_option_index(99, &values),
        GalleryFilter::All
    );
}

#[test]
fn exact_duplicate_groups_are_reported_on_every_member_card() {
    let items = vec![item("a", None), item("b", None), item("c", None)];
    let mut report = gallery(items.clone());
    report
        .exact_duplicate_groups
        .push(sqlly_services::media_lab::ExactDuplicateGroup {
            sha256: "abc".into(),
            byte_length: 10,
            item_ids: vec!["a".into(), "b".into()],
        });
    let cards = cards(&items, &report);
    assert_eq!(cards[0].duplicate_group, Some((1, 2)));
    assert_eq!(cards[1].duplicate_group, Some((1, 2)));
    assert_eq!(cards[2].duplicate_group, None);
    assert_eq!(review_rows(&report, None).len(), 1);
}

#[test]
fn a_duplicate_review_row_names_the_other_records_original_first() {
    let items = vec![item("a", None), item("b", None), item("c", None)];
    let mut report = gallery(items);
    report
        .exact_duplicate_groups
        .push(sqlly_services::media_lab::ExactDuplicateGroup {
            sha256: "abc".into(),
            byte_length: 10,
            item_ids: vec!["a".into(), "b".into(), "c".into()],
        });
    let rows = review_rows(&report, None);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "b");
    assert_eq!(same_bytes_as(&report, &rows[0]), ["a", "c"]);
    assert_eq!(same_bytes_as(&report, &rows[1]), ["a", "b"]);
}

#[test]
fn preview_plan_only_decodes_supported_images_within_the_pixel_budget() {
    let mut current = item("a", None);
    current.preview_bytes = Some(vec![1, 2, 3]);
    current.descriptor = Some(MediaDescriptor {
        kind: MediaKind::Png,
        byte_length: 3,
        dimensions: Some(sqlly_lance::media::MediaDimensions {
            width: 64,
            height: 64,
        }),
    });
    assert_eq!(preview_plan(&current), PreviewPlan::Decode);
    current.descriptor = Some(MediaDescriptor {
        kind: MediaKind::Bmp,
        byte_length: 3,
        dimensions: None,
    });
    assert_eq!(preview_plan(&current), PreviewPlan::UnsupportedFormat);
    current.descriptor = Some(MediaDescriptor {
        kind: MediaKind::Png,
        byte_length: 3,
        dimensions: Some(sqlly_lance::media::MediaDimensions {
            width: 10_000,
            height: 10_000,
        }),
    });
    assert_eq!(preview_plan(&current), PreviewPlan::TooLarge);
    assert_eq!(preview_plan(&item("b", None)), PreviewPlan::NoMedia);
}

#[test]
fn fit_inside_fills_the_frame_and_keeps_the_aspect_ratio() {
    // The sixth critique: 64-pixel samples sat at 64 points in a card
    // built for 184.
    assert_eq!(fit_inside(64, 64, 190.0, 184.0), (184.0, 184.0));
    assert_eq!(fit_inside(1024, 512, 190.0, 184.0), (190.0, 95.0));
    assert_eq!(fit_inside(100, 400, 190.0, 184.0), (46.0, 184.0));
    assert_eq!(fit_inside(0, 10, 190.0, 184.0), (0.0, 0.0));
}

#[test]
fn thumbnail_size_keeps_aspect_ratio_inside_the_edge() {
    assert_eq!(thumbnail_size(64, 64, 256), (64, 64));
    assert_eq!(thumbnail_size(1024, 512, 256), (256, 128));
    assert_eq!(thumbnail_size(1, 4000, 256), (1, 256));
    assert_eq!(thumbnail_size(0, 100, 256), (0, 0));
}

#[test]
fn thumbnail_cache_evicts_the_least_recently_decoded_entries() {
    // Room for two 4x4 RGBA thumbnails (64 bytes each) or one 8x8 one.
    let mut cache = ThumbnailCache::new(2, 256);
    assert!(cache.insert("a", 4, 4).is_empty());
    assert!(cache.insert("b", 4, 4).is_empty());
    assert!(
        cache.insert("a", 4, 4).is_empty(),
        "re-inserting refreshes the order"
    );
    assert_eq!(cache.insert("c", 4, 4), vec!["b".to_owned()]);
    assert!(cache.contains("a"));
    assert!(!cache.contains("b"));
    assert_eq!(cache.bytes(), 128);
    assert_eq!(
        cache.insert("d", 8, 8),
        vec!["a".to_owned(), "c".to_owned()]
    );
    assert_eq!(cache.len(), 1);
    assert_eq!(
        cache.insert("e", 16, 16),
        vec!["d".to_owned(), "e".to_owned()]
    );
    assert!(cache.is_empty());
    cache.insert("f", 2, 2);
    cache.remove("f");
    assert_eq!(cache.bytes(), 0);
}

#[test]
fn reusable_filter_round_trips_and_rejects_unknown_versions() {
    let mut form = MediaForm::default();
    form.set_schema(&schema(), None);
    let filter = ReviewFilter::capture("products", &form, &GalleryFilter::Label("shoe".into()));
    let raw = filter.to_json();
    let parsed = ReviewFilter::parse(&raw).unwrap();
    assert_eq!(parsed, filter);
    assert_eq!(parsed.gallery_filter(), GalleryFilter::Label("shoe".into()));
    let mut target = MediaForm::default();
    parsed.apply_to(&mut target);
    assert_eq!(target.source_column.as_deref(), Some("image"));
    assert_eq!(
        ReviewFilter::parse(&raw.replace("\"schema_version\": 1", "\"schema_version\": 2")).err(),
        Some(FilterError::UnsupportedSchemaVersion(2))
    );
    assert!(matches!(
        ReviewFilter::parse("{not json").err(),
        Some(FilterError::InvalidJson(_))
    ));
    let missing_label = raw.replace("\"label\": \"shoe\"", "\"label\": null");
    assert_eq!(
        ReviewFilter::parse(&missing_label).err(),
        Some(FilterError::MissingLabel)
    );
}

#[test]
fn only_problem_items_show_a_status_line_on_their_card() {
    assert!(!card_shows_status(&MediaItemStatus::Valid));
    assert!(card_shows_status(&MediaItemStatus::NullMedia));
    assert!(card_shows_status(&MediaItemStatus::CorruptOrUnsupported {
        reason: "bad".into()
    }));
    assert!(card_shows_status(&MediaItemStatus::FileNotFound {
        path: "a.png".into()
    }));
}

#[test]
fn a_truncated_image_names_its_format_without_the_engine_prefix() {
    let truncated = MediaItemStatus::CorruptOrUnsupported {
        reason: "invalid value for `media`: PNG image is truncated or malformed".into(),
    };
    assert_eq!(
        unreadable_image(&truncated),
        Some(UnreadableImage {
            truncated_format: Some("PNG".into()),
            detail: "PNG image is truncated or malformed".into(),
        })
    );
    let header = MediaItemStatus::CorruptOrUnsupported {
        reason: "invalid value for `media`: JPEG frame header image is truncated or malformed"
            .into(),
    };
    assert_eq!(
        unreadable_image(&header)
            .unwrap()
            .truncated_format
            .as_deref(),
        Some("JPEG")
    );
    let other = MediaItemStatus::CorruptOrUnsupported {
        reason: "invalid value for `media`: not a JPEG stream".into(),
    };
    assert_eq!(
        unreadable_image(&other),
        Some(UnreadableImage {
            truncated_format: None,
            detail: "not a JPEG stream".into(),
        })
    );
    let video = MediaItemStatus::CorruptOrUnsupported {
        reason: "video/mp4 media is not decoded".into(),
    };
    assert_eq!(unreadable_image(&video), None);
    assert_eq!(unreadable_image(&MediaItemStatus::Valid), None);
}

#[test]
fn status_relation_and_reason_keys_are_stable() {
    assert_eq!(
        status_key(&MediaItemStatus::Valid),
        "lance.media.status_valid"
    );
    assert_eq!(
        status_key(&MediaItemStatus::CorruptOrUnsupported {
            reason: "bad".into()
        }),
        "lance.media.status_corrupt"
    );
    // A missing file names the folder problem, not a corrupt image.
    let missing = MediaItemStatus::FileNotFound {
        path: "images/p1.png".into(),
    };
    assert_eq!(status_key(&missing), "lance.media.status_file_not_found");
    assert_eq!(status_detail(&missing), Some("images/p1.png"));
    assert_eq!(
        status_detail(&MediaItemStatus::BlockedRemoteUri {
            reason: "https://x".into()
        }),
        Some("https://x")
    );
    assert_eq!(
        relation_key(&SimilarityRelation::Neighbor),
        "lance.media.relation_neighbor"
    );
    assert_eq!(
        review_reason_key(&ReviewReason::LabelMismatch {
            stored: "a".into(),
            expected: "b".into()
        }),
        "lance.media.review_label_mismatch"
    );
    let rows = neighbor_rows(&[SimilarMediaHit {
        rank: 1,
        id: "x".into(),
        distance: 0.5,
        relation: SimilarityRelation::ExactByteDuplicate,
        label: None,
        sha256: Some("abc".into()),
    }]);
    assert_eq!(rows[0].rank, 1);
    assert_eq!(rows[0].distance, 0.5);
}

#[test]
fn card_captions_count_only_what_the_card_shows() {
    let card = |status: MediaItemStatus, duplicate_group: Option<(usize, usize)>| GalleryCard {
        id: "product-0001".into(),
        label: Some("bottle".into()),
        expected_label: None,
        label_mismatch: false,
        status,
        decode_error: None,
        sha256: None,
        descriptor: None,
        source_reference: None,
        has_preview: true,
        duplicate_group,
    };
    assert_eq!(
        card_caption_layout(&card(MediaItemStatus::Valid, None), 2),
        (2, 2)
    );
    assert_eq!(
        card_caption_layout(&card(MediaItemStatus::Valid, Some((1, 2))), 2),
        (3, 3)
    );
    assert_eq!(
        card_caption_layout(&card(MediaItemStatus::NullMedia, Some((1, 2))), 2),
        (4, 5)
    );
    // A status that fits on one line reserves one line, not two.
    assert_eq!(
        card_caption_layout(&card(MediaItemStatus::NullMedia, None), 1),
        (3, 3)
    );
    assert_eq!(
        card_caption_layout(&card(MediaItemStatus::NullMedia, None), 5),
        (3, 4)
    );
}

#[test]
fn a_neighbor_at_distance_zero_reads_as_the_anchors_vector() {
    let row = |relation, distance| NeighborRow {
        rank: 2,
        id: "product-0120".into(),
        relation,
        distance,
        label: None,
        sha256: None,
    };
    assert_eq!(
        neighbor_relation_key(&row(SimilarityRelation::Neighbor, 0.0)),
        "lance.media.relation_same_vector"
    );
    assert_eq!(
        neighbor_relation_key(&row(SimilarityRelation::Neighbor, 0.2383)),
        "lance.media.relation_neighbor"
    );
    assert_eq!(
        neighbor_relation_key(&row(SimilarityRelation::SelfItem, 0.0)),
        "lance.media.relation_self"
    );
}
