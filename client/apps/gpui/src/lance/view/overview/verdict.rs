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
}
