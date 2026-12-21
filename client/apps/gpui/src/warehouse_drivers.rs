//! The BigQuery dry run and the Databricks state read, over the native
//! drivers. Neither starts compute, and neither opens a sign-in.

use futures::future::BoxFuture;
use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError};
use sqlly_engines::bigquery::{
    self,
    job::{Accuracy, DryRun},
};
use sqlly_engines::databricks;
use sqlly_services::cloud_auth::warehouse::{require_driver, signed_in};

use crate::bigquery_estimate::{
    DryRunEstimate, DryRunEstimator, EstimateAccuracy, EstimateError, EstimateOutcome,
};
use crate::warehouse_start::WarehouseStateProbe;

pub struct NativeWarehouses;

fn estimate_from(run: DryRun) -> EstimateOutcome {
    if let Some(problem) = run.error {
        let position = problem.position.map(|p| (p.line, p.column));
        return Err(EstimateError::with_position(
            DisplayMessage::raw(problem.message),
            position,
        ));
    }
    Ok(DryRunEstimate {
        bytes: run.bytes_processed,
        accuracy: match run.accuracy {
            Accuracy::Precise => EstimateAccuracy::Precise,
            Accuracy::LowerBound => EstimateAccuracy::LowerBound,
            Accuracy::UpperBound => EstimateAccuracy::UpperBound,
            Accuracy::Unknown => EstimateAccuracy::Unknown,
        },
    })
}

impl DryRunEstimator for NativeWarehouses {
    fn estimate(
        &self,
        profile: ConnectionProfile,
        sql: String,
    ) -> BoxFuture<'static, EstimateOutcome> {
        Box::pin(async move {
            let run = async {
                require_driver(profile.database_type)?;
                let ready = signed_in(&profile).await?;
                let client = bigquery::open_client(&ready.profile).await?;
                bigquery::dry_run(&client, &sql).await
            };
            estimate_from(
                run.await
                    .map_err(|error: StudioError| EstimateError::new(error.message()))?,
            )
        })
    }
}

impl WarehouseStateProbe for NativeWarehouses {
    fn state(
        &self,
        profile: ConnectionProfile,
    ) -> BoxFuture<'static, Result<String, DisplayMessage>> {
        Box::pin(async move {
            let status = async {
                require_driver(profile.database_type)?;
                let ready = signed_in(&profile).await?;
                let client = databricks::open_client(&ready.profile).await?;
                databricks::warehouse_status(&client).await
            };
            status
                .await
                .map(|warehouse| warehouse.state.code().to_string())
                .map_err(|error: StudioError| error.message())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dry_run(bytes: Option<u64>) -> DryRun {
        DryRun {
            bytes_processed: bytes,
            accuracy: Accuracy::UpperBound,
            statement_type: None,
            referenced_tables: Vec::new(),
            referenced_routines: Vec::new(),
            schema: Vec::new(),
            undeclared_parameters: Vec::new(),
            location: None,
            error: None,
        }
    }

    #[test]
    fn a_dry_run_without_a_figure_is_not_zero_bytes() {
        let estimate = estimate_from(dry_run(None)).unwrap();
        assert_eq!(estimate.bytes, None);
        assert_eq!(estimate.accuracy, EstimateAccuracy::UpperBound);
    }

    #[test]
    fn a_refused_dry_run_is_an_error_not_an_estimate() {
        let mut run = dry_run(Some(10));
        run.error = Some(bigquery::job::QueryProblem {
            message: "Unrecognized name: x".into(),
            reason: "invalidQuery".into(),
            position: Some(bigquery::api::SqlPosition {
                line: 3,
                column: 12,
            }),
        });
        let err = estimate_from(run).unwrap_err();
        assert_eq!(err.position, Some((3, 12)));
    }
}
