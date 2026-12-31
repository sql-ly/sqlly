//! Models section data of the sample tenant: synthetic, and shown as sample
//! data wherever it appears.

use chrono::{DateTime, Duration, Utc};

use super::refreshes::{
    ModelRefresh, RefreshAttempt, RefreshError, RefreshSchedule, RefreshState, Refreshable,
};
use super::traits::TableTrait;
use super::vpax::VpaxModel;
use crate::model::ResourceKey;
use crate::sample::{CAPACITY, DEV_SALES, PROD_SALES, WS_DEV, WS_PROD};
use crate::vertipaq::{VertiPaqColumnInput, sample_vertipaq_report};
use crate::workspace_meta::Capacity;

pub fn sample_capacities() -> Vec<Capacity> {
    vec![Capacity {
        id: CAPACITY.into(),
        display_name: "Larkspur F64".into(),
        sku: "F64".into(),
        region: "East US 2".into(),
        state: "Active".into(),
    }]
}

/// The Direct Lake model of the sample's development workspace.
pub fn sample_model_key() -> ResourceKey {
    ResourceKey {
        workspace_id: WS_DEV.into(),
        item_id: DEV_SALES.into(),
    }
}

fn refresh(
    n: u32,
    kind: &str,
    start: DateTime<Utc>,
    minutes: i64,
    error: Option<RefreshError>,
) -> ModelRefresh {
    let end = start + Duration::minutes(minutes);
    let state = if error.is_some() {
        RefreshState::Failed
    } else {
        RefreshState::Completed
    };
    ModelRefresh {
        request_id: Some(format!("7c1f0a52-0000-4000-8000-0000000000{n:02}")),
        kind: kind.into(),
        start: Some(start),
        end: Some(end),
        state,
        attempts: vec![RefreshAttempt {
            number: Some(1),
            kind: Some("Data".into()),
            start: Some(start),
            end: Some(end),
            error: error.clone(),
        }],
        error,
    }
}

/// Newest first: one running, one that failed twice, and completed ones.
/// Empty for a model that is not in the sample.
pub fn sample_refresh_history(key: &ResourceKey, now: DateTime<Utc>) -> Vec<ModelRefresh> {
    let ago = |hours: i64| now - Duration::hours(hours);
    match key.item_id.as_str() {
        DEV_SALES => {
            let mut running = refresh(1, "ViaEnhancedApi", now - Duration::minutes(4), 0, None);
            running.end = None;
            running.state = RefreshState::InProgress;
            running.attempts[0].end = None;
            let error = RefreshError {
                code: Some("ModelRefreshFailed_CredentialsNotSpecified".into()),
                message: Some("The data source has no saved credentials.".into()),
            };
            let mut failed = refresh(2, "Scheduled", ago(9), 6, Some(error));
            let mut second = failed.attempts[0].clone();
            second.number = Some(2);
            second.start = Some(ago(9) + Duration::minutes(3));
            failed.attempts[0].end = Some(ago(9) + Duration::minutes(2));
            failed.attempts.push(second);
            vec![
                running,
                failed,
                refresh(3, "Scheduled", ago(33), 5, None),
                refresh(4, "OnDemand", ago(40), 7, None),
                refresh(5, "Scheduled", ago(57), 5, None),
            ]
        }
        PROD_SALES => vec![
            refresh(6, "Scheduled", ago(7), 11, None),
            refresh(7, "Scheduled", ago(31), 12, None),
        ],
        _ => Vec::new(),
    }
}

pub fn sample_refresh_schedule() -> RefreshSchedule {
    RefreshSchedule {
        enabled: true,
        days: ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday"]
            .map(String::from)
            .to_vec(),
        times: vec!["05:00".into()],
        time_zone: Some("UTC".into()),
    }
}

pub fn sample_refreshables(now: DateTime<Utc>) -> Vec<Refreshable> {
    let row = |ws: &str, ws_name: &str, id: &str, count: u64, failures: u64, average: f64| {
        let key = ResourceKey {
            workspace_id: ws.into(),
            item_id: id.into(),
        };
        Refreshable {
            id: id.into(),
            name: "Sales".into(),
            workspace_id: Some(ws.into()),
            workspace_name: Some(ws_name.into()),
            refresh_count: Some(count),
            refresh_failures: Some(failures),
            average_secs: Some(average),
            median_secs: Some(average - 12.0),
            refreshes_per_day: Some(48),
            last: sample_refresh_history(&key, now).into_iter().next(),
            schedule: Some(sample_refresh_schedule()),
            owners: Vec::new(),
        }
    };
    vec![
        row(WS_DEV, "Larkspur Sales [Dev]", DEV_SALES, 9, 2, 318.0),
        row(WS_PROD, "Larkspur Sales [Prod]", PROD_SALES, 7, 0, 702.0),
    ]
}

pub fn sample_table_traits() -> Vec<TableTrait> {
    vec![TableTrait {
        table: Some("Sales".into()),
        fallback: Some("None".into()),
    }]
}

pub fn sample_statistics() -> VpaxModel {
    let report = sample_vertipaq_report();
    let rows: Vec<VertiPaqColumnInput> = report
        .columns
        .into_iter()
        .map(|c| VertiPaqColumnInput {
            table_name: c.table_name,
            column_name: c.column_name,
            data_type: c.data_type,
            cardinality: c.cardinality,
            data_bytes: c.data_bytes,
            dictionary_bytes: c.dictionary_bytes,
            hierarchy_bytes: c.hierarchy_bytes,
            is_referenced: c.is_referenced,
            encoding: c.encoding,
        })
        .collect();
    VpaxModel::from_columns(&report.model_name, &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sample_shows_a_running_a_failed_and_a_completed_refresh() {
        let now = Utc::now();
        let history = sample_refresh_history(&sample_model_key(), now);
        assert!(history[0].can_cancel());
        assert_eq!(history[1].attempts.len(), 2);
        assert!(history.windows(2).all(|w| w[0].start > w[1].start));
        let names: Vec<String> = crate::sample::sample_inventory(now)
            .workspaces
            .into_iter()
            .map(|w| w.display_name)
            .collect();
        for row in sample_refreshables(now) {
            assert!(names.contains(&row.workspace_name.unwrap()), "{names:?}");
        }
    }
}
