//! The Overview's opening sentence and its capability refusals grouped by
//! cause, both pure so their wording is unit-tested.

use std::collections::BTreeMap;

use sqlly_lance::{Capabilities, CapabilityKind, CapabilityState};

use crate::lance::model::LanceAccessChip;
use crate::lance::view_support::VerdictTone;

/// What the Overview says first: what this tab can do, how many
/// capabilities work, and (when writes are refused by the profile) what
/// would unlock them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::lance::view) struct OverviewVerdict {
    pub text: String,
    pub tone: VerdictTone,
    /// Writes are refused only because the profile has not opted in, and
    /// the connection can be made writable (a local path).
    pub offer_settings: bool,
}

pub(in crate::lance::view) fn overview_verdict(
    access: &LanceAccessChip,
    cloud: bool,
    capabilities: &Capabilities,
) -> OverviewVerdict {
    let total = capabilities.iter().count();
    let available = capabilities
        .iter()
        .filter(|(_, capability)| capability.state == CapabilityState::Supported)
        .count();
    let needs_profile = capabilities
        .iter()
        .any(|(_, capability)| capability.state == CapabilityState::PermissionDenied);
    let mut parts = vec![
        match access {
            LanceAccessChip::WritesEnabled => {
                crate::localization::text("lance.overview.verdict_writable")
            }
            LanceAccessChip::ReadOnly => {
                crate::localization::text("lance.overview.verdict_read_only")
            }
            LanceAccessChip::Historical(version) => crate::localization::format(
                "lance.overview.verdict_historical",
                &[("version", &version.to_string())],
            ),
            LanceAccessChip::Checkout(name) => crate::localization::format(
                "lance.overview.verdict_checkout",
                &[("ref_name", name)],
            ),
        },
        crate::localization::text(if cloud {
            "lance.overview.verdict_cloud"
        } else {
            "lance.overview.verdict_local"
        }),
        crate::localization::format(
            "lance.overview.verdict_capabilities",
            &[
                ("available", &crate::localization::count(available)),
                ("total", &crate::localization::count(total)),
            ],
        ),
    ];
    let offer_settings = needs_profile && !cloud && *access == LanceAccessChip::ReadOnly;
    if offer_settings {
        parts.push(crate::localization::text(
            "lance.overview.verdict_writes_need_profile",
        ));
    }
    OverviewVerdict {
        text: parts.join(" · "),
        tone: VerdictTone::Neutral,
        offer_settings,
    }
}

/// Capabilities that do not work here, grouped by why: one row per cause
/// listing the capabilities it covers, instead of a row per capability
/// repeating the same reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::lance::view) struct CapabilityGroup {
    pub state: CapabilityState,
    pub cause: String,
    pub capabilities: Vec<CapabilityKind>,
}

pub(in crate::lance::view) fn capability_groups(
    capabilities: &Capabilities,
    cloud: bool,
) -> Vec<CapabilityGroup> {
    let mut groups: BTreeMap<(u8, String), CapabilityGroup> = BTreeMap::new();
    for (kind, capability) in capabilities.iter() {
        if capability.state == CapabilityState::Supported {
            continue;
        }
        let cause = cause_text(*kind, capability.state, cloud);
        groups
            .entry((state_rank(capability.state), cause.clone()))
            .or_insert_with(|| CapabilityGroup {
                state: capability.state,
                cause,
                capabilities: Vec::new(),
            })
            .capabilities
            .push(*kind);
    }
    groups.into_values().collect()
}

/// Profile refusals first (they are the ones the user can change), then
/// what this connection cannot do, then the rest.
fn state_rank(state: CapabilityState) -> u8 {
    match state {
        CapabilityState::PermissionDenied => 0,
        CapabilityState::Unsupported => 1,
        CapabilityState::ServerManaged => 2,
        CapabilityState::Unknown => 3,
        CapabilityState::Supported => 4,
    }
}

/// The cause in the user's terms, chosen by capability kind and state so
/// it is translated: the engine's own reasons are English fragments
/// ("the adapter is read-only") written for logs, not for this table.
pub(in crate::lance::view) fn cause_text(
    kind: CapabilityKind,
    state: CapabilityState,
    cloud: bool,
) -> String {
    use CapabilityKind as Kind;
    let key = match (state, kind) {
        (CapabilityState::Supported, _) => return String::new(),
        // A managed database whose API key may not list tables.
        (CapabilityState::PermissionDenied, Kind::TableDiscovery) => {
            "lance.overview.cause_listing_denied"
        }
        // A cloud connection can't be made writable, so it is never told to.
        (CapabilityState::PermissionDenied, kind) if cloud && is_write(kind) => {
            "lance.overview.cause_cloud_read_only"
        }
        (CapabilityState::PermissionDenied, _) => "lance.overview.cause_needs_writable",
        (CapabilityState::ServerManaged, _) => "lance.overview.cause_server_managed",
        (CapabilityState::Unknown, _) => "lance.overview.cause_unverified",
        (CapabilityState::Unsupported, Kind::CloudConnections) if !cloud => {
            "lance.overview.cause_local_path"
        }
        (CapabilityState::Unsupported, Kind::ModelInference) => {
            "lance.overview.cause_raw_vectors_only"
        }
        (CapabilityState::Unsupported, kind) if cloud && is_write(kind) => {
            "lance.overview.cause_cloud_read_only"
        }
        (CapabilityState::Unsupported, Kind::RenameTable) => "lance.overview.cause_rename_table",
        (CapabilityState::Unsupported, _) => "lance.overview.cause_unsupported",
    };
    crate::localization::text(key)
}

/// Whether `kind` changes the table (cloud connections refuse all of these).
fn is_write(kind: CapabilityKind) -> bool {
    matches!(
        kind,
        CapabilityKind::Mutations
            | CapabilityKind::RefManagement
            | CapabilityKind::SchemaEvolution
            | CapabilityKind::MergeInsert
            | CapabilityKind::RenameTable
            | CapabilityKind::IndexMaintenance
            | CapabilityKind::VersionCleanup
            | CapabilityKind::DisposableCopy
    )
}

/// Deleted-row ratio above which compaction is recommended.
pub(in crate::lance::view) const DELETED_RATIO_THRESHOLD: f64 = 0.10;
/// Minimum fragment count before small-fragment bloat is flagged.
pub(in crate::lance::view) const MIN_BLOAT_FRAGMENTS: u64 = 20;
/// Average rows per fragment below which many fragments are considered bloated.
pub(in crate::lance::view) const SMALL_FRAGMENT_AVG_ROWS_THRESHOLD: u64 = 1_000;
/// Unindexed tail row count that always flags an index refresh.
pub(in crate::lance::view) const MIN_UNINDEXED_ROWS: u64 = 1_000;
/// Smaller unindexed tail count that still flags a refresh when over 10% of the index.
pub(in crate::lance::view) const UNINDEXED_RATIO_MIN_ROWS: u64 = 100;
/// Unindexed share above which a smaller tail still flags an index refresh.
pub(in crate::lance::view) const UNINDEXED_RATIO_THRESHOLD: f64 = 0.10;

/// Which Maintenance action fixes a flagged Table Overview health finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::lance::view) enum HealthAction {
    CompactTable,
    OptimizeIndex { index_name: String },
}

/// Category of a Table Overview health finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::lance::view) enum HealthIssueKind {
    HighDeletedRatio,
    SmallFragmentBloat,
    LargeUnindexedTail,
}

/// One actionable health recommendation shown on the Table Overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::lance::view) struct HealthFinding {
    pub kind: HealthIssueKind,
    pub message: String,
    pub action: HealthAction,
    pub action_label: String,
}

/// Evaluates fragment, deletion, and index-coverage stats for actionable
/// maintenance recommendations on Table Overview.
pub(in crate::lance::view) fn health_findings(
    overview: &sqlly_lance::TableOverview,
    indexes: Option<&sqlly_lance::IndexList>,
) -> Vec<HealthFinding> {
    let mut findings = Vec::new();

    if let Some(summary) = overview.storage_summary.as_ref()
        && summary.physical_rows > 0
        && summary.deleted_rows > 0
    {
        let ratio = summary.deleted_rows as f64 / summary.physical_rows as f64;
        if ratio > DELETED_RATIO_THRESHOLD {
            let percent = format!("{:.1}", ratio * 100.0);
            findings.push(HealthFinding {
                kind: HealthIssueKind::HighDeletedRatio,
                message: crate::localization::format(
                    "lance.overview.health_deleted_rows",
                    &[
                        ("deleted", &crate::localization::count(summary.deleted_rows)),
                        (
                            "physical",
                            &crate::localization::count(summary.physical_rows),
                        ),
                        ("percent", &percent),
                    ],
                ),
                action: HealthAction::CompactTable,
                action_label: crate::localization::text("lance.overview.health_action_compact"),
            });
        }
    }

    if let Some(fragments) = overview.fragment_count
        && fragments >= MIN_BLOAT_FRAGMENTS
    {
        let total_rows = match overview.rows {
            sqlly_lance::RowCount::Exact(count) => Some(count),
            sqlly_lance::RowCount::Unknown { .. } => overview
                .storage_summary
                .as_ref()
                .map(|summary| summary.physical_rows),
        };
        if let Some(total_rows) = total_rows {
            let avg_rows = total_rows / fragments;
            if avg_rows < SMALL_FRAGMENT_AVG_ROWS_THRESHOLD {
                findings.push(HealthFinding {
                    kind: HealthIssueKind::SmallFragmentBloat,
                    message: crate::localization::format(
                        "lance.overview.health_small_fragments",
                        &[
                            ("fragments", &crate::localization::count(fragments)),
                            ("avg_rows", &crate::localization::count(avg_rows)),
                        ],
                    ),
                    action: HealthAction::CompactTable,
                    action_label: crate::localization::text("lance.overview.health_action_compact"),
                });
            }
        }
    }

    if let Some(index_list) = indexes {
        let worst = index_list
            .indices
            .iter()
            .filter_map(|index| {
                let unindexed = index.unindexed_rows?;
                let indexed = index.indexed_rows.unwrap_or(0);
                let total = indexed.saturating_add(unindexed);
                let high_count = unindexed >= MIN_UNINDEXED_ROWS;
                let high_ratio = total > 0
                    && unindexed >= UNINDEXED_RATIO_MIN_ROWS
                    && (unindexed as f64 / total as f64) > UNINDEXED_RATIO_THRESHOLD;
                (high_count || high_ratio).then_some((index, unindexed))
            })
            .max_by_key(|(_, unindexed)| *unindexed);

        if let Some((index, unindexed)) = worst {
            findings.push(HealthFinding {
                kind: HealthIssueKind::LargeUnindexedTail,
                message: crate::localization::format(
                    "lance.overview.health_unindexed_rows",
                    &[
                        ("index_name", &index.name),
                        ("unindexed_rows", &crate::localization::count(unindexed)),
                    ],
                ),
                action: HealthAction::OptimizeIndex {
                    index_name: index.name.clone(),
                },
                action_label: crate::localization::text(
                    "lance.overview.health_action_refresh_index",
                ),
            });
        }
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities(entries: serde_json::Value) -> Capabilities {
        serde_json::from_value(serde_json::json!({
            "backend": "embedded_lance_db",
            "sdk": {"arrow": "a", "datafusion": "d", "lance": "l", "lancedb": "ldb"},
            "entries": entries,
        }))
        .expect("capabilities fixture")
    }

    fn read_only_local() -> Capabilities {
        capabilities(serde_json::json!({
            "sql_select": {"state": "supported", "reason": null},
            "exact_search": {"state": "supported", "reason": null},
            "mutations": {"state": "permission_denied", "reason": "Open the writable path."},
            "cloud_connections": {"state": "unsupported", "reason": "only local paths"},
            "merge_insert": {"state": "permission_denied", "reason": "Open the writable path."},
            "schema_evolution": {"state": "permission_denied", "reason": "Open the writable path."},
            "rename_table": {"state": "unsupported", "reason": "LanceDB Embedded 0.42.1 rejects rename_table"}
        }))
    }

    #[test]
    fn a_read_only_local_table_says_what_works_and_what_unlocks_writes() {
        let verdict = overview_verdict(&LanceAccessChip::ReadOnly, false, &read_only_local());
        assert!(verdict.text.contains("2 of 7"), "{}", verdict.text);
        assert!(verdict.offer_settings);
        assert_eq!(verdict.tone, VerdictTone::Neutral);
        assert!(!verdict.text.contains("adapter"), "{}", verdict.text);
    }

    #[test]
    fn writable_and_cloud_tables_are_not_offered_the_profile_switch() {
        let all = capabilities(serde_json::json!({
            "sql_select": {"state": "supported", "reason": null}
        }));
        let verdict = overview_verdict(&LanceAccessChip::WritesEnabled, false, &all);
        assert!(verdict.text.contains("1 of 1"), "{}", verdict.text);
        assert!(!verdict.offer_settings);
        let cloud = overview_verdict(&LanceAccessChip::ReadOnly, true, &read_only_local());
        assert!(
            !cloud.offer_settings,
            "a cloud connection cannot be made writable"
        );
    }

    #[test]
    fn a_cloud_refusal_never_points_at_the_select_only_setting() {
        let cloud = cause_text(
            CapabilityKind::Mutations,
            CapabilityState::PermissionDenied,
            true,
        );
        assert_eq!(
            cloud,
            crate::localization::text("lance.overview.cause_cloud_read_only")
        );
        let local = cause_text(
            CapabilityKind::Mutations,
            CapabilityState::PermissionDenied,
            false,
        );
        assert_eq!(
            local,
            crate::localization::text("lance.overview.cause_needs_writable")
        );
    }

    #[test]
    fn an_empty_capability_list_still_reads_as_a_sentence() {
        let none = capabilities(serde_json::json!({}));
        let verdict = overview_verdict(&LanceAccessChip::Historical(7), false, &none);
        assert!(verdict.text.contains("0 of 0"), "{}", verdict.text);
        assert!(verdict.text.contains('7'), "{}", verdict.text);
    }

    #[test]
    fn refusals_group_by_cause_profile_first() {
        let groups = capability_groups(&read_only_local(), false);
        assert_eq!(groups.len(), 3, "{groups:?}");
        // Mutations share the write kinds' cause: one row, not a second
        // "not supported" row repeating it.
        assert_eq!(groups[0].state, CapabilityState::PermissionDenied);
        assert_eq!(groups[0].capabilities.len(), 3, "{groups:?}");
        assert!(groups[0].capabilities.contains(&CapabilityKind::Mutations));
        // The local connection's cloud refusal is phrased for this
        // connection, not as the engine's "only local paths".
        let cloud_group = groups
            .iter()
            .find(|group| group.capabilities == [CapabilityKind::CloudConnections])
            .unwrap();
        assert_ne!(cloud_group.cause, "only local paths");
    }

    #[test]
    fn causes_are_catalog_sentences_never_the_engine_reason() {
        for group in capability_groups(&read_only_local(), false) {
            let first = group.cause.chars().next().unwrap();
            assert!(first.is_uppercase(), "{}", group.cause);
            assert!(!group.cause.contains("rename_table"), "{}", group.cause);
            assert!(!group.cause.contains("adapter"), "{}", group.cause);
        }
        // A cloud connection's writes are off for good, not for the
        // profile (it has no Read-only setting to clear), and listing
        // denied is about the API key.
        assert_ne!(
            cause_text(
                CapabilityKind::MergeInsert,
                CapabilityState::PermissionDenied,
                false
            ),
            cause_text(
                CapabilityKind::MergeInsert,
                CapabilityState::PermissionDenied,
                true
            )
        );
        assert_ne!(
            cause_text(
                CapabilityKind::TableDiscovery,
                CapabilityState::PermissionDenied,
                true
            ),
            cause_text(
                CapabilityKind::MergeInsert,
                CapabilityState::PermissionDenied,
                false
            )
        );
        assert!(
            cause_text(CapabilityKind::SqlSelect, CapabilityState::Supported, false).is_empty()
        );
    }

    #[test]
    fn a_fully_supported_table_has_no_refusal_groups() {
        let all = capabilities(serde_json::json!({
            "sql_select": {"state": "supported", "reason": null}
        }));
        assert!(capability_groups(&all, false).is_empty());
    }

    fn sample_overview(
        rows: u64,
        fragments: Option<u64>,
        physical_rows: u64,
        deleted_rows: u64,
    ) -> sqlly_lance::TableOverview {
        let mut overview = crate::lance::backend::fake::overview_data().overview;
        overview.rows = sqlly_lance::RowCount::Exact(rows);
        overview.fragment_count = fragments;
        overview.storage_summary = Some(sqlly_lance::StorageSummary {
            physical_rows,
            deleted_rows,
            data_file_count: fragments.unwrap_or(1),
            deletion_file_count: u64::from(deleted_rows > 0),
            columns: Vec::new(),
        });
        overview
    }

    fn sample_index(
        name: &str,
        indexed: Option<u64>,
        unindexed: Option<u64>,
    ) -> sqlly_lance::IndexMetadata {
        sqlly_lance::IndexMetadata {
            id: None,
            name: name.into(),
            index_type: "IVF_PQ".into(),
            type_url: None,
            columns: vec!["vector".into()],
            field_ids: None,
            dataset_versions: None,
            index_versions: None,
            created_at: None,
            indexed_rows: indexed,
            unindexed_rows: unindexed,
            size_bytes: None,
            segment_count: None,
            details: None,
        }
    }

    #[test]
    fn healthy_table_produces_no_health_findings() {
        let overview = sample_overview(50_000, Some(5), 52_000, 2_000);
        let indexes = sqlly_lance::IndexList {
            table: "chunks".into(),
            resolved_version: 1,
            indices: vec![sample_index("vec_idx", Some(50_000), Some(50))],
        };
        assert!(health_findings(&overview, Some(&indexes)).is_empty());
    }

    #[test]
    fn high_deleted_ratio_flags_compaction_above_ten_percent() {
        // Exactly 10% does not trigger (> 10% threshold).
        let boundary = sample_overview(9_000, Some(4), 10_000, 1_000);
        assert!(health_findings(&boundary, None).is_empty());

        // Above 10% triggers compaction.
        let bloated = sample_overview(8_500, Some(4), 10_000, 1_500);
        let findings = health_findings(&bloated, None);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, HealthIssueKind::HighDeletedRatio);
        assert_eq!(findings[0].action, HealthAction::CompactTable);
        assert!(
            findings[0].message.contains("15.0%"),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn small_fragment_bloat_requires_many_fragments_and_low_average_rows() {
        // Few fragments with few rows: not bloated.
        let small_table = sample_overview(500, Some(5), 500, 0);
        assert!(health_findings(&small_table, None).is_empty());

        // Many fragments with plenty of rows each: not bloated.
        let large_table = sample_overview(50_000, Some(25), 50_000, 0);
        assert!(health_findings(&large_table, None).is_empty());

        // Many fragments with low average rows: flags compaction.
        let fragmented = sample_overview(4_000, Some(25), 4_000, 0);
        let findings = health_findings(&fragmented, None);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, HealthIssueKind::SmallFragmentBloat);
        assert_eq!(findings[0].action, HealthAction::CompactTable);
    }

    #[test]
    fn large_unindexed_tail_flags_worst_index_for_refresh() {
        let overview = sample_overview(50_000, Some(4), 50_000, 0);
        let indexes = sqlly_lance::IndexList {
            table: "chunks".into(),
            resolved_version: 1,
            indices: vec![
                sample_index("id_idx", Some(48_500), Some(1_500)),
                sample_index("vec_idx", Some(45_000), Some(5_000)),
            ],
        };
        let findings = health_findings(&overview, Some(&indexes));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, HealthIssueKind::LargeUnindexedTail);
        assert_eq!(
            findings[0].action,
            HealthAction::OptimizeIndex {
                index_name: "vec_idx".into(),
            }
        );
        assert!(
            findings[0].message.contains("vec_idx"),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn all_three_health_issues_report_together_in_order() {
        let overview = sample_overview(4_000, Some(25), 5_000, 1_000);
        let indexes = sqlly_lance::IndexList {
            table: "chunks".into(),
            resolved_version: 1,
            indices: vec![sample_index("vec_idx", Some(2_500), Some(1_500))],
        };
        let findings = health_findings(&overview, Some(&indexes));
        let kinds: Vec<HealthIssueKind> = findings.iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            vec![
                HealthIssueKind::HighDeletedRatio,
                HealthIssueKind::SmallFragmentBloat,
                HealthIssueKind::LargeUnindexedTail,
            ]
        );
    }
}
