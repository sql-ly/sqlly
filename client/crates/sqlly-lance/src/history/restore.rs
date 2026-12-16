use super::{
    HistoryCompareRequest, HistoryComparison, HistoryError, HistoryResult, RefSelector,
    RestoreExecution, RestoreGuardError, RestoreRehearsal, RestoreRehearsalRequest,
    compare_versions,
};
use crate::stream::cancellable;
use crate::{
    CancellationToken, CommitReceipt, LanceAdapter, LanceError, MutationIntent, MutationOutcome,
};

/// Builds a read-only restore preview from the current head to a retained target.
///
/// The delta's added records would be introduced by restore and its removed records would be
/// discarded. No approval is issued and neither historical reads nor preview generation move head.
pub async fn prepare_restore_rehearsal(
    adapter: &LanceAdapter,
    request: RestoreRehearsalRequest,
    cancellation: CancellationToken,
) -> HistoryResult<RestoreRehearsal> {
    if request.target_version == 0 {
        return Err(HistoryError::invalid(
            "target_version",
            "dataset versions start at 1",
        ));
    }
    if request
        .pre_restore_ref
        .as_ref()
        .is_some_and(|reference| reference.trim().is_empty())
    {
        return Err(HistoryError::invalid(
            "pre_restore_ref",
            "a supplied pre-restore reference must not be empty",
        ));
    }
    if let Some(tag) = &request.capture_pre_restore_tag {
        adapter.capabilities().require(
            crate::CapabilityKind::RefManagement,
            "capture pre-restore tag",
        )?;
        let refs = adapter.list_refs(&request.table, &cancellation).await?;
        if refs.tags.iter().any(|existing| &existing.name == tag) {
            return Err(HistoryError::invalid(
                "capture_pre_restore_tag",
                format!("tag `{tag}` already exists"),
            ));
        }
    }
    let versions = fresh_versions(adapter, &request.table, &cancellation).await?;
    let observed_head = versions.resolved_version;
    let target_retained = versions.retained.contains(&request.target_version);
    if !target_retained {
        return Err(HistoryError::TargetNotRetained {
            table: request.table,
            version: request.target_version,
        });
    }
    let preview_delta = compare_versions(
        adapter,
        HistoryCompareRequest {
            table: request.table.clone(),
            before_version: observed_head,
            after_version: request.target_version,
            key_columns: request.key_columns.clone(),
            options: request.compare.clone(),
        },
        cancellation.clone(),
    )
    .await?;
    let mutation_preview = adapter
        .preview_mutation_with_options(
            MutationIntent::restore(&request.table, request.target_version),
            request.mutation_preview,
            &cancellation,
        )
        .await?;
    Ok(RestoreRehearsal {
        preview_delta,
        mutation_preview,
        target_retained,
        pre_restore_ref: request.pre_restore_ref,
        allow_without_pre_restore_ref: request.allow_without_pre_restore_ref,
        capture_tag: request.capture_pre_restore_tag,
        key_columns: request.key_columns,
        compare: request.compare,
    })
}

/// Executes a prepared restore once, then verifies its resulting head and exact keyed contents.
///
/// A post-commit failure returns `CommittedRestoreVerificationFailed` with the commit receipt so
/// callers do not mistake an unverified committed restore for a safe operation to retry.
pub async fn execute_restore_rehearsal(
    adapter: &LanceAdapter,
    rehearsal: RestoreRehearsal,
    cancellation: CancellationToken,
) -> HistoryResult<RestoreExecution> {
    let versions = fresh_versions(adapter, rehearsal.table(), &cancellation).await?;
    let retained = versions.retained.contains(&rehearsal.target_version());
    rehearsal.guard(versions.resolved_version, retained)?;
    let approval = adapter.approve_mutation(&rehearsal.mutation_preview)?;
    if let Some(tag) = rehearsal.pre_restore_tag() {
        adapter
            .create_tag(
                rehearsal.table(),
                tag,
                RefSelector::Version(rehearsal.observed_head_version()),
                &cancellation,
            )
            .await?;
    }
    let intent = MutationIntent::restore(rehearsal.table(), rehearsal.target_version());
    let receipt = adapter
        .commit_mutation(approval, intent, &cancellation)
        .await?;
    match verify_committed(adapter, &rehearsal, &receipt, cancellation).await {
        Ok((resulting_head_version, verification)) => Ok(RestoreExecution {
            receipt,
            resulting_head_version,
            verification,
        }),
        Err(reason) => Err(HistoryError::committed_verification(receipt, reason)),
    }
}

struct FreshVersions {
    resolved_version: u64,
    retained: Vec<u64>,
}

async fn fresh_versions(
    adapter: &LanceAdapter,
    table: &str,
    cancellation: &CancellationToken,
) -> HistoryResult<FreshVersions> {
    let dataset = adapter.head_dataset(table, cancellation).await?;
    let resolved_version = dataset.version_id();
    let versions = cancellable(
        async {
            dataset
                .versions_with_options(0, None, true)
                .await
                .map_err(LanceError::lance("list dataset versions"))
        },
        cancellation,
    )
    .await?;
    Ok(FreshVersions {
        resolved_version,
        retained: versions.into_iter().map(|v| v.version).collect(),
    })
}

async fn verify_committed(
    adapter: &LanceAdapter,
    rehearsal: &RestoreRehearsal,
    receipt: &CommitReceipt,
    cancellation: CancellationToken,
) -> Result<(u64, HistoryComparison), String> {
    if receipt.outcome != MutationOutcome::Restored
        || receipt.restored_version != Some(rehearsal.target_version())
        || receipt.old_version != rehearsal.observed_head_version()
        || receipt.new_version <= receipt.old_version
    {
        return Err(format!(
            "unexpected restore receipt: outcome {:?}, restored version {:?}, old head {}, new head {}",
            receipt.outcome, receipt.restored_version, receipt.old_version, receipt.new_version
        ));
    }
    let versions = fresh_versions(adapter, rehearsal.table(), &cancellation)
        .await
        .map_err(|error| format!("could not resolve resulting head: {error}"))?;
    if versions.resolved_version != receipt.new_version {
        return Err(format!(
            "commit receipt reports version {}, but current head is {}",
            receipt.new_version, versions.resolved_version
        ));
    }
    if !versions.retained.contains(&rehearsal.target_version()) {
        return Err(RestoreGuardError::TargetNotRetained {
            version: rehearsal.target_version(),
        }
        .to_string());
    }
    let mut options = rehearsal.compare.clone();
    options.diff_limit = 0;
    options.include_unchanged = false;
    let verification = compare_versions(
        adapter,
        HistoryCompareRequest {
            table: rehearsal.table().to_owned(),
            before_version: rehearsal.target_version(),
            after_version: receipt.new_version,
            key_columns: rehearsal.key_columns.clone(),
            options,
        },
        cancellation,
    )
    .await
    .map_err(|error| format!("could not compare restored head with its target: {error}"))?;
    if !verification.is_complete() {
        return Err(format!(
            "restored-head comparison exceeded the {}-row budget",
            verification.row_budget
        ));
    }
    if verification.counts.added != 0
        || verification.counts.removed != 0
        || verification.counts.changed != 0
        || !verification.schema.is_unchanged()
    {
        return Err(format!(
            "restored head differs from target: {} added, {} removed, {} changed records; schema unchanged: {}",
            verification.counts.added,
            verification.counts.removed,
            verification.counts.changed,
            verification.schema.is_unchanged()
        ));
    }
    Ok((versions.resolved_version, verification))
}
