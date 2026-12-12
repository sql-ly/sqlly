use chrono::{DateTime, TimeZone as _, Utc};
use gpui::AppContext as _;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_services::QueryEvent;

use super::fixture::{self, raw_table};
use super::model::*;
use super::run;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 7, 12, 0, 0).unwrap()
}

fn details() -> TableDetails {
    parse_details(&raw_table(fixture::DETAILS)).expect("details row")
}

fn unhealthy() -> Vec<Extent> {
    parse_extents(&raw_table(fixture::EXTENTS_UNHEALTHY))
}

fn healthy() -> Vec<Extent> {
    parse_extents(&raw_table(fixture::EXTENTS_HEALTHY))
}

fn few() -> Vec<Extent> {
    parse_extents(&raw_table(fixture::EXTENTS_FEW))
}

// ---- commands -------------------------------------------------------------------

#[test]
fn extent_commands_are_show_only_and_capped() {
    assert_eq!(
        details_command("StormEvents"),
        ".show table ['StormEvents'] details"
    );
    assert_eq!(
        extents_command("StormEvents"),
        ".show table ['StormEvents'] extents | top 1000 by MaxCreatedOn desc"
    );
    for table in ["StormEvents", "my table", "x'; .drop table T", "a\\b\nc"] {
        assert!(run::is_read_only(&details_command(table)), "{table}");
        assert!(run::is_read_only(&extents_command(table)), "{table}");
    }
    assert!(!run::is_read_only(".drop table StormEvents"));
}

/// Every name is bracket-quoted, so a table named after a KQL word
/// (`where`, `project`, …) still makes a command that parses.
#[test]
fn extent_table_identifiers_are_always_quoted() {
    assert_eq!(table_ref("Storm_Events1"), "['Storm_Events1']");
    assert_eq!(table_ref("my table"), "['my table']");
    assert_eq!(table_ref("it's"), "['it\\'s']");
    assert_eq!(table_ref("a\\b"), "['a\\\\b']");
    assert_eq!(table_ref("1st"), "['1st']");
    for keyword in ["where", "by", "project", "summarize", "extents", "details"] {
        assert_eq!(table_ref(keyword), format!("['{keyword}']"));
        assert_eq!(
            details_command(keyword),
            format!(".show table ['{keyword}'] details")
        );
        assert!(run::is_read_only(&details_command(keyword)), "{keyword}");
        assert!(run::is_read_only(&extents_command(keyword)), "{keyword}");
    }
    // A line break cannot end the command early.
    assert!(!table_ref("a\nb").contains('\n'));
}

// ---- parsers --------------------------------------------------------------------

#[test]
fn extent_details_parse_realistic_columns() {
    let d = details();
    assert_eq!(d.table_name.as_deref(), Some("StormEvents"));
    assert_eq!(d.total_extents, Some(1342));
    assert!(d.total_rows.is_some_and(|r| r > 0));
    assert!(d.original_bytes.unwrap() > d.compressed_bytes.unwrap());
    assert!(d.hot_bytes.is_some());
    assert_eq!(d.retention_secs, Some(365.0 * 86_400.0));
    assert_eq!(d.hot_span_secs, Some(31.0 * 86_400.0));
    assert!(d.min_created.unwrap() < d.max_created.unwrap());
    assert!(d.compression_ratio().is_some_and(|r| r > 1.0));
    assert!(!d.is_empty_table());
}

#[test]
fn extent_details_tolerate_missing_and_renamed_columns() {
    let d = parse_details(&raw_table(fixture::DETAILS_RENAMED)).unwrap();
    assert_eq!(d.total_extents, Some(1342));
    assert_eq!(d.compressed_bytes, Some(5_000_000_000));
    assert_eq!(d.total_rows, None);
    assert_eq!(d.original_bytes, None);
    assert_eq!(d.retention_secs, None);
    assert_eq!(d.compression_ratio(), None);
    assert!(parse_details(&RawTable::default()).is_none());
}

#[test]
fn extent_details_report_an_empty_table() {
    let raw = RawTable {
        columns: vec![ResultColumn {
            name: "TotalExtents".into(),
            data_type: "long".into(),
            nullable: true,
        }],
        rows: vec![vec![CellValue::I64(0)]],
    };
    assert!(parse_details(&raw).unwrap().is_empty_table());
}

#[test]
fn extent_rows_parse_realistic_columns() {
    let extents = unhealthy();
    assert_eq!(extents.len(), 62);
    let first = &extents[0];
    assert!(first.id.as_deref().is_some_and(|id| id.len() == 36));
    assert!(first.rows.is_some());
    assert!(first.original_bytes.is_some());
    assert!(first.compressed_bytes.is_some());
    assert!(first.min_created.unwrap() <= first.max_created.unwrap());
    assert!(extents.iter().any(|e| e.tags.is_some()));
}

#[test]
fn extent_rows_tolerate_missing_columns() {
    let raw = RawTable {
        columns: vec![ResultColumn {
            name: "extentid".into(),
            data_type: "guid".into(),
            nullable: true,
        }],
        rows: vec![vec![CellValue::String("abc".into())]],
    };
    let extents = parse_extents(&raw);
    assert_eq!(extents[0].id.as_deref(), Some("abc"));
    assert_eq!(extents[0].original_bytes, None);
    assert_eq!(extents[0].max_created, None);
    assert_eq!(size_histogram(&extents).unknown, 1);
    assert_eq!(age_bands(&extents, now()).unknown, 1);
}

#[test]
fn extent_timespans_and_datetimes_parse() {
    assert_eq!(parse_timespan_secs("365.00:00:00"), Some(365.0 * 86_400.0));
    assert_eq!(parse_timespan_secs("01:30:00"), Some(5_400.0));
    assert_eq!(parse_timespan_secs("1.00:00:00.5"), Some(86_400.5));
    assert_eq!(parse_timespan_secs("nonsense"), None);
    // Floats parse `nan` and `inf`; a duration does not.
    for bad in [
        "nan:00:00",
        "inf:00:00",
        "1.nan:00:00",
        "00:00:inf",
        "-inf:00:00",
    ] {
        assert_eq!(parse_timespan_secs(bad), None, "{bad}");
    }
    let never = parse_timespan_secs("10675199.02:48:05.4775807").unwrap();
    assert!(is_unlimited_span(never));
    assert!(!is_unlimited_span(365.0 * 86_400.0));
    assert!(parse_datetime("2026-12-07T11:00:00.1234567Z").is_some());
    assert!(parse_datetime("2026-12-07 11:00:00").is_some());
    assert!(parse_datetime("").is_none());
}

#[test]
fn extent_errors_classify_denied_unsupported_and_failed() {
    assert!(matches!(
        classify_error("Forbidden (403-Forbidden): Principal 'x' is not authorized"),
        FetchError::Denied(_)
    ));
    assert!(matches!(
        classify_error("This command is not supported on this service"),
        FetchError::Unsupported(_)
    ));
    assert!(matches!(
        classify_error("connection reset by peer"),
        FetchError::Failed(_)
    ));
    // A malformed command is a failure to show, not a missing feature.
    assert!(matches!(
        classify_error("Syntax error: Query could not be parsed at 'x-y'"),
        FetchError::Failed(_)
    ));
    // A stray "403" or "principal" is not a permission problem.
    assert!(matches!(
        classify_error("Entity 'Logs403' not found (principal cache refreshed)"),
        FetchError::Failed(_)
    ));
    // The Kusto code decides over words in the prose.
    assert!(matches!(
        classify_error("BadRequest_EntityNotFound: Entity 'Permissions' was not found"),
        FetchError::Failed(_)
    ));
    assert!(matches!(
        classify_error("BadRequest_SyntaxError: Syntax error: this command is not supported"),
        FetchError::Failed(_)
    ));
    assert!(matches!(
        classify_error("Permission denied: Forbidden: Principal 'aaduser=1' is not authorized"),
        FetchError::Denied(_)
    ));
    assert!(matches!(
        classify_error("BadRequest_NotSupported: .show table details is not available here"),
        FetchError::Unsupported(_)
    ));
    assert_eq!(
        kusto_error_code("General_BadRequest: Request is invalid"),
        Some("General_BadRequest")
    );
    assert_eq!(kusto_error_code("connection reset by peer"), None);
}

#[test]
fn extent_errors_pull_out_the_client_request_id() {
    assert_eq!(
        client_request_id(
            "Semantic error. Timestamp=2026-12-07T09:05:00Z; ClientRequestId=SQLLY.Query;8b3c-11; ActivityId=42"
        )
        .as_deref(),
        Some("SQLLY.Query;8b3c-11")
    );
    assert_eq!(
        client_request_id("failed (clientRequestId: \"KD2RunCommand;abc\")").as_deref(),
        Some("KD2RunCommand;abc")
    );
    assert_eq!(client_request_id("no id here"), None);
    assert_eq!(client_request_id("ClientRequestId="), None);
}

#[test]
fn extent_fetch_fold_caps_rows_client_side() {
    let mut fetched = run::Fetched::default();
    let batch = |n: usize| (0..n).map(|i| vec![CellValue::I64(i as i64)]).collect();
    assert!(
        run::fold_event(
            &mut fetched,
            QueryEvent::Rows {
                index: 0,
                rows: batch(EXTENT_CAP - 1),
            },
        )
        .is_none()
    );
    run::fold_event(
        &mut fetched,
        QueryEvent::Rows {
            index: 0,
            rows: batch(5),
        },
    );
    assert_eq!(fetched.table.rows.len(), EXTENT_CAP);
    assert!(fetched.truncated);
    let end = run::fold_event(
        &mut fetched,
        QueryEvent::Error {
            message: "Forbidden".into(),
        },
    );
    assert!(matches!(end, Some(Err(FetchError::Denied(_)))));
}

#[test]
fn extent_coverage_flags_partial_and_capped_lists() {
    assert_eq!(coverage(62, Some(62)), Coverage::Complete);
    assert_eq!(
        coverage(62, Some(1342)),
        Coverage::Partial {
            shown: 62,
            total: 1342
        }
    );
    assert_eq!(
        coverage(EXTENT_CAP, None),
        Coverage::CappedUnknownTotal { shown: EXTENT_CAP }
    );
    assert_eq!(coverage(5, None), Coverage::Complete);
}

// ---- histogram and age bands ----------------------------------------------------

#[test]
fn extent_size_buckets_are_log_spaced() {
    assert_eq!(size_bucket(0), 0);
    assert_eq!(size_bucket(999_999), 0);
    assert_eq!(size_bucket(1_000_000), 1);
    assert_eq!(size_bucket(4_000_000), 2);
    assert_eq!(size_bucket(999_999_999), 5);
    assert_eq!(size_bucket(1_000_000_000), 6);
    assert_eq!(size_bucket(u64::MAX), SIZE_BUCKETS - 1);
    assert_eq!(size_bucket_bounds(0), (None, Some(1_000_000)));
    assert_eq!(
        size_bucket_bounds(SIZE_BUCKETS - 1),
        (Some(4_000_000_000), None)
    );
}

#[test]
fn extent_size_histogram_counts_fixture() {
    let h = size_histogram(&unhealthy());
    assert_eq!(h.total(), 62);
    assert_eq!(h.unknown, 0);
    assert_eq!(h.counts[0] + h.counts[1] + h.counts[2], 45);
    assert_eq!(h.counts[4], 2);
    assert_eq!(h.counts[5] + h.counts[6], 15);
}

#[test]
fn extent_age_bands_count_fixture() {
    let bands = age_bands(&unhealthy(), now());
    let at = |b: AgeBand| bands.counts[b.index()];
    assert_eq!(at(AgeBand::LastHour), 0);
    assert_eq!(at(AgeBand::LastDay), 45);
    assert_eq!(at(AgeBand::LastWeek), 2);
    assert_eq!(at(AgeBand::LastMonth), 10);
    assert_eq!(at(AgeBand::LastQuarter), 2);
    assert_eq!(at(AgeBand::Older), 3);
    assert_eq!(bands.total(), 62);
}

#[test]
fn extent_age_band_edges() {
    let n = now();
    let h = |hours: i64| n - chrono::Duration::hours(hours);
    assert_eq!(
        AgeBand::of(n + chrono::Duration::minutes(5), n),
        AgeBand::LastHour
    );
    assert_eq!(AgeBand::of(h(1), n), AgeBand::LastDay);
    assert_eq!(AgeBand::of(h(24), n), AgeBand::LastWeek);
    assert_eq!(AgeBand::of(h(24 * 7), n), AgeBand::LastMonth);
    assert_eq!(AgeBand::of(h(24 * 30), n), AgeBand::LastQuarter);
    assert_eq!(AgeBand::of(h(24 * 90), n), AgeBand::LastYear);
    assert_eq!(AgeBand::of(h(24 * 365), n), AgeBand::Older);
}

#[test]
fn extent_bar_selection_filters_extents() {
    let extents = unhealthy();
    let n = now();
    let old = extents
        .iter()
        .filter(|e| BarSelection::Age(AgeBand::Older).matches(e, n))
        .count();
    assert_eq!(old, 3);
    let mid = extents
        .iter()
        .filter(|e| BarSelection::Size(4).matches(e, n))
        .count();
    assert_eq!(mid, 2);
}

// ---- rules ----------------------------------------------------------------------

#[test]
fn extent_rule_small_extents() {
    let t = Thresholds::default();
    let f = rule_small_extents(&unhealthy(), &t);
    assert_eq!(f.severity, Severity::Warning);
    match f.evidence {
        Evidence::SmallExtents {
            small,
            judged,
            share_pct,
        } => {
            assert_eq!((small, judged), (45, 62));
            assert!((share_pct - 72.58).abs() < 0.1);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rule_small_extents(&healthy(), &t).severity, Severity::Ok);
}

#[test]
fn extent_rule_creation_burst_respects_threshold() {
    let mut t = Thresholds::default();
    let f = rule_creation_burst(&unhealthy(), &t);
    assert_eq!(f.severity, Severity::Ok);
    assert!(matches!(
        f.evidence,
        Evidence::CreationBurst {
            extents: 45,
            start: Some(_)
        }
    ));
    assert!(t.set_from_text(ThresholdField::BurstExtents, "40"));
    assert_eq!(
        rule_creation_burst(&unhealthy(), &t).severity,
        Severity::Warning
    );
    assert!(t.set_from_text(ThresholdField::BurstWindowMinutes, "1"));
    assert_eq!(rule_creation_burst(&unhealthy(), &t).severity, Severity::Ok);
    assert_eq!(
        rule_creation_burst(&healthy(), &Thresholds::default()).severity,
        Severity::Ok
    );
}

#[test]
fn extent_rule_size_skew() {
    let t = Thresholds::default();
    let f = rule_size_skew(&unhealthy(), &t);
    assert_eq!(f.severity, Severity::Warning);
    match f.evidence {
        Evidence::SizeSkew { p50, p95, ratio } => {
            assert!(p50 < 10_000_000);
            assert!(p95 > 500_000_000);
            assert!(ratio > 20.0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rule_size_skew(&healthy(), &t).severity, Severity::Ok);
}

#[test]
fn extent_rule_compression_outliers() {
    let t = Thresholds::default();
    let f = rule_compression(&unhealthy(), &t);
    match f.evidence {
        Evidence::Compression {
            outliers, judged, ..
        } => assert_eq!((outliers, judged), (2, 62)),
        ref other => panic!("{other:?}"),
    }
    // 2 of 62 is under the 5% share: noted in the evidence, not flagged.
    assert_eq!(f.severity, Severity::Ok);
    let subset: Vec<Extent> = unhealthy().into_iter().skip(40).collect();
    let f = rule_compression(&subset, &t);
    assert_eq!(f.severity, Severity::Warning);
    assert_eq!(rule_compression(&healthy(), &t).severity, Severity::Ok);
}

#[test]
fn extent_rule_retention() {
    let t = Thresholds::default();
    let d = details();
    let f = rule_retention(&unhealthy(), Some(&d), &t, now(), true);
    assert_eq!(f.severity, Severity::Warning);
    assert!(matches!(
        f.evidence,
        Evidence::Retention {
            beyond: 3,
            oldest: Some(_),
            ..
        }
    ));
    assert_eq!(
        rule_retention(&healthy(), Some(&d), &t, now(), true).severity,
        Severity::Ok
    );
    let none = rule_retention(&unhealthy(), None, &t, now(), true);
    assert_eq!(none.severity, Severity::NotReported);
    assert_eq!(none.evidence, Evidence::RetentionNotReported);
    let mut generous = t;
    assert!(generous.set_from_text(ThresholdField::RetentionGraceDays, "60"));
    assert_eq!(
        rule_retention(&unhealthy(), Some(&d), &generous, now(), true).severity,
        Severity::Ok
    );
}

/// The list is the newest extents only, so a partial one cannot hold the
/// old extents the rule looks for: it never passes on what it did not see.
#[test]
fn extent_rule_retention_does_not_pass_a_partial_list() {
    let t = Thresholds::default();
    let recent = healthy();
    // Complete list of recent extents: a real pass.
    let mut d = details();
    assert_eq!(
        rule_retention(&recent, Some(&d), &t, now(), true).severity,
        Severity::Ok
    );
    // Partial list, and the table's own oldest extent is past retention.
    let retention_days = d.retention_secs.unwrap() / 86_400.0;
    let ancient = now() - chrono::Duration::days(retention_days as i64 + 400);
    d.min_created = Some(ancient);
    let f = rule_retention(&recent, Some(&d), &t, now(), false);
    assert_eq!(f.severity, Severity::Warning);
    assert_eq!(
        f.evidence,
        Evidence::RetentionOldest {
            retention_days,
            oldest: ancient,
        }
    );
    // Partial list, oldest extent of the whole table inside the limit.
    d.min_created = Some(now() - chrono::Duration::days(1));
    let f = rule_retention(&recent, Some(&d), &t, now(), false);
    assert_eq!(f.severity, Severity::Ok);
    assert!(matches!(f.evidence, Evidence::Retention { beyond: 0, .. }));
    // Partial list and no oldest creation time: not judged, never OK.
    d.min_created = None;
    let f = rule_retention(&recent, Some(&d), &t, now(), false);
    assert_eq!(f.severity, Severity::PartialList);
    assert_eq!(
        f.evidence,
        Evidence::RetentionPartial {
            shown: recent.len()
        }
    );
    // `run_rules` carries the flag through.
    let all = run_rules(&recent, Some(&d), &t, now(), false);
    assert_eq!(all.last().unwrap().severity, Severity::PartialList);
    assert!(is_complete(62, Some(62), false));
    assert!(!is_complete(62, Some(62), true), "rows were dropped");
    assert!(!is_complete(1000, Some(120_000), false));
}

/// A retention the policy could not express as a finite span is "not
/// reported", never a NaN comparison that reads as a pass.
#[test]
fn extent_rule_retention_ignores_a_non_finite_retention() {
    let t = Thresholds::default();
    let mut d = details();
    d.retention_secs = Some(f64::NAN);
    let f = rule_retention(&unhealthy(), Some(&d), &t, now(), true);
    assert_eq!(f.severity, Severity::NotReported);
}

/// Table and extent "compressed" sizes use one definition (data plus
/// index), so the summary ratio and the per-extent ratios agree.
#[test]
fn extent_compressed_size_uses_one_definition() {
    let raw = RawTable {
        columns: ["OriginalSize", "ExtentSize", "CompressedSize"]
            .iter()
            .map(|name| ResultColumn {
                name: name.to_string(),
                data_type: "real".into(),
                nullable: true,
            })
            .collect(),
        rows: vec![vec![
            CellValue::I64(800),
            CellValue::I64(100),
            CellValue::I64(80),
        ]],
    };
    let extents = parse_extents(&raw);
    assert_eq!(extents[0].compressed_bytes, Some(100));
    assert_eq!(extents[0].compression_ratio(), Some(8.0));
    let table = RawTable {
        columns: ["TotalOriginalSize", "TotalExtentSize"]
            .iter()
            .map(|name| ResultColumn {
                name: name.to_string(),
                data_type: "real".into(),
                nullable: true,
            })
            .collect(),
        rows: vec![vec![CellValue::I64(800), CellValue::I64(100)]],
    };
    assert_eq!(
        parse_details(&table).unwrap().compression_ratio(),
        Some(8.0)
    );
}

#[test]
fn extent_rules_say_not_enough_extents_on_low_data() {
    let t = Thresholds::default();
    let d = details();
    let findings = run_rules(&few(), Some(&d), &t, now(), true);
    assert_eq!(findings.len(), RuleId::ALL.len());
    for f in &findings {
        assert_eq!(f.severity, Severity::NotEnoughData, "{:?}", f.rule);
        assert!(matches!(f.evidence, Evidence::NotEnough { have: 4, .. }));
    }
    assert!(matches!(
        rule_size_skew(&unhealthy()[..15], &t).evidence,
        Evidence::NotEnough {
            have: 15,
            need: MIN_EXTENTS_FOR_SKEW
        }
    ));
    let empty = run_rules(&[], None, &t, now(), true);
    assert!(
        empty
            .iter()
            .all(|f| matches!(f.severity, Severity::NotEnoughData | Severity::NotReported))
    );
}

#[test]
fn extent_rules_link_documentation() {
    for rule in RuleId::ALL {
        assert!(rule.doc_url().starts_with("https://learn.microsoft.com/"));
        assert!(!rule.doc_id().is_empty());
    }
}

#[test]
fn extent_thresholds_reject_bad_text_and_clamp() {
    let mut t = Thresholds::default();
    assert!(!t.set_from_text(ThresholdField::SmallExtentMb, "abc"));
    assert!(!t.set_from_text(ThresholdField::SmallExtentMb, "-3"));
    assert!(!t.set_from_text(ThresholdField::SmallExtentMb, "0"));
    assert_eq!(t, Thresholds::default());
    assert!(t.set_from_text(ThresholdField::SmallSharePct, "250"));
    assert_eq!(t.small_share_pct, 100.0);
    assert!(t.set_from_text(ThresholdField::SkewRatio, "0,5"));
    assert_eq!(t.skew_ratio, 1.0);
    assert!(t.set_from_text(ThresholdField::SmallExtentMb, " 64 "));
    assert_eq!(t.get(ThresholdField::SmallExtentMb), 64.0);
}

#[test]
fn extent_percentile_is_nearest_rank() {
    let v = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    assert_eq!(percentile(&v, 50.0), Some(5));
    assert_eq!(percentile(&v, 95.0), Some(10));
    assert_eq!(percentile(&[], 50.0), None);
}

// ---- snapshots ------------------------------------------------------------------

fn key() -> SnapshotKey {
    SnapshotKey {
        connection_id: "c1".into(),
        database: "Telemetry".into(),
        table: "StormEvents".into(),
    }
}

#[test]
fn extent_snapshot_holds_metadata_only() {
    let d = details();
    let extents = unhealthy();
    let snap = build_snapshot(
        &key(),
        "s1".into(),
        1,
        Some(&d),
        Some(&extents),
        &Thresholds::default(),
    );
    assert_eq!(snap.total_extents, Some(1342));
    assert_eq!(snap.sampled_extents, Some(62));
    assert!(snap.small_share_pct.is_some());
    let json = serde_json::to_string(&snap).unwrap();
    for leaked in [
        "AuthorizedPrincipals",
        "redacted",
        "drop-by",
        "ObjectId",
        "5e1a",
    ] {
        assert!(!json.contains(leaked), "{leaked} leaked into {json}");
    }
    let back: Snapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(back, snap);
}

#[test]
fn extent_snapshot_compare_reports_changes_and_unknowns() {
    let d = details();
    let before = build_snapshot(
        &key(),
        "a".into(),
        1,
        Some(&d),
        None,
        &Thresholds::default(),
    );
    let mut grown = d.clone();
    grown.total_extents = Some(1400);
    grown.hot_bytes = None;
    let extents = healthy();
    let after = build_snapshot(
        &key(),
        "b".into(),
        2,
        Some(&grown),
        Some(&extents),
        &Thresholds::default(),
    );
    let deltas = compare(&before, &after);
    let get = |m: Metric| deltas.iter().find(|d| d.metric == m).copied().unwrap();
    assert_eq!(get(Metric::TotalExtents).change(), Some(58.0));
    assert_eq!(get(Metric::HotSize).after, None);
    assert_eq!(get(Metric::HotSize).change(), None);
    assert_eq!(get(Metric::SmallShare).before, None);
    assert_eq!(get(Metric::SmallShare).after, Some(0.0));
    assert_eq!(get(Metric::CompressionRatio).change(), Some(0.0));
}

#[test]
fn extent_snapshot_compare_shows_sample_and_threshold() {
    let d = details();
    let few_extents = few();
    let many = unhealthy();
    let loose = Thresholds {
        small_extent_mb: 128.0,
        ..Thresholds::default()
    };
    let before = build_snapshot(
        &key(),
        "a".into(),
        1,
        Some(&d),
        Some(&few_extents),
        &Thresholds::default(),
    );
    let after = build_snapshot(&key(), "b".into(), 2, Some(&d), Some(&many), &loose);
    let deltas = compare(&before, &after);
    let get = |m: Metric| deltas.iter().find(|d| d.metric == m).copied().unwrap();
    assert_eq!(get(Metric::SampledExtents).after, Some(many.len() as f64));
    assert_eq!(get(Metric::SmallThreshold).before, Some(64_000_000.0));
    assert_eq!(get(Metric::SmallThreshold).after, Some(128_000_000.0));
    assert!(sample_differs(&before, &after));
    let same = build_snapshot(&key(), "c".into(), 3, Some(&d), Some(&many), &loose);
    assert!(!sample_differs(&after, &same));
    // Details-only snapshots have no sample to differ.
    let bare = build_snapshot(&key(), "d".into(), 4, Some(&d), None, &loose);
    assert_eq!(bare.small_extent_mb, None);
    assert!(!sample_differs(&bare, &after));
}

#[test]
fn extent_snapshots_saved_before_the_threshold_still_load() {
    let snap = build_snapshot(
        &key(),
        "a".into(),
        1,
        Some(&details()),
        Some(&unhealthy()),
        &Thresholds::default(),
    );
    let mut json: serde_json::Value = serde_json::to_value(&snap).unwrap();
    json.as_object_mut().unwrap().remove("small_extent_mb");
    let back: Snapshot = serde_json::from_value(json).unwrap();
    assert_eq!(back.small_extent_mb, None);
    assert_eq!(back.sampled_extents, snap.sampled_extents);
}

#[test]
fn extent_snapshots_are_capped_per_table_and_listed_newest_first() {
    let mut all = Vec::new();
    for i in 0..(MAX_SNAPSHOTS_PER_TABLE + 5) {
        push_snapshot(
            &mut all,
            build_snapshot(
                &key(),
                format!("s{i}"),
                i as i64,
                None,
                None,
                &Thresholds::default(),
            ),
        );
    }
    let other = SnapshotKey {
        table: "Other".into(),
        ..key()
    };
    push_snapshot(
        &mut all,
        build_snapshot(&other, "o".into(), 0, None, None, &Thresholds::default()),
    );
    let mine = snapshots_for(&all, &key());
    assert_eq!(mine.len(), MAX_SNAPSHOTS_PER_TABLE);
    assert_eq!(mine[0].id, format!("s{}", MAX_SNAPSHOTS_PER_TABLE + 4));
    assert!(mine.iter().all(|s| s.id != "s0"));
    assert_eq!(snapshots_for(&all, &other).len(), 1);
}

#[test]
fn extent_snapshot_store_round_trips_on_disk() {
    let dir = std::env::temp_dir().join(format!("sqlly-extent-xray-{}", uuid::Uuid::new_v4()));
    let store = super::store::SnapshotStore::new(dir.join("snapshots.json"));
    assert!(store.load().unwrap().is_empty());
    let snap = build_snapshot(
        &key(),
        "x".into(),
        5,
        Some(&details()),
        None,
        &Thresholds::default(),
    );
    let all = store.save(snap.clone()).unwrap();
    assert_eq!(all, vec![snap.clone()]);
    assert_eq!(store.load().unwrap(), vec![snap]);
    std::fs::write(dir.join("snapshots.json"), b"{not json").unwrap();
    assert!(store.load().is_err());
    let extra = build_snapshot(&key(), "y".into(), 6, None, None, &Thresholds::default());
    assert!(
        store.save(extra).is_err(),
        "a corrupt store is never overwritten"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A save rewrites the whole file: entries this build cannot read (a newer
/// format) survive it untouched, and a tab loads only its own table.
#[test]
fn extent_snapshot_store_keeps_newer_entries_and_loads_per_table() {
    let dir = std::env::temp_dir().join(format!("sqlly-extent-xray-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("snapshots.json");
    let newer = serde_json::json!({
        "version": SNAPSHOT_VERSION + 1,
        "id": "future",
        "saved_at_ms": 1,
        "connection_id": key().connection_id,
        "database": key().database,
        "table": key().table,
        "a_field_from_the_future": [1, 2, 3],
    });
    std::fs::write(&path, serde_json::to_vec(&vec![newer.clone()]).unwrap()).unwrap();
    let store = super::store::SnapshotStore::new(path.clone());
    assert!(
        store.load().unwrap().is_empty(),
        "newer format is not shown"
    );
    let other = SnapshotKey {
        table: "Other".into(),
        ..key()
    };
    let t = Thresholds::default();
    store
        .save(build_snapshot(&other, "o".into(), 2, None, None, &t))
        .unwrap();
    let mine = store
        .save(build_snapshot(&key(), "m".into(), 3, None, None, &t))
        .unwrap();
    assert_eq!(
        mine.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["m"]
    );
    assert_eq!(store.load_for(&other).unwrap().len(), 1);
    assert_eq!(store.load().unwrap().len(), 2);
    let on_disk: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(on_disk.contains(&newer), "the newer entry is kept verbatim");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn extent_snapshots_are_capped_overall() {
    let mut all = Vec::new();
    let t = Thresholds::default();
    for i in 0..(MAX_SNAPSHOTS_TOTAL + 3) {
        let table = SnapshotKey {
            table: format!("T{i}"),
            ..key()
        };
        push_snapshot(
            &mut all,
            build_snapshot(&table, format!("s{i}"), i as i64, None, None, &t),
        );
    }
    assert_eq!(all.len(), MAX_SNAPSHOTS_TOTAL);
    assert!(all.iter().all(|s| s.id != "s0"), "the oldest dropped first");
    assert!(
        all.iter()
            .any(|s| s.id == format!("s{}", MAX_SNAPSHOTS_TOTAL + 2))
    );
}

// ---- cancellation ---------------------------------------------------------------

fn test_profile() -> sqlly_core::ConnectionProfile {
    sqlly_core::ConnectionProfile::sql_login(
        "xray",
        "https://help.kusto.windows.net",
        "reader",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "unused".into(),
        },
    )
}

/// A command that never finishes; records what was cancelled.
struct HangingExecutor {
    canceled: std::sync::Mutex<Vec<String>>,
    /// Keeps the event channel open so the fetch stays in flight.
    keep: std::sync::Mutex<Option<tokio::sync::mpsc::Sender<QueryEvent>>>,
}

#[async_trait::async_trait]
impl sqlly_services::QueryExecutor for HangingExecutor {
    async fn execute(
        &self,
        _profile: &sqlly_core::ConnectionProfile,
        _sql: &str,
        _row_buffer: usize,
    ) -> sqlly_core::StudioResult<sqlly_services::QueryHandle> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        *self.keep.lock().unwrap() = Some(tx);
        Ok(sqlly_services::QueryHandle {
            task_id: "xray-task".into(),
            events: rx,
        })
    }

    async fn cancel(&self, task_id: &str) -> sqlly_core::StudioResult<()> {
        self.canceled.lock().unwrap().push(task_id.to_string());
        Ok(())
    }
}

/// Closing the tab or re-requesting drops the request's cancel guard: the
/// fetch then cancels the command on the cluster by its task id instead of
/// leaving it running.
#[tokio::test]
async fn extent_fetch_cancels_the_running_command() {
    let executor = std::sync::Arc::new(HangingExecutor {
        canceled: Default::default(),
        keep: Default::default(),
    });
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(run::fetch(
        executor.clone(),
        test_profile(),
        details_command("T"),
        cancel.clone(),
    ));
    // Let the fetch reach the event loop, then cancel as a dropped guard does.
    for _ in 0..50 {
        if executor.keep.lock().unwrap().is_some() {
            break;
        }
        tokio::task::yield_now().await;
    }
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("a cancelled fetch ends")
        .unwrap();
    assert!(matches!(result, Err(FetchError::Failed(_))));
    assert_eq!(*executor.canceled.lock().unwrap(), ["xray-task"]);
}

/// A fetch cancelled before the command was sent sends nothing.
#[tokio::test]
async fn extent_fetch_cancelled_before_sending_sends_nothing() {
    let executor = std::sync::Arc::new(HangingExecutor {
        canceled: Default::default(),
        keep: Default::default(),
    });
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let result = run::fetch(
        executor.clone(),
        test_profile(),
        details_command("T"),
        cancel,
    )
    .await;
    assert!(result.is_err());
    assert!(executor.keep.lock().unwrap().is_none(), "never executed");
    assert!(executor.canceled.lock().unwrap().is_empty());
}

// ---- the view -------------------------------------------------------------------

/// An executor the view tests never reach: they drive `apply` directly.
struct NoExecutor;

#[async_trait::async_trait]
impl sqlly_services::QueryExecutor for NoExecutor {
    async fn execute(
        &self,
        _profile: &sqlly_core::ConnectionProfile,
        _sql: &str,
        _row_buffer: usize,
    ) -> sqlly_core::StudioResult<sqlly_services::QueryHandle> {
        unreachable!("view tests send nothing")
    }

    async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
        Ok(())
    }
}

/// A view with no connection (so nothing is sent) over a temp store.
fn test_view(
    cx: &mut gpui::TestAppContext,
) -> (gpui::Entity<super::ExtentXrayView>, std::path::PathBuf) {
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
    let dir = std::env::temp_dir().join(format!("sqlly-extent-xray-{}", uuid::Uuid::new_v4()));
    let store = super::store::SnapshotStore::new(dir.join("snapshots.json"));
    let view = cx.new(|cx| {
        super::ExtentXrayView::with_store(
            std::sync::Arc::new(NoExecutor),
            None,
            "Telemetry".into(),
            "StormEvents".into(),
            store,
            cx,
        )
    });
    cx.run_until_parked();
    (view, dir)
}

fn fetched(text: &str) -> run::Fetched {
    run::Fetched {
        table: raw_table(text),
        truncated: false,
    }
}

/// An answer to a request that was since replaced is dropped; only the
/// current generation's answer lands.
#[gpui::test]
fn extent_view_drops_a_stale_answer(cx: &mut gpui::TestAppContext) {
    use super::{Load, Request};
    let (view, _dir) = test_view(cx);
    view.update(cx, |v, cx| {
        v.details = Load::Loading;
        v.generation[Request::Details as usize] = 5;
        v.apply(Request::Details, 4, Ok(fetched(fixture::DETAILS)), cx);
        assert_eq!(v.details, Load::Loading, "the older answer is ignored");
        v.apply(
            Request::Details,
            4,
            Err(FetchError::Failed("late".into())),
            cx,
        );
        assert_eq!(v.details, Load::Loading, "so is an older failure");
        v.apply(Request::Details, 5, Ok(fetched(fixture::DETAILS)), cx);
        assert!(v.details_ready().is_some());
    });
}

/// A request already on its way is not sent again: a held Shift+F5 (key
/// repeat) is one command, not one per repeat.
#[gpui::test]
fn extent_view_ignores_a_request_while_loading(cx: &mut gpui::TestAppContext) {
    use super::{Load, Request};
    let (view, _dir) = test_view(cx);
    view.update(cx, |v, cx| {
        for request in [Request::Details, Request::Extents] {
            let slot = request as usize;
            match request {
                Request::Details => v.details = Load::Loading,
                Request::Extents => v.extents = Load::Loading,
            }
            let before = v.generation[slot];
            for _ in 0..20 {
                v.request(request, cx);
            }
            assert_eq!(v.generation[slot], before, "{request:?}");
            assert!(v.is_loading(request));
        }
        // Once it settled, the next request goes out (here: no connection).
        v.extents = Load::Idle;
        v.request(Request::Extents, cx);
        assert_eq!(v.extents, Load::NotConnected);
    });
}

/// The view judges retention on what it knows: a 62-extent list of a table
/// that reports thousands is partial, so the check is not a pass.
#[gpui::test]
fn extent_view_does_not_pass_retention_on_a_partial_list(cx: &mut gpui::TestAppContext) {
    use super::{Load, Request};
    let (view, _dir) = test_view(cx);
    view.update(cx, |v, cx| {
        let mut d = details();
        d.total_extents = Some(120_000);
        d.min_created = None;
        v.details = Load::Ready(d);
        v.extents = Load::Loading;
        let generation = v.generation[Request::Extents as usize];
        v.apply(
            Request::Extents,
            generation,
            Ok(fetched(fixture::EXTENTS_HEALTHY)),
            cx,
        );
        v.ensure_derived();
        let derived = v.derived.as_ref().unwrap();
        assert!(matches!(derived.coverage, Coverage::Partial { .. }));
        let retention = derived.findings.last().unwrap();
        assert_eq!(retention.rule, RuleId::BeyondRetention);
        assert_eq!(retention.severity, Severity::PartialList);
        // The derived data is built once, not per frame.
        assert!(!v.derived_stale);
        // A bar selection keeps its own grid, so clearing it returns to the
        // grid the user sorted and sized.
        let all = v.ensure_grid(cx).unwrap();
        v.select_bar(BarSelection::Age(AgeBand::LastDay), cx);
        let filtered = v.ensure_grid(cx).unwrap();
        assert_ne!(all.entity_id(), filtered.entity_id());
        v.set_selection(None, cx);
        assert_eq!(v.ensure_grid(cx).unwrap().entity_id(), all.entity_id());
    });
}

/// Saving runs off the UI thread and comes back with this table's snapshots.
#[gpui::test]
fn extent_view_saves_a_snapshot_in_the_background(cx: &mut gpui::TestAppContext) {
    use super::Load;
    let (view, dir) = test_view(cx);
    view.update(cx, |v, cx| {
        v.details = Load::Ready(details());
        v.save_snapshot(cx);
        assert!(v.snapshots.is_empty(), "nothing is written on this thread");
    });
    cx.run_until_parked();
    view.update(cx, |v, _| {
        assert_eq!(v.snapshots.len(), 1);
        assert!(v.note.as_ref().is_some_and(|(is_error, _)| !is_error));
        v.ensure_derived();
        assert_eq!(v.derived.as_ref().unwrap().saved_menu.len(), 1);
    });
    let _ = std::fs::remove_dir_all(dir);
}

// ---- formatting -----------------------------------------------------------------

#[test]
fn extent_number_formatting() {
    assert_eq!(super::group_digits(0), "0");
    assert_eq!(super::group_digits(1_234_567), "1,234,567");
    assert_eq!(super::short_bytes(4_000_000), "4 MB");
    assert_eq!(super::short_bytes(1_500_000_000), "1.5 GB");
    assert_eq!(super::short_bytes(512), "512 B");
    assert_eq!(super::trim_number(31.0), "31");
    assert_eq!(super::trim_number(7.25), "7.3");
}

/// Unchanged figures say so in words instead of a column of "0", "0 B" and
/// "0×"; real changes are signed, and a ratio moves by a plain amount.
#[test]
fn extent_compare_change_cells_name_no_change() {
    let delta = |metric, before, after| MetricDelta {
        metric,
        before,
        after,
    };
    let no_change = crate::localization::text("extent_xray.compare.no_change_value");
    for d in [
        delta(Metric::TotalExtents, Some(62.0), Some(62.0)),
        delta(Metric::OriginalSize, Some(4.0e6), Some(4.0e6)),
        delta(Metric::CompressionRatio, Some(7.0), Some(7.0)),
        // Equal once written: 7.21× and 7.24× both read "7.2×".
        delta(Metric::CompressionRatio, Some(7.21), Some(7.24)),
    ] {
        let (text, muted) = super::metric_change(&d);
        assert_eq!(text, no_change, "{d:?}");
        assert!(muted);
        assert!(!text.contains('0'), "no bare zero: {text}");
    }
    assert_eq!(
        super::metric_change(&delta(Metric::TotalExtents, Some(62.0), Some(70.0))),
        ("+8".to_string(), false)
    );
    assert_eq!(
        super::metric_change(&delta(Metric::OriginalSize, Some(5.0e6), Some(4.0e6))),
        ("\u{2212}1 MB".to_string(), false)
    );
    assert_eq!(
        super::metric_change(&delta(Metric::CompressionRatio, Some(7.0), Some(7.5))),
        ("+0.5".to_string(), false),
        "a ratio change is not \"0.5×\""
    );
    assert_eq!(
        super::metric_change(&delta(Metric::CompressionRatio, Some(7.24), Some(7.26))),
        ("+0.1".to_string(), false),
        "7.2× → 7.3× moves by what the cells show, never \"+0\""
    );
    assert_eq!(
        super::metric_change(&delta(Metric::HotSize, None, Some(1.0))),
        ("\u{2014}".to_string(), true),
        "not reported on one side"
    );
}

/// Debug demo data used the active profile's name and host, so the header
/// read "Help cluster · help.kusto.windows.net · Telemetry.StormEvents" as if
/// the fixture came from that cluster; it names the demo stand-in instead.
#[test]
fn demo_xray_header_uses_the_demo_host_not_the_profiles() {
    use super::fixture::{DEMO_CLUSTER, DEMO_DATABASE, DEMO_TABLE};
    let (name, host) = super::header_identity(
        Some("Help cluster"),
        Some("help.kusto.windows.net".to_string()),
        Some(DEMO_CLUSTER),
    );
    let label = super::target_label(name, host.as_deref(), DEMO_DATABASE, DEMO_TABLE);
    assert_eq!(label, "demo-cluster.example · DemoDatabase.DemoStormEvents");
    assert!(!label.contains("Help cluster") && !label.contains("help.kusto"));
    // Real data keeps the connection's name and host.
    let (name, host) = super::header_identity(
        Some("Help cluster"),
        Some("help.kusto.windows.net".to_string()),
        None,
    );
    assert_eq!(name, Some("Help cluster"));
    assert_eq!(host.as_deref(), Some("help.kusto.windows.net"));
}

/// The X-ray header names the cluster (it named only database.table), and
/// a connection named after its host does not repeat it.
#[test]
fn extent_header_names_the_cluster() {
    assert_eq!(
        super::target_label(
            Some("Samples"),
            Some("help.kusto.windows.net"),
            "Telemetry",
            "StormEvents"
        ),
        "Samples · help.kusto.windows.net · Telemetry.StormEvents"
    );
    assert_eq!(
        super::target_label(
            None,
            Some("help.kusto.windows.net"),
            "Telemetry",
            "StormEvents"
        ),
        "help.kusto.windows.net · Telemetry.StormEvents"
    );
    assert_eq!(
        super::target_label(
            Some("help.kusto.windows.net"),
            Some("help.kusto.windows.net"),
            "Samples",
            "StormEvents"
        ),
        "help.kusto.windows.net · Samples.StormEvents"
    );
    assert_eq!(
        super::target_label(None, None, "Telemetry", "StormEvents"),
        "Telemetry.StormEvents"
    );
    assert_eq!(
        sqlly_intel::kql::feedback::cluster_host("https://help.kusto.windows.net"),
        "help.kusto.windows.net",
        "a profile's server URI becomes the host"
    );
}

#[test]
fn extent_compare_reads_off_not_no_snapshot_once_one_is_saved() {
    let t = Thresholds::default();
    let mut all = Vec::new();
    assert_eq!(compare_choice(&all, &key(), None), CompareChoice::NoneSaved);
    push_snapshot(
        &mut all,
        build_snapshot(&key(), "a".into(), 1, Some(&details()), None, &t),
    );
    // Saved but not picked: the button must not claim there is no snapshot.
    assert_eq!(compare_choice(&all, &key(), None), CompareChoice::Off);
    match compare_choice(&all, &key(), Some("a")) {
        CompareChoice::Snapshot(s) => assert_eq!(s.id, "a"),
        other => panic!("expected the saved snapshot, got {other:?}"),
    }
    // A stale or foreign id falls back to Off.
    assert_eq!(
        compare_choice(&all, &key(), Some("gone")),
        CompareChoice::Off
    );
    let other = SnapshotKey {
        table: "Other".into(),
        ..key()
    };
    assert_eq!(
        compare_choice(&all, &other, Some("a")),
        CompareChoice::NoneSaved
    );
}
