use sqlly_services::embedding_lab::NormHistogramBin;
use std::collections::BTreeMap;

use super::*;

#[test]
fn scatter_paint_indices_keeps_small_samples_whole() {
    assert_eq!(scatter_paint_indices(5, 10, |_| false), vec![0, 1, 2, 3, 4]);
}

#[test]
fn scatter_paint_indices_thins_evenly_and_keeps_selected_points() {
    let picked = scatter_paint_indices(100, 10, |index| index == 37);
    assert_eq!(picked.len(), 11);
    assert_eq!(&picked[..4], &[0, 10, 20, 30]);
    assert!(picked.contains(&37));
    assert!(picked.windows(2).all(|pair| pair[0] < pair[1]));

    let already = scatter_paint_indices(100, 10, |index| index == 40);
    assert_eq!(already.len(), 10);
}

fn bucket(count: usize, verified: bool, ids: &[&str]) -> AnomalyBucket {
    AnomalyBucket {
        kind: String::new(),
        count,
        is_verified_invalid: verified,
        example_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        note: String::new(),
    }
}

fn report() -> EmbeddingProfileReport {
    EmbeddingProfileReport {
        schema_version: 1,
        table: "products".into(),
        resolved_version: 3,
        vector_column: "vector".into(),
        id_column: "id".into(),
        expected_dimensions: 16,
        vector_layout: Default::default(),
        model_provenance: None,
        scanned_rows: 200,
        bounded_by_row_budget: false,
        missing_vectors: bucket(2, true, &["a", "b"]),
        dimension_mismatches: bucket(0, true, &[]),
        non_finite_vectors: bucket(1, true, &["c"]),
        zero_vectors: bucket(4, true, &["d"]),
        near_zero_vectors: bucket(6, false, &["e"]),
        constant_vectors: bucket(0, false, &[]),
        suspicious_norm_outliers: bucket(5, false, &["f"]),
        duplicate_groups: Vec::new(),
        norm_distribution: NormDistribution {
            valid_count: 193,
            min: Some(0.2),
            p10: Some(0.8),
            p50: Some(1.0),
            p90: Some(1.2),
            p95: Some(1.3),
            max: Some(2.5),
            mean: Some(1.0),
            std_dev: Some(0.1),
            histogram: vec![NormHistogramBin {
                lower: 0.0,
                upper: 1.0,
                count: 100,
            }],
        },
        label_counts: BTreeMap::from([("cat".to_owned(), 150), ("dog".to_owned(), 50)]),
        pca: None,
        drift: None,
        cleanup_predicate: Some("\"id\" IN ('a', 'b')".into()),
    }
}

fn schema() -> LabSchema {
    LabSchema {
        resolved_version: 3,
        columns: Vec::new(),
        vector_columns: vec![crate::lance::view_model::SearchVectorColumn {
            path: "vector".into(),
            dimensions: 16,
        }],
        id_columns: vec!["id".into()],
        text_columns: vec!["id".into(), "label".into(), "title".into()],
        binary_columns: vec![],
        scalar_columns: vec!["id".into(), "label".into(), "title".into(), "price".into()],
    }
}

fn form() -> ObservatoryForm {
    let mut form = ObservatoryForm::default();
    form.set_schema(&schema(), None);
    form
}

#[test]
fn form_builds_a_profile_request_with_budgets_and_comparison() {
    let mut form = form();
    form.label_column = Some("label".into());
    form.compare_version = Some(1);
    let request = form.request("products", None, &schema()).unwrap();
    assert_eq!(request.table, "products");
    assert_eq!(request.vector_column, "vector");
    assert_eq!(request.id_column, "id");
    assert_eq!(request.label_column.as_deref(), Some("label"));
    assert_eq!(request.compare_version, Some(1));
    assert_eq!(request.row_budget, 25_000);
    assert_eq!(request.sample_budget, 512);
}

#[test]
fn form_rejects_missing_columns_reserved_labels_and_bad_budgets() {
    let mut form = form();
    form.label_column = Some("id".into());
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(ObservatoryValidation::LabelColumnReserved)
    );
    form.label_column = None;
    form.compare_version = Some(3);
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(ObservatoryValidation::SameVersion)
    );
    form.compare_version = None;
    form.row_budget = "999999".into();
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(ObservatoryValidation::RowBudget)
    );
    form.row_budget = "25000".into();
    form.sample_budget = "0".into();
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(ObservatoryValidation::SampleBudget)
    );
    form.sample_budget = "512".into();
    form.vector_column = None;
    assert_eq!(
        form.request("products", None, &schema()).err(),
        Some(ObservatoryValidation::VectorColumnRequired)
    );
}

#[test]
fn variable_columns_need_an_expected_dimension_and_fixed_ones_may_override() {
    let mut schema = schema();
    schema.columns.push(sqlly_core::ResultColumn {
        name: "raw".into(),
        data_type: "List(Float32)".into(),
        nullable: true,
    });
    let mut form = form();
    assert_eq!(
        form.request("p", None, &schema)
            .unwrap()
            .expected_dimensions,
        None
    );
    form.expected_dimensions = "8".into();
    assert_eq!(
        form.request("p", None, &schema)
            .unwrap()
            .expected_dimensions,
        Some(8)
    );
    form.vector_column = Some("raw".into());
    form.expected_dimensions = String::new();
    assert_eq!(
        form.request("p", None, &schema).err(),
        Some(ObservatoryValidation::ExpectedDimensions)
    );
    form.expected_dimensions = "0".into();
    assert_eq!(
        form.request("p", None, &schema).err(),
        Some(ObservatoryValidation::ExpectedDimensions)
    );
    form.expected_dimensions = " 3 ".into();
    let request = form.request("p", None, &schema).unwrap();
    assert_eq!(
        (request.vector_column.as_str(), request.expected_dimensions),
        ("raw", Some(3))
    );
    // A schema reload keeps a variable column the schema still has.
    form.set_schema(&schema, None);
    assert_eq!(form.vector_column.as_deref(), Some("raw"));
}

#[test]
fn label_candidates_exclude_the_id_column() {
    let form = form();
    assert_eq!(
        form.label_candidates(&schema()),
        vec!["label", "title", "price"]
    );
}

#[test]
fn anomaly_rows_keep_the_verified_flag_per_bucket() {
    let rows = anomaly_rows(&report());
    assert_eq!(rows.len(), AnomalyKind::ALL.len());
    assert_eq!(rows[0].kind, AnomalyKind::MissingVectors);
    assert_eq!(rows[0].count, 2);
    assert!(rows[0].verified_invalid);
    assert_eq!(rows[0].example_ids, vec!["a", "b"]);
    assert_eq!(rows[4].kind, AnomalyKind::NearZeroVectors);
    assert!(
        !rows[4].verified_invalid,
        "near-zero is a suspicion, not a verdict"
    );
}

#[test]
fn label_rows_report_shares() {
    let counts = BTreeMap::from([("cat".to_owned(), 150), ("dog".to_owned(), 50)]);
    let rows = label_rows(&counts);
    assert_eq!(rows[0].label, "cat");
    assert!((rows[0].share - 0.75).abs() < 1e-12);
}

#[test]
fn lasso_selects_only_points_inside_the_closed_polygon() {
    let points = vec![
        PcaPoint2d {
            id: "in".into(),
            label: None,
            norm: 1.0,
            x: 0.5,
            y: 0.5,
        },
        PcaPoint2d {
            id: "out".into(),
            label: None,
            norm: 1.0,
            x: 5.0,
            y: 5.0,
        },
        PcaPoint2d {
            id: "nan".into(),
            label: None,
            norm: 1.0,
            x: f64::NAN,
            y: 0.0,
        },
    ];
    let scale = ScatterScale::fit(&points);
    let mut lasso = Lasso::default();
    lasso.begin(PlanePoint::new(0.0, 0.0));
    // "in" lands near the plane's top-left margin and "out" near the
    // bottom-right one, so this quarter of the plane holds only "in".
    lasso.extend(PlanePoint::new(0.5, 0.0));
    lasso.extend(PlanePoint::new(0.5, 0.5));
    lasso.extend(PlanePoint::new(0.0, 0.5));
    assert!(lasso.finish());
    assert_eq!(lasso.selection(&points, &scale), vec!["in".to_owned()]);
    let mut click = Lasso::default();
    click.begin(PlanePoint::new(0.5, 0.5));
    assert!(!click.finish(), "a click does not leave a lasso behind");
    assert!(click.selection(&points, &scale).is_empty());
}

#[test]
fn lasso_drops_vertices_that_barely_move() {
    let mut lasso = Lasso::default();
    lasso.begin(PlanePoint::new(0.0, 0.0));
    for step in 1..50 {
        lasso.extend(PlanePoint::new(step as f64 * 0.0001, 0.0));
    }
    assert_eq!(lasso.vertices.len(), 1);
    lasso.clear();
    assert!(!lasso.active && lasso.vertices.is_empty());
}

#[test]
fn scatter_scale_keeps_the_aspect_ratio_and_skips_non_finite_points() {
    let points = vec![
        PcaPoint2d {
            id: "a".into(),
            label: None,
            norm: 1.0,
            x: 0.0,
            y: 0.0,
        },
        PcaPoint2d {
            id: "b".into(),
            label: None,
            norm: 1.0,
            x: 10.0,
            y: 2.0,
        },
        PcaPoint2d {
            id: "nan".into(),
            label: None,
            norm: 1.0,
            x: f64::NAN,
            y: f64::NAN,
        },
    ];
    let scale = ScatterScale::fit(&points);
    let a = scale.place(0.0, 0.0).unwrap();
    let b = scale.place(10.0, 2.0).unwrap();
    assert!((a.x - ScatterScale::MARGIN).abs() < 1e-9);
    assert!((b.x - (1.0 - ScatterScale::MARGIN)).abs() < 1e-9);
    assert!(a.y < b.y, "y grows downwards in plane coordinates");
    assert!(scale.place(f64::NAN, 0.0).is_none());
    let single = ScatterScale::fit(&points[..1]);
    assert!(single.place(0.0, 0.0).is_some());
}

#[test]
fn label_colours_follow_sorted_label_names() {
    let points = vec![
        PcaPoint2d {
            id: "1".into(),
            label: Some("dog".into()),
            norm: 1.0,
            x: 0.0,
            y: 0.0,
        },
        PcaPoint2d {
            id: "2".into(),
            label: Some("cat".into()),
            norm: 1.0,
            x: 0.0,
            y: 0.0,
        },
        PcaPoint2d {
            id: "3".into(),
            label: None,
            norm: 1.0,
            x: 0.0,
            y: 0.0,
        },
    ];
    let indices = label_color_indices(&points);
    assert_eq!(indices.get("cat"), Some(&0));
    assert_eq!(indices.get("dog"), Some(&1));
    assert!(!indices.contains_key(NULL_LABEL));
}

#[test]
fn point_in_polygon_handles_concave_shapes_and_edges() {
    let concave = [
        PlanePoint::new(0.0, 0.0),
        PlanePoint::new(1.0, 0.0),
        PlanePoint::new(1.0, 1.0),
        PlanePoint::new(0.5, 0.4),
        PlanePoint::new(0.0, 1.0),
    ];
    // At y = 0.8 the notch spans x ≈ 0.167..0.833.
    assert!(point_in_polygon(PlanePoint::new(0.1, 0.8), &concave));
    assert!(point_in_polygon(PlanePoint::new(0.5, 0.2), &concave));
    assert!(!point_in_polygon(PlanePoint::new(0.3, 0.8), &concave));
    assert!(!point_in_polygon(PlanePoint::new(0.5, 0.9), &concave));
    assert!(!point_in_polygon(PlanePoint::new(0.2, 0.8), &concave[..2],));
}

#[test]
fn norm_stats_preserve_the_display_order() {
    let stats = norm_stats(&report().norm_distribution);
    assert_eq!(stats.len(), 9);
    assert_eq!(stats[0], Some(193.0));
    assert_eq!(stats[1], Some(0.2));
    assert_eq!(stats[8], Some(0.1));
}

fn plotted(id: &str, x: f64, y: f64) -> PcaPoint2d {
    PcaPoint2d {
        id: id.into(),
        label: None,
        norm: 1.0,
        x,
        y,
    }
}

#[test]
fn a_flat_pc2_is_centred_and_reported_as_a_line() {
    // PC2 carries no variance: every point has y = 0.
    let points: Vec<PcaPoint2d> = (0..512)
        .map(|index| plotted(&index.to_string(), f64::from(index), 0.0))
        .collect();
    let scale = ScatterScale::fit(&points);
    let first = scale.place(0.0, 0.0).unwrap();
    let last = scale.place(511.0, 0.0).unwrap();
    // Centred vertically, not pinned along the top edge; PC1 still spans the
    // plane between its margins.
    assert!((first.y - 0.5).abs() < 1e-9, "{first:?}");
    assert!((first.x - ScatterScale::MARGIN).abs() < 1e-9);
    assert!((last.x - (1.0 - ScatterScale::MARGIN)).abs() < 1e-9);
    assert_eq!(ScatterSpread::of(&points), ScatterSpread::Line);
    // Rounding noise on PC2 is still a line.
    let noisy = vec![plotted("a", 0.0, 0.0), plotted("b", 10.0, 1e-12)];
    assert_eq!(ScatterSpread::of(&noisy), ScatterSpread::Line);
}

#[test]
fn scatter_spread_tells_planes_lines_and_single_points_apart() {
    let plane = vec![plotted("a", 0.0, 0.0), plotted("b", 4.0, 1.0)];
    assert_eq!(ScatterSpread::of(&plane), ScatterSpread::Plane);
    let same = vec![plotted("a", 2.0, 3.0), plotted("b", 2.0, 3.0)];
    assert_eq!(ScatterSpread::of(&same), ScatterSpread::Point);
    let centred = ScatterScale::fit(&same).place(2.0, 3.0).unwrap();
    assert!((centred.x - 0.5).abs() < 1e-9 && (centred.y - 0.5).abs() < 1e-9);
    // Nothing finite to plot is not a degenerate sample.
    assert_eq!(ScatterSpread::of(&[]), ScatterSpread::Plane);
    assert_eq!(
        ScatterSpread::of(&[plotted("nan", f64::NAN, 0.0)]),
        ScatterSpread::Plane
    );
}

#[test]
fn every_anomaly_kind_has_its_own_note() {
    // translation_coverage checks each key exists in every locale.
    let keys: std::collections::BTreeSet<_> = AnomalyKind::ALL
        .iter()
        .map(|kind| kind.note_key())
        .collect();
    assert_eq!(keys.len(), AnomalyKind::ALL.len());
    assert!(
        keys.iter()
            .all(|key| key.starts_with("lance.observatory.anomaly_note_"))
    );
}

#[test]
fn the_profile_verdict_names_what_was_found_or_says_healthy() {
    let report = report();
    match profile_verdict(&report) {
        ProfileVerdict::Found {
            vectors,
            dimensions,
            checks,
            found,
        } => {
            assert_eq!((vectors, dimensions, checks), (200, 16, 7));
            assert_eq!(found.len(), 5);
            assert_eq!(found[0], (AnomalyKind::MissingVectors, 2));
        }
        other => panic!("{other:?}"),
    }
    let mut clean = report.clone();
    for bucket in [
        &mut clean.missing_vectors,
        &mut clean.non_finite_vectors,
        &mut clean.zero_vectors,
        &mut clean.near_zero_vectors,
        &mut clean.suspicious_norm_outliers,
    ] {
        bucket.count = 0;
    }
    assert_eq!(
        profile_verdict(&clean),
        ProfileVerdict::Clean {
            vectors: 200,
            dimensions: 16,
            checks: 7
        }
    );
    let mut empty = clean.clone();
    empty.scanned_rows = 0;
    assert_eq!(profile_verdict(&empty), ProfileVerdict::Empty);
}

#[test]
fn zero_anomaly_rows_collapse_unless_every_check_is_asked_for() {
    let rows = anomaly_rows(&report());
    // dimension_mismatches (1) and constant_vectors (5) found nothing.
    assert_eq!(visible_anomaly_rows(&rows, false), vec![0, 2, 3, 4, 6]);
    assert_eq!(visible_anomaly_rows(&rows, true).len(), 7);
}

#[test]
fn exported_report_carries_stable_kinds_and_localized_notes() {
    let mut source = report();
    source.zero_vectors.note = "All vector components are zero.".into();
    let exported = localized_report(&source, |kind| format!("note for {}", kind.key()));
    for kind in AnomalyKind::ALL {
        let bucket = kind.bucket(&exported);
        assert_eq!(bucket.kind, kind.id());
        assert_eq!(bucket.note, format!("note for {}", kind.key()));
        assert_eq!(bucket.count, kind.bucket(&source).count);
    }
    let json = serde_json::to_value(&exported).unwrap();
    assert_eq!(json["suspicious_norm_outliers"]["kind"], "norm_outliers");
}

#[test]
fn default_budgets_are_plain_ascii_digits_across_languages() {
    let _de = crate::localization::test_language(sqlly_i18n::Language::German);
    let mut form = ObservatoryForm::default();
    assert!(
        form.row_budget.chars().all(|c| c.is_ascii_digit()),
        "row_budget must not contain locale grouping: {}",
        form.row_budget
    );
    assert!(
        form.sample_budget.chars().all(|c| c.is_ascii_digit()),
        "sample_budget must not contain locale grouping: {}",
        form.sample_budget
    );
    form.set_schema(&schema(), None);
    drop(_de);

    let _en = crate::localization::test_language(sqlly_i18n::Language::English);
    let request = form.request("products", None, &schema()).unwrap();
    assert_eq!(request.row_budget, 25_000);
    assert_eq!(request.sample_budget, 512);
}

fn overlay_report() -> VersionOverlayReport {
    use sqlly_services::embedding_lab::VersionOverlayPoint;
    VersionOverlayReport {
        base_version: 2,
        compare_version: 5,
        points: vec![
            VersionOverlayPoint {
                key: "moved-1".into(),
                x_a: 0.0,
                y_a: 0.0,
                x_b: Some(4.0),
                y_b: Some(3.0),
                displacement: Some(5.0),
                cosine_drift: Some(0.25),
                status: VersionPointStatus::Moved,
            },
            VersionOverlayPoint {
                key: "same-1".into(),
                x_a: 1.0,
                y_a: 1.0,
                x_b: Some(1.0),
                y_b: Some(1.0),
                displacement: Some(0.0),
                cosine_drift: Some(0.0),
                status: VersionPointStatus::Unchanged,
            },
            VersionOverlayPoint {
                key: "removed-1".into(),
                x_a: -1.0,
                y_a: 0.5,
                x_b: None,
                y_b: None,
                displacement: None,
                cosine_drift: None,
                status: VersionPointStatus::OnlyInBase,
            },
            VersionOverlayPoint {
                key: "added-1".into(),
                x_a: 8.0,
                y_a: 2.0,
                x_b: Some(8.0),
                y_b: Some(2.0),
                displacement: None,
                cosine_drift: None,
                status: VersionPointStatus::OnlyInCompare,
            },
            VersionOverlayPoint {
                key: "nan-1".into(),
                x_a: f32::NAN,
                y_a: 0.0,
                x_b: None,
                y_b: None,
                displacement: None,
                cosine_drift: None,
                status: VersionPointStatus::OnlyInBase,
            },
        ],
        matched_count: 2,
        added_count: 1,
        removed_count: 2,
        mean_displacement: 2.5,
        max_displacement: 5.0,
    }
}

#[test]
fn version_overlay_color_roles_and_stats_cover_every_status() {
    assert_eq!(
        version_status_color_role(VersionPointStatus::Moved),
        VersionOverlayColorRole::Moved
    );
    assert_eq!(
        version_status_color_role(VersionPointStatus::OnlyInCompare),
        VersionOverlayColorRole::Added
    );
    assert_eq!(
        version_status_color_role(VersionPointStatus::OnlyInBase),
        VersionOverlayColorRole::Removed
    );
    assert_eq!(
        version_status_color_role(VersionPointStatus::Unchanged),
        VersionOverlayColorRole::Unchanged
    );

    let report = overlay_report();
    let stats = VersionOverlayStats::from_report(&report);
    assert_eq!(stats.base_version, 2);
    assert_eq!(stats.compare_version, 5);
    assert_eq!(stats.moved_count, 1);
    assert_eq!(stats.unchanged_count, 1);
    assert_eq!(stats.added_count, 1);
    assert_eq!(stats.removed_count, 2);
    assert!((stats.mean_displacement - 2.5).abs() < 1e-6);
    assert!((stats.max_displacement - 5.0).abs() < 1e-6);
}

#[test]
fn project_version_overlay_scales_compare_points_and_skips_non_finite() {
    let base_points = vec![plotted("moved-1", 0.0, 0.0), plotted("same-1", 1.0, 1.0)];
    let overlay = overlay_report();
    let scale = ScatterScale::fit_with_overlay(&base_points, Some(&overlay));
    let projected = project_version_overlay(&overlay, &scale);

    // Non-finite point "nan-1" is skipped.
    assert_eq!(projected.len(), 4);
    let moved = projected.iter().find(|p| p.key == "moved-1").unwrap();
    assert_eq!(moved.color_role, VersionOverlayColorRole::Moved);
    let to_plane = moved.to_plane.expect("moved point has compare plane");
    assert!(to_plane.x > moved.from_plane.x);
    assert!(to_plane.y > moved.from_plane.y);

    // Added point at x=8.0 stays inside the padded unit square instead of clipping at 1.0.
    let added = projected.iter().find(|p| p.key == "added-1").unwrap();
    assert_eq!(added.color_role, VersionOverlayColorRole::Added);
    assert!(added.from_plane.x <= 1.0 - ScatterScale::MARGIN + 1e-6);
}

fn hit_candidate(
    id: &str,
    category: ScatterPointCategory,
    screen_x: f32,
    screen_y: f32,
) -> HitCandidate {
    HitCandidate {
        row_id: id.into(),
        category,
        screen_x,
        screen_y,
        plane: PlanePoint::new(0.5, 0.5),
        x: 1.0,
        y: 2.0,
        norm: Some(1.5),
        label: Some("cat".into()),
        displacement: None,
        cosine_drift: None,
        duplicate_partner_id: None,
    }
}

#[test]
fn hit_test_scatter_picks_nearest_point_within_radius_and_ignores_outside() {
    let candidates = vec![
        hit_candidate("far", ScatterPointCategory::Normal, 150.0, 150.0),
        hit_candidate("near", ScatterPointCategory::Normal, 103.0, 104.0),
        hit_candidate("closer", ScatterPointCategory::Normal, 101.0, 101.0),
    ];
    let hit = hit_test_scatter(&candidates, 100.0, 100.0, 14.0, Some(vec![0.1, 0.2])).unwrap();
    assert_eq!(hit.row_id, "closer");
    assert_eq!(hit.category, ScatterPointCategory::Normal);
    assert_eq!(hit.query_vector, Some(vec![0.1, 0.2]));

    // Click far away from all points returns None.
    assert!(hit_test_scatter(&candidates, 10.0, 10.0, 14.0, None).is_none());
    // Non-finite click or non-positive radius returns None.
    assert!(hit_test_scatter(&candidates, f32::NAN, 100.0, 14.0, None).is_none());
    assert!(hit_test_scatter(&candidates, 101.0, 101.0, 0.0, None).is_none());
}

#[test]
fn hit_test_scatter_prioritizes_missed_by_ann_outliers_and_duplicates_over_normal() {
    // Normal point is directly under the cursor, while higher-priority points
    // are slightly farther away but still inside the click radius.
    let candidates = vec![
        hit_candidate("normal", ScatterPointCategory::Normal, 100.0, 100.0),
        hit_candidate("drift", ScatterPointCategory::VersionDrift, 102.0, 100.0),
        hit_candidate("dup", ScatterPointCategory::Duplicate, 104.0, 100.0),
        hit_candidate("outlier", ScatterPointCategory::Outlier, 106.0, 100.0),
        hit_candidate("missed", ScatterPointCategory::MissedByAnn, 108.0, 100.0),
    ];
    assert_eq!(
        hit_test_scatter(&candidates, 100.0, 100.0, 14.0, None)
            .unwrap()
            .row_id,
        "missed"
    );
    assert_eq!(
        hit_test_scatter(&candidates[..4], 100.0, 100.0, 14.0, None)
            .unwrap()
            .row_id,
        "outlier"
    );
    assert_eq!(
        hit_test_scatter(&candidates[..3], 100.0, 100.0, 14.0, None)
            .unwrap()
            .row_id,
        "dup"
    );
    assert_eq!(
        hit_test_scatter(&candidates[..2], 100.0, 100.0, 14.0, None)
            .unwrap()
            .row_id,
        "drift"
    );
}

#[test]
fn duplicate_partner_map_links_group_members_to_another_id() {
    use sqlly_services::embedding_lab::DuplicateVectorGroup;
    let mut rep = report();
    rep.duplicate_groups = vec![DuplicateVectorGroup {
        fingerprint: "fp1".into(),
        count: 3,
        example_ids: vec!["row-1".into(), "row-2".into(), "row-3".into()],
    }];
    let partners = duplicate_partner_map(&rep);
    assert_eq!(partners.get("row-1").map(String::as_str), Some("row-2"));
    assert_eq!(partners.get("row-2").map(String::as_str), Some("row-1"));
    assert_eq!(partners.get("row-3").map(String::as_str), Some("row-1"));
}

#[test]
fn build_detective_handoff_carries_point_columns_and_query_vector() {
    let missed = SelectedScatterPoint {
        row_id: "doc-42".into(),
        category: ScatterPointCategory::MissedByAnn,
        plane: PlanePoint::new(0.25, 0.75),
        x: 1.5,
        y: -0.5,
        norm: Some(1.0),
        label: Some("news".into()),
        displacement: None,
        cosine_drift: None,
        duplicate_partner_id: None,
        query_vector: Some(vec![0.1, 0.2, 0.3]),
    };
    let form = form();
    let payload = build_detective_handoff(&missed, &form);
    assert_eq!(payload.row_id, "doc-42");
    assert_eq!(payload.id_column, "id");
    assert_eq!(payload.vector_column.as_deref(), Some("vector"));
    assert_eq!(payload.query_vector, Some(vec![0.1, 0.2, 0.3]));

    // Falls back to "id" when form has no id_column selected yet and preserves
    // None when no query overlay is active.
    let empty_form = ObservatoryForm::default();
    let mut normal = missed;
    normal.category = ScatterPointCategory::Normal;
    normal.query_vector = None;
    let fallback = build_detective_handoff(&normal, &empty_form);
    assert_eq!(fallback.row_id, "doc-42");
    assert_eq!(fallback.id_column, "id");
    assert_eq!(fallback.vector_column, None);
    assert_eq!(fallback.query_vector, None);
}
