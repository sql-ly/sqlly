//! A read-only `DatasetResolver` backed by `LanceAdapter`. The backend's
//! resolver trait is synchronous and the adapter is async, so the lookups run
//! first (`probe_datasets`, on the tokio runtime) and the resolver answers
//! `open_project` from those results. Nothing here opens a dataset for
//! writing, and a pinned version that is gone is reported missing with the
//! head shown for context only.

use std::collections::BTreeMap;

use sqlly_core::ConnectionProfile;
use sqlly_lance::{CancellationToken, LanceAdapter, LanceError, RefSelector, schema_fingerprint};
use sqlly_retrieval::{
    ConnectionId, DatasetAvailability, DatasetResolver, DatasetSelector, ProjectDataset,
    ProjectManifest,
};

use super::model::{BoundTarget, ProbeReason, pin_availability};
use crate::lance::management_backend::{ManagementError, open_read_adapter};

/// Answers keyed by (connection value, table, dataset ID).
#[derive(Debug, Clone, Default)]
pub(crate) struct ProbedResolver {
    answers: BTreeMap<(String, String, String), DatasetAvailability>,
}

impl ProbedResolver {
    pub fn insert(
        &mut self,
        connection: &str,
        table: &str,
        dataset: &ProjectDataset,
        availability: DatasetAvailability,
    ) {
        self.answers.insert(
            (
                connection.to_owned(),
                table.to_owned(),
                dataset.dataset_id.to_string(),
            ),
            availability,
        );
    }
}

impl DatasetResolver for ProbedResolver {
    fn resolve(
        &self,
        connection_id: &ConnectionId,
        table: &str,
        dataset: &ProjectDataset,
    ) -> DatasetAvailability {
        self.answers
            .get(&(
                connection_id.to_string(),
                table.to_owned(),
                dataset.dataset_id.to_string(),
            ))
            .cloned()
            .unwrap_or_else(|| DatasetAvailability::Unknown {
                reason: ProbeReason::NotChecked.encode(),
            })
    }
}

/// Looks every bound dataset up read-only. `lookup` maps a local connection
/// ID to its saved profile.
pub(crate) async fn probe_datasets(
    manifest: &ProjectManifest,
    targets: &[BoundTarget],
    lookup: impl Fn(&str) -> Option<ConnectionProfile>,
    cancellation: &CancellationToken,
) -> Result<ProbedResolver, LanceError> {
    let mut resolver = ProbedResolver::default();
    for target in targets {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled);
        }
        let Some(dataset) = manifest.datasets.get(&target.alias) else {
            continue;
        };
        let availability = match lookup(&target.connection) {
            None => DatasetAvailability::ConnectionUnavailable {
                reason: ProbeReason::NoSavedConnection {
                    connection: target.connection.clone(),
                }
                .encode(),
            },
            Some(profile) => probe_one(&profile, &target.table, dataset, cancellation).await?,
        };
        resolver.insert(&target.connection, &target.table, dataset, availability);
    }
    Ok(resolver)
}

async fn probe_one(
    profile: &ConnectionProfile,
    table: &str,
    dataset: &ProjectDataset,
    cancellation: &CancellationToken,
) -> Result<DatasetAvailability, LanceError> {
    if !profile.database_type.is_lance() {
        return Ok(DatasetAvailability::ConnectionUnavailable {
            reason: ProbeReason::NotLance {
                name: profile.name.clone(),
            }
            .encode(),
        });
    }
    let adapter = match open_read_adapter(profile, cancellation).await {
        Ok(adapter) => adapter,
        Err(ManagementError::Cancelled) => return Err(LanceError::Cancelled),
        Err(error) => {
            return Ok(DatasetAvailability::ConnectionUnavailable {
                reason: crate::lance::management::management_error_message(&error),
            });
        }
    };
    let availability = match &dataset.branch {
        Some(branch) => probe_branch(&adapter, table, branch, &dataset.pin, cancellation).await?,
        None => probe_main(&adapter, table, &dataset.pin, cancellation).await?,
    };
    // Only a pin that resolved gets a fingerprint: it is read from that exact
    // version (through a read-only branch checkout for branch pins).
    let DatasetAvailability::Available { version, .. } = availability else {
        return Ok(availability);
    };
    let fingerprint = match &dataset.branch {
        Some(branch) => {
            let selector = RefSelector::BranchVersion {
                branch: branch.clone(),
                version,
            };
            match adapter.checkout_ref(table, selector, cancellation).await {
                Ok(checkout) => checkout
                    .adapter
                    .schema(table, None, cancellation)
                    .await
                    .ok()
                    .map(|schema| schema_fingerprint(&schema.arrow_schema)),
                Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                Err(_) => None,
            }
        }
        None => match adapter.schema(table, Some(version), cancellation).await {
            Ok(schema) => Some(schema_fingerprint(&schema.arrow_schema)),
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(_) => None,
        },
    };
    Ok(DatasetAvailability::Available {
        version,
        schema_fingerprint: fingerprint,
    })
}

/// A main-branch pin: the version must be retained, or the tag must exist
/// on main.
async fn probe_main(
    adapter: &LanceAdapter,
    table: &str,
    pin: &DatasetSelector,
    cancellation: &CancellationToken,
) -> Result<DatasetAvailability, LanceError> {
    let versions = match adapter.versions(table, cancellation).await {
        Ok(list) => list,
        Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
        Err(LanceError::UnknownTable { .. }) => return Ok(DatasetAvailability::TableMissing),
        Err(error) => {
            return Ok(DatasetAvailability::Unknown {
                reason: error.to_string(),
            });
        }
    };
    let known: Vec<u64> = versions.versions.iter().map(|v| v.version).collect();
    let tags = match pin {
        DatasetSelector::Tag(_) => match adapter.list_refs(table, cancellation).await {
            Ok(refs) => Some(
                refs.tags
                    .into_iter()
                    .filter(|tag| tag.branch.is_none())
                    .map(|tag| (tag.name, tag.version))
                    .collect::<Vec<_>>(),
            ),
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(_) => None,
        },
        _ => None,
    };
    Ok(pin_availability(
        pin,
        &known,
        versions.resolved_version,
        tags.as_deref(),
    ))
}

/// A branch pin, verified by checking the branch out read-only. A version
/// pin checks out `BranchVersion`; a tag pin must name a tag on that branch.
/// The branch head is reported only as context for a missing pin.
async fn probe_branch(
    adapter: &LanceAdapter,
    table: &str,
    branch: &str,
    pin: &DatasetSelector,
    cancellation: &CancellationToken,
) -> Result<DatasetAvailability, LanceError> {
    let refs = match adapter.list_refs(table, cancellation).await {
        Ok(refs) => refs,
        Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
        Err(LanceError::UnknownTable { .. }) => return Ok(DatasetAvailability::TableMissing),
        Err(error) => {
            return Ok(DatasetAvailability::Unknown {
                reason: error.to_string(),
            });
        }
    };
    if !refs.branches.iter().any(|info| info.name == branch) {
        return Ok(DatasetAvailability::Unknown {
            reason: ProbeReason::BranchMissing {
                branch: branch.to_owned(),
            }
            .encode(),
        });
    }
    let head = match adapter
        .checkout_ref(table, RefSelector::Branch(branch.to_owned()), cancellation)
        .await
    {
        Ok(checkout) => Some(checkout.version),
        Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
        Err(_) => None,
    };
    let version = match pin {
        DatasetSelector::Version(version) => *version,
        DatasetSelector::Tag(tag) => {
            match refs
                .tags
                .iter()
                .find(|info| info.name == *tag && info.branch.as_deref() == Some(branch))
            {
                Some(info) => info.version,
                None => return Ok(DatasetAvailability::TagMissing),
            }
        }
        DatasetSelector::Head => {
            return Ok(DatasetAvailability::Unknown {
                reason: ProbeReason::PinNeeded.encode(),
            });
        }
    };
    let selector = RefSelector::BranchVersion {
        branch: branch.to_owned(),
        version,
    };
    match adapter.checkout_ref(table, selector, cancellation).await {
        Ok(checkout) => Ok(DatasetAvailability::Available {
            version: checkout.version,
            schema_fingerprint: None,
        }),
        Err(LanceError::Cancelled) => Err(LanceError::Cancelled),
        Err(_) => Ok(DatasetAvailability::PinnedVersionMissing { head_version: head }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_retrieval::DatasetId;

    fn dataset() -> ProjectDataset {
        ProjectDataset {
            dataset_id: DatasetId::from("chunks"),
            connection: "lake".into(),
            table: "chunks".into(),
            namespace: None,
            branch: None,
            pin: DatasetSelector::Version(1),
            schema_fingerprint: None,
            format_version: None,
        }
    }

    #[test]
    fn answers_by_connection_table_and_dataset() {
        let mut resolver = ProbedResolver::default();
        resolver.insert(
            "c1",
            "chunks",
            &dataset(),
            DatasetAvailability::TableMissing,
        );
        assert_eq!(
            resolver.resolve(&ConnectionId::from("c1"), "chunks", &dataset()),
            DatasetAvailability::TableMissing
        );
        assert!(matches!(
            resolver.resolve(&ConnectionId::from("c2"), "chunks", &dataset()),
            DatasetAvailability::Unknown { .. }
        ));
    }

    #[test]
    fn unknown_connections_are_reported_without_opening_anything() {
        let mut manifest = ProjectManifest::new(sqlly_retrieval::ProjectId::from("p"), "Project");
        manifest.datasets.insert("chunks".into(), dataset());
        let targets = vec![BoundTarget {
            alias: "chunks".into(),
            connection: "missing".into(),
            table: "chunks".into(),
        }];
        let resolver = futures::executor::block_on(probe_datasets(
            &manifest,
            &targets,
            |_| None,
            &CancellationToken::new(),
        ))
        .expect("probe");
        assert!(matches!(
            resolver.resolve(&ConnectionId::from("missing"), "chunks", &dataset()),
            DatasetAvailability::ConnectionUnavailable { .. }
        ));
    }
}
