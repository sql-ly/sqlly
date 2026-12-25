use crate::model::{BackendKind, Capabilities, Capability, CapabilityKind, CapabilityState};

const CLOUD_READ_ONLY: &str = "cloud and managed LanceDB connections are read-only in this release";

const WRITE_KINDS: [CapabilityKind; 8] = [
    CapabilityKind::Mutations,
    CapabilityKind::RefManagement,
    CapabilityKind::SchemaEvolution,
    CapabilityKind::MergeInsert,
    CapabilityKind::RenameTable,
    CapabilityKind::IndexMaintenance,
    CapabilityKind::VersionCleanup,
    CapabilityKind::DisposableCopy,
];

fn state(state: CapabilityState, reason: &str) -> Capability {
    Capability::with_state(state, Some(reason.to_owned()))
}

fn read_only(mut capabilities: Capabilities) -> Capabilities {
    for kind in WRITE_KINDS {
        capabilities.set(kind, state(CapabilityState::Unsupported, CLOUD_READ_ONLY));
    }
    capabilities
}

/// An `s3://` / `az://` / `gs://` dataset or LanceDB directory: the same
/// SDK read paths as a local directory, through the object store, with
/// every write path off.
pub(crate) fn object_store(backend: BackendKind) -> Capabilities {
    let mut capabilities = read_only(Capabilities::local(backend));
    capabilities.set(
        CapabilityKind::CloudConnections,
        Capability::with_state(CapabilityState::Supported, None),
    );
    capabilities
}

/// A managed LanceDB database. Reads go through the remote table API; the
/// server owns compaction, index refresh and version cleanup.
pub(crate) fn managed() -> Capabilities {
    let mut capabilities = read_only(Capabilities::local(BackendKind::EmbeddedLanceDb));
    capabilities.set(
        CapabilityKind::CloudConnections,
        state(CapabilityState::Supported, super::MANAGED_PREVIEW_REASON),
    );
    for kind in [
        CapabilityKind::IndexMaintenance,
        CapabilityKind::VersionCleanup,
    ] {
        capabilities.set(
            kind,
            state(
                CapabilityState::ServerManaged,
                "LanceDB Cloud and Enterprise compact tables, refresh indices and clean up versions on the server",
            ),
        );
    }
    // These run through SQLLY's local DataFusion / native-dataset paths,
    // which the remote client does not expose for managed tables, or have
    // not been exercised against LanceDB Cloud yet.
    for (kind, reason) in [
        (
            CapabilityKind::SqlSelect,
            "SQL over managed tables has not been verified against LanceDB Cloud (preview)",
        ),
        (
            CapabilityKind::Explain,
            "query plans for managed tables have not been verified against LanceDB Cloud (preview)",
        ),
        (
            CapabilityKind::Media,
            "blob columns on managed tables have not been verified against LanceDB Cloud (preview)",
        ),
        (
            CapabilityKind::VersionRefs,
            "tags and branches on managed tables have not been verified against LanceDB Cloud (preview)",
        ),
    ] {
        capabilities.set(kind, state(CapabilityState::Unknown, reason));
    }
    capabilities
}

/// Human-readable guidance describing how maintenance (compaction, index
/// builds/refreshes, version cleanup) behaves on a connection based on its
/// negotiated capabilities.
pub fn remote_maintenance_guidance(capabilities: &Capabilities, is_managed: bool) -> String {
    if is_managed {
        let index_reason = capabilities
            .get(CapabilityKind::IndexMaintenance)
            .and_then(|c| c.reason.as_deref())
            .unwrap_or(
                "LanceDB Cloud and Enterprise compact tables, refresh indices and clean up versions on the server",
            );
        format!(
            "{index_reason}. Index builds and compaction run asynchronously on the server; refresh status to observe progress."
        )
    } else if capabilities
        .get(CapabilityKind::CloudConnections)
        .is_some_and(|c| c.state == CapabilityState::Supported)
    {
        capabilities
            .get(CapabilityKind::IndexMaintenance)
            .and_then(|c| c.reason.as_deref())
            .unwrap_or(CLOUD_READ_ONLY)
            .to_owned()
    } else {
        "Maintenance runs locally on writable connections.".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_capabilities_are_read_only_and_never_permission_gated() {
        for capabilities in [
            object_store(BackendKind::RawLance),
            object_store(BackendKind::EmbeddedLanceDb),
            managed(),
        ] {
            for kind in WRITE_KINDS {
                let capability = capabilities.get(kind).unwrap();
                assert!(
                    matches!(
                        capability.state,
                        CapabilityState::Unsupported | CapabilityState::ServerManaged
                    ),
                    "{kind:?}"
                );
                assert!(capability.reason.is_some(), "{kind:?} must explain itself");
            }
            assert_eq!(
                capabilities
                    .get(CapabilityKind::CloudConnections)
                    .unwrap()
                    .state,
                CapabilityState::Supported
            );
            assert!(
                capabilities
                    .require(CapabilityKind::Mutations, "write")
                    .is_err()
            );
        }
    }

    #[test]
    fn managed_maintenance_is_server_managed_and_preview_is_labeled() {
        let capabilities = managed();
        assert_eq!(
            capabilities
                .get(CapabilityKind::IndexMaintenance)
                .unwrap()
                .state,
            CapabilityState::ServerManaged
        );
        assert!(
            capabilities
                .get(CapabilityKind::CloudConnections)
                .unwrap()
                .reason
                .as_deref()
                .unwrap()
                .contains("preview")
        );
        let error = capabilities
            .require(CapabilityKind::SqlSelect, "run SQL")
            .unwrap_err()
            .to_string();
        assert!(error.contains("preview"), "{error}");
    }

    #[test]
    fn managed_reads_are_typed_by_capability_state() {
        use crate::error::LanceError;
        let capabilities = managed();
        // Unverified preview paths are refused as unsupported, with the preview reason.
        for (kind, operation) in [
            (CapabilityKind::SqlSelect, "run SQL"),
            (CapabilityKind::Explain, "explain query plan"),
            (CapabilityKind::VersionRefs, "list tags and branches"),
        ] {
            match capabilities.require_read(kind, operation) {
                Err(LanceError::UnsupportedOperation { reason, .. }) => {
                    assert!(reason.contains("not verified"), "{reason}");
                    assert!(reason.contains("preview"), "{reason}");
                }
                other => panic!("{kind:?}: {other:?}"),
            }
        }
        // Server-owned maintenance is reported as such, not as a missing feature.
        assert!(matches!(
            capabilities.require_read(CapabilityKind::IndexMaintenance, "refresh index"),
            Err(LanceError::ServerManaged { .. })
        ));
        // Plain reads stay available.
        for kind in [
            CapabilityKind::TableDiscovery,
            CapabilityKind::SchemaMetadata,
            CapabilityKind::BoundedScan,
            CapabilityKind::ExactSearch,
            CapabilityKind::IndexMetadata,
            CapabilityKind::VersionMetadata,
        ] {
            capabilities.require_read(kind, "read").unwrap();
        }
        for capabilities in [
            object_store(BackendKind::RawLance),
            object_store(BackendKind::EmbeddedLanceDb),
        ] {
            capabilities
                .require_read(CapabilityKind::SqlSelect, "run SQL")
                .unwrap();
            capabilities
                .require_read(CapabilityKind::Explain, "explain query plan")
                .unwrap();
        }
    }
}
