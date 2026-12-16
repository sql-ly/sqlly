//! How maintenance jobs read in the panel: localized statuses (never color
//! alone), what each job does, whether it can still be cancelled, and what
//! closing SQLLY means for it.

use sqlly_lance::ddl::CatalogIntent;
use sqlly_lance::jobs::{
    CancelSemantics, JobReceipt, JobStatus, MaintenanceJob, MaintenanceOperation,
};

pub fn status_key(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "lance.maintenance.job_status_queued",
        JobStatus::Running => "lance.maintenance.job_status_running",
        JobStatus::CancelRequested => "lance.maintenance.job_status_cancel_requested",
        JobStatus::Succeeded => "lance.maintenance.job_status_succeeded",
        JobStatus::Failed => "lance.maintenance.job_status_failed",
        JobStatus::Unknown => "lance.maintenance.job_status_unknown",
    }
}

/// How the status should be tinted; the label always carries the meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Neutral,
    Active,
    Success,
    Warning,
    Error,
}

pub fn status_tone(status: JobStatus) -> StatusTone {
    match status {
        JobStatus::Queued => StatusTone::Neutral,
        JobStatus::Running => StatusTone::Active,
        JobStatus::CancelRequested | JobStatus::Unknown => StatusTone::Warning,
        JobStatus::Succeeded => StatusTone::Success,
        JobStatus::Failed => StatusTone::Error,
    }
}

pub fn operation_key(operation: &MaintenanceOperation) -> &'static str {
    match operation {
        MaintenanceOperation::VersionCleanup { .. } => "lance.maintenance.job_op_cleanup",
        MaintenanceOperation::Catalog(intent) => match intent {
            CatalogIntent::CreateTable { .. } => "lance.maintenance.job_op_create_table",
            CatalogIntent::DropTable { .. } => "lance.maintenance.job_op_drop_table",
            CatalogIntent::CreateIndex { .. } => "lance.maintenance.job_op_create_index",
            CatalogIntent::DropIndex { .. } => "lance.maintenance.job_op_drop_index",
            CatalogIntent::CompactTable { .. } => "lance.maintenance.job_op_compact",
            CatalogIntent::OptimizeIndices { retrain: true, .. } => {
                "lance.maintenance.job_op_retrain"
            }
            CatalogIntent::OptimizeIndices { .. } => "lance.maintenance.job_op_refresh",
            CatalogIntent::RenameTable { .. } => "lance.maintenance.job_op_rename_table",
        },
    }
}

/// What cancelling or closing means for this job, shown while it is live.
pub fn cancel_note_key(cancel: CancelSemantics) -> &'static str {
    match cancel {
        CancelSemantics::LocalBestEffort => "lance.maintenance.job_cancel_local",
        CancelSemantics::RemoteMayContinue => "lance.maintenance.job_cancel_remote",
        CancelSemantics::NotCancellable => "lance.maintenance.job_cancel_not_cancellable",
    }
}

pub fn can_request_cancel(job: &MaintenanceJob) -> bool {
    matches!(job.status, JobStatus::Queued | JobStatus::Running)
        && job.cancel != CancelSemantics::NotCancellable
}

/// Any job that is not finished and runs somewhere SQLLY does not control.
pub fn remote_jobs_outlive_panel(jobs: &[MaintenanceJob]) -> bool {
    jobs.iter()
        .any(|job| !job.status.is_finished() && job.cancel == CancelSemantics::RemoteMayContinue)
}

pub fn any_live(jobs: &[MaintenanceJob]) -> bool {
    jobs.iter().any(|job| !job.status.is_finished())
}

/// A finished job's one-line result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    CatalogVersion {
        previous: Option<u64>,
        new: Option<u64>,
    },
    Cleanup {
        removed_versions: u64,
        removed_bytes: u64,
        planned_versions: u64,
    },
    Error(String),
    None,
}

pub fn outcome(job: &MaintenanceJob) -> JobOutcome {
    match (&job.receipt, &job.error) {
        (Some(JobReceipt::Catalog(receipt)), _) => JobOutcome::CatalogVersion {
            previous: receipt.previous_version,
            new: receipt.new_version,
        },
        (Some(JobReceipt::Cleanup(receipt)), _) => JobOutcome::Cleanup {
            removed_versions: receipt.removed.versions,
            removed_bytes: receipt.removed.bytes,
            planned_versions: receipt.planned.versions,
        },
        (None, Some(error)) => JobOutcome::Error(error.clone()),
        (None, None) => JobOutcome::None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use sqlly_lance::BackendKind;
    use sqlly_lance::history::{CleanupCounts, CleanupReceipt, CleanupRetention};
    use sqlly_lance::jobs::{JobTarget, MaintenanceJobs};

    use super::*;

    fn target() -> JobTarget {
        JobTarget {
            backend: BackendKind::EmbeddedLanceDb,
            path: PathBuf::from("/tmp/db"),
            table: "items".into(),
        }
    }

    fn cleanup() -> MaintenanceOperation {
        MaintenanceOperation::VersionCleanup {
            retention: CleanupRetention::KeepLatest(2),
        }
    }

    #[test]
    fn every_status_has_its_own_label() {
        let statuses = [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::CancelRequested,
            JobStatus::Succeeded,
            JobStatus::Failed,
            JobStatus::Unknown,
        ];
        let keys = statuses.map(status_key);
        for (index, key) in keys.iter().enumerate() {
            assert!(!keys[..index].contains(key), "{key} repeats");
        }
        assert_eq!(status_tone(JobStatus::Unknown), StatusTone::Warning);
        assert_eq!(status_tone(JobStatus::Failed), StatusTone::Error);
    }

    #[test]
    fn queued_job_cancels_before_start_and_reads_as_failed() {
        let jobs = MaintenanceJobs::new();
        let job = jobs.enqueue(target(), cleanup(), CancelSemantics::LocalBestEffort);
        assert!(can_request_cancel(&job));
        assert!(any_live(&jobs.list()));
        assert_eq!(
            jobs.request_cancel(job.id).unwrap(),
            JobStatus::CancelRequested
        );
        let listed = jobs.get(job.id).unwrap();
        assert!(!can_request_cancel(&listed));
        assert_eq!(
            status_key(listed.status),
            "lance.maintenance.job_status_cancel_requested"
        );
        let finished = futures::executor::block_on(jobs.run(job.id, |_| async {
            unreachable!("a cancelled job never starts")
        }))
        .unwrap();
        assert_eq!(finished.status, JobStatus::Failed);
        assert!(matches!(outcome(&finished), JobOutcome::Error(_)));
        assert!(!any_live(&jobs.list()));
    }

    #[test]
    fn successful_cleanup_reports_removed_against_planned() {
        let jobs = MaintenanceJobs::new();
        let job = jobs.enqueue(target(), cleanup(), CancelSemantics::LocalBestEffort);
        let finished = futures::executor::block_on(jobs.run(job.id, |_| async {
            Ok(JobReceipt::Cleanup(CleanupReceipt {
                table: "items".into(),
                head_version: 9,
                removed: CleanupCounts {
                    versions: 3,
                    bytes: 1024,
                    ..CleanupCounts::default()
                },
                planned: CleanupCounts {
                    versions: 4,
                    ..CleanupCounts::default()
                },
                executed_at: Utc::now(),
            }))
        }))
        .unwrap();
        assert_eq!(finished.status, JobStatus::Succeeded);
        assert_eq!(
            outcome(&finished),
            JobOutcome::Cleanup {
                removed_versions: 3,
                removed_bytes: 1024,
                planned_versions: 4,
            }
        );
    }

    #[test]
    fn cancelling_a_running_job_ends_unknown_not_failed() {
        let jobs = MaintenanceJobs::new();
        let job = jobs.enqueue(target(), cleanup(), CancelSemantics::LocalBestEffort);
        let finished = futures::executor::block_on(jobs.run(job.id, |_| async {
            Err(sqlly_lance::LanceError::Cancelled)
        }))
        .unwrap();
        assert_eq!(finished.status, JobStatus::Unknown);
        assert_eq!(
            status_key(finished.status),
            "lance.maintenance.job_status_unknown"
        );
    }

    #[test]
    fn remote_jobs_warn_that_closing_may_not_stop_them() {
        let jobs = MaintenanceJobs::new();
        jobs.enqueue(target(), cleanup(), CancelSemantics::LocalBestEffort);
        assert!(!remote_jobs_outlive_panel(&jobs.list()));
        let remote = jobs.enqueue(target(), cleanup(), CancelSemantics::RemoteMayContinue);
        assert!(remote_jobs_outlive_panel(&jobs.list()));
        assert_eq!(
            cancel_note_key(remote.cancel),
            "lance.maintenance.job_cancel_remote"
        );
        let fixed = jobs.enqueue(target(), cleanup(), CancelSemantics::NotCancellable);
        assert!(!can_request_cancel(&fixed));
    }

    #[test]
    fn operations_name_refresh_and_retrain_apart() {
        let refresh = MaintenanceOperation::Catalog(CatalogIntent::OptimizeIndices {
            table: "items".into(),
            index_names: Vec::new(),
            retrain: false,
        });
        let retrain = MaintenanceOperation::Catalog(CatalogIntent::OptimizeIndices {
            table: "items".into(),
            index_names: Vec::new(),
            retrain: true,
        });
        assert_ne!(operation_key(&refresh), operation_key(&retrain));
        assert_eq!(
            operation_key(&cleanup()),
            "lance.maintenance.job_op_cleanup"
        );
    }
}
