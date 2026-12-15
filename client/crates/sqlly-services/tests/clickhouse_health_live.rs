//! The ClickHouse Health Doctor against a real server: every collector query
//! runs, `scan_with_executor` wires all 10 rules into a report, fixture data
//! (a 130-part table with merges paused, a failed mutation, an empty-ORDER-BY
//! MergeTree table) trips findings, `ReportEnvelope` exports JSON/Markdown/HTML,
//! and `query_runtime_stats_with_executor` answers both a logged query (with
//! `ProfileEvents` / `Settings` / `ServerStatistics`) and a random query id.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, StudioError};
use sqlly_engines::clickhouse::{
    ClickHouseClient, execute_batch_on_client, live_profile_from_env, open_client,
    query_rows_on_client,
};
use sqlly_services::Services;
use sqlly_services::admin::clickhouse_health::{
    CheckStatus, CollectorOutcome, HealthQueryError, HealthQueryRunner, HealthScanConfig,
    HealthThresholds, QueryStatsOutcome, RULE_EXPENSIVE_QUERIES, RULE_LOW_DISK_SPACE,
    RULE_MEMORY_PRESSURE, RULE_MERGE_PRESSURE, RULE_RECENT_QUERY_FAILURES, RULE_REPLICATION_HEALTH,
    RULE_SCHEMA_ANTIPATTERNS, RULE_STUCK_MUTATIONS, RULE_TINY_INSERT_BATCHES, RULE_TOO_MANY_PARTS,
    RedactOptions, ReportEnvelope, ReportScope, ScanBudgets, Severity, SnapshotScope,
    StatsLogTable, classify_health_error, collect_disks, collect_memory, collect_merges,
    collect_mutations, collect_parts, collect_replicas, collect_schema_scoped, collect_workload,
    compare_reports, query_runtime_stats_with_executor, scan, scan_with_executor,
};

const DB: &str = "sqlly_health";
const PART_COUNT: usize = 130;

static FIXTURE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
static MERGE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn schema_sql() -> String {
    format!(
        "DROP DATABASE IF EXISTS {DB};\
         CREATE DATABASE {DB};\
         CREATE TABLE {DB}.health_parts (id UInt32, payload String) ENGINE = MergeTree ORDER BY id;\
         CREATE TABLE {DB}.health_mut (id UInt32, value UInt64) ENGINE = MergeTree ORDER BY id;\
         CREATE TABLE {DB}.health_unindexed (id UInt32, body String) ENGINE = MergeTree ORDER BY tuple();\
         INSERT INTO {DB}.health_mut VALUES (1, 10), (2, 20);\
         INSERT INTO {DB}.health_unindexed VALUES (1, 'x')"
    )
}

struct Fixture {
    profile: ConnectionProfile,
    client: ClickHouseClient,
}

async fn fixture() -> Option<Fixture> {
    let profile = live_profile_from_env("clickhouse-health")?;
    FIXTURE
        .get_or_init(|| async {
            let bootstrap = open_client(&profile).await.expect("connect");
            execute_batch_on_client(&bootstrap, &schema_sql())
                .await
                .expect("fixture schema");
            execute_batch_on_client(
                &bootstrap,
                &format!(
                    "ALTER TABLE {DB}.health_mut \
                     UPDATE value = throwIf(1, 'sqlly health fixture mutation') WHERE id = 1"
                ),
            )
            .await
            .expect("issue the failing mutation");
            wait_for_failed_mutation(&bootstrap).await;
        })
        .await;
    let client = open_client(&profile).await.expect("connect to fixture db");
    Some(Fixture { profile, client })
}

async fn wait_for_failed_mutation(client: &ClickHouseClient) {
    for _ in 0..40 {
        let rows = query_rows_on_client(
            client,
            &format!(
                "SELECT latest_fail_reason FROM system.mutations \
                 WHERE database = '{DB}' AND is_done = 0 AND latest_fail_reason != '' LIMIT 1"
            ),
        )
        .await;
        if matches!(&rows, Ok(set) if !set.rows.is_empty()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    panic!("fixture mutation never recorded a failure in system.mutations");
}

async fn set_merges(client: &ClickHouseClient, start: bool) {
    let verb = if start { "START" } else { "STOP" };
    let table = format!("SYSTEM {verb} MERGES {DB}.health_parts");
    if execute_batch_on_client(client, &table).await.is_ok() {
        return;
    }
    let database = format!("SYSTEM {verb} MERGES {DB}");
    execute_batch_on_client(client, &database)
        .await
        .unwrap_or_else(|e| panic!("SYSTEM {verb} MERGES failed: {e}"));
}

struct LiveRunner<'a> {
    client: &'a ClickHouseClient,
}

#[async_trait::async_trait]
impl HealthQueryRunner for LiveRunner<'_> {
    async fn query(&self, sql: &str) -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
        match query_rows_on_client(self.client, sql).await {
            Ok(set) => Ok(set.rows),
            Err(StudioError::QueryExecution(text)) | Err(StudioError::Authentication(text)) => {
                Err(classify_health_error(&text))
            }
            Err(other) => Err(HealthQueryError::Failed {
                reason: other.to_string(),
            }),
        }
    }
}

async fn rows(client: &ClickHouseClient, sql: &str) -> Vec<Vec<CellValue>> {
    match query_rows_on_client(client, sql).await {
        Ok(set) => set.rows,
        Err(e) => panic!("ClickHouse rejected generated SQL:\n{sql}\n{e}"),
    }
}

fn text(cell: &CellValue) -> String {
    match cell {
        CellValue::String(s) => s.clone(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(f) => f.to_string(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::Null => String::new(),
        CellValue::Bytes(_) => "<bytes>".into(),
    }
}

fn expect_collected<'a, T: std::fmt::Debug>(outcome: &'a CollectorOutcome<T>, what: &str) -> &'a T {
    outcome
        .data()
        .unwrap_or_else(|| panic!("{what} should be collected, got {outcome:?}"))
}

#[tokio::test]
async fn every_collector_query_runs_and_scan_with_executor_wires_all_ten_rules() {
    let Some(fx) = fixture().await else {
        eprintln!("skipping: SQLLY_CLICKHOUSE_URL not set");
        return;
    };
    let runner = LiveRunner { client: &fx.client };

    expect_collected(&collect_parts(&runner, 200).await, "parts");
    expect_collected(&collect_merges(&runner, 200).await, "merges");
    expect_collected(&collect_mutations(&runner, 200).await, "mutations");
    expect_collected(&collect_replicas(&runner, 200).await, "replicas");
    let disks = collect_disks(&runner, 200).await;
    let disk_data = expect_collected(&disks, "disks");
    assert!(!disk_data.rows.is_empty());
    assert!(!disk_data.rows[0].disk_type.is_empty());

    let memory = collect_memory(&runner).await;
    let mem_data = expect_collected(&memory, "memory");
    assert!(mem_data.memory_tracking_bytes > 0);
    assert!(mem_data.effective_limit_bytes().is_some());

    let schema = collect_schema_scoped(
        &runner,
        &SnapshotScope {
            database: Some(DB.to_string()),
            cluster: None,
        },
        200,
    )
    .await;
    let schema_data = expect_collected(&schema, "schema");
    assert!(
        schema_data
            .tables
            .iter()
            .any(|t| t.table == "health_unindexed"),
        "{:?}",
        schema_data.tables
    );

    let workload = collect_workload(&runner, 24, 20, 20).await;
    assert!(
        !matches!(workload, CollectorOutcome::Failed { .. }),
        "workload unexpectedly failed: {workload:?}"
    );

    let services = Services::new();
    let config = HealthScanConfig {
        database: Some(DB.to_string()),
        ..HealthScanConfig::default()
    };
    let report = scan_with_executor(&*services.queries, &fx.profile, &config).await;
    let ids: Vec<&str> = report
        .checks
        .iter()
        .map(|check| check.rule_id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            RULE_TOO_MANY_PARTS,
            RULE_TINY_INSERT_BATCHES,
            RULE_MERGE_PRESSURE,
            RULE_STUCK_MUTATIONS,
            RULE_EXPENSIVE_QUERIES,
            RULE_RECENT_QUERY_FAILURES,
            RULE_REPLICATION_HEALTH,
            RULE_LOW_DISK_SPACE,
            RULE_MEMORY_PRESSURE,
            RULE_SCHEMA_ANTIPATTERNS,
        ]
    );
    for check in &report.checks {
        assert!(
            matches!(
                check.status,
                CheckStatus::Ok | CheckStatus::Warning | CheckStatus::Critical
            ),
            "{} skipped unexpectedly: {:?}",
            check.rule_id,
            check.reason
        );
        assert!(!check.summary.is_empty(), "{} summary", check.rule_id);
        assert!(!check.title.is_empty(), "{} title", check.rule_id);
    }

    let worst = report
        .checks
        .iter()
        .map(|check| check.severity)
        .max()
        .unwrap();
    assert_eq!(report.overall_severity(), worst);

    let mutations_check = report
        .checks
        .iter()
        .find(|check| check.rule_id == RULE_STUCK_MUTATIONS)
        .unwrap();
    assert_eq!(mutations_check.status, CheckStatus::Critical);
    assert!(
        mutations_check
            .findings
            .iter()
            .any(|finding| finding.target.contains("health_mut"))
    );

    let schema_check = report
        .checks
        .iter()
        .find(|check| check.rule_id == RULE_SCHEMA_ANTIPATTERNS)
        .unwrap();
    assert!(
        schema_check
            .findings
            .iter()
            .any(|f| f.target.contains("health_unindexed")),
        "{:?}",
        schema_check.findings
    );

    // Export ReportEnvelope in JSON / Markdown / HTML + diff against itself.
    let envelope = ReportEnvelope::new(
        report.clone(),
        Some("live".to_string()),
        Some("Self-hosted".to_string()),
        ReportScope {
            database: Some(DB.to_string()),
            cluster: None,
        },
    );
    let json = envelope.to_json_pretty(&RedactOptions::default());
    assert!(json.contains("\"schema_version\": 1"));
    let md = envelope.to_markdown(&RedactOptions::default());
    assert!(md.contains("# ClickHouse Health Report"));
    let html = envelope.to_html(&RedactOptions::default());
    assert!(html.starts_with("<!DOCTYPE html>"));

    let diff = compare_reports(&report, &report);
    assert!(diff.new_findings.is_empty());
    assert!(diff.resolved.is_empty());
    assert_eq!(diff.unchanged.len(), report.findings.len());
}

#[tokio::test]
async fn scan_triggers_parts_tiny_batches_and_mutation_findings() {
    let Some(fx) = fixture().await else {
        eprintln!("skipping: SQLLY_CLICKHOUSE_URL not set");
        return;
    };
    let _guard = MERGE_LOCK.lock().await;
    let runner = LiveRunner { client: &fx.client };

    execute_batch_on_client(
        &fx.client,
        &format!("DROP TABLE IF EXISTS {DB}.health_parts"),
    )
    .await
    .expect("drop parts table");
    execute_batch_on_client(
        &fx.client,
        &format!(
            "CREATE TABLE {DB}.health_parts (id UInt32, payload String) \
             ENGINE = MergeTree ORDER BY id"
        ),
    )
    .await
    .expect("create parts table");
    set_merges(&fx.client, false).await;
    let mut inserts = String::new();
    for i in 0..PART_COUNT {
        inserts.push_str(&format!(
            "INSERT INTO {DB}.health_parts VALUES ({i}, 'p{i}');\n"
        ));
    }
    execute_batch_on_client(&fx.client, &inserts)
        .await
        .expect("insert single-row parts");

    let config = HealthScanConfig {
        thresholds: HealthThresholds {
            parts_warning_per_partition: 50,
            parts_critical_per_partition: 100,
            ..HealthThresholds::default()
        },
        budgets: ScanBudgets::default(),
        database: Some(DB.to_string()),
        ..HealthScanConfig::default()
    };
    let report = scan(&runner, &config).await;

    set_merges(&fx.client, true).await;
    execute_batch_on_client(&fx.client, &format!("DROP TABLE {DB}.health_parts"))
        .await
        .expect("drop parts table");

    let parts_check = report
        .checks
        .iter()
        .find(|check| check.rule_id == RULE_TOO_MANY_PARTS)
        .expect("parts check present");
    assert_eq!(parts_check.status, CheckStatus::Critical);
    let parts_finding = parts_check
        .findings
        .iter()
        .find(|finding| finding.target.contains("health_parts"))
        .expect("fixture partition finding");
    assert_eq!(parts_finding.severity, Severity::Critical);
    assert!(parts_finding.remediation.contains("PARTITION ID 'all'"));
    assert!(!parts_finding.remediation.contains("PARTITION 'tuple()'"));

    let tiny_check = report
        .checks
        .iter()
        .find(|check| check.rule_id == RULE_TINY_INSERT_BATCHES)
        .expect("tiny insert batches check present");
    assert!(
        matches!(
            tiny_check.status,
            CheckStatus::Warning | CheckStatus::Critical
        ),
        "{tiny_check:?}"
    );

    assert_eq!(report.overall_severity(), Severity::Critical);
}

#[tokio::test]
async fn stats_lookup_random_id_is_not_found() {
    let Some(fx) = fixture().await else {
        eprintln!("skipping: SQLLY_CLICKHOUSE_URL not set");
        return;
    };
    execute_batch_on_client(&fx.client, "SYSTEM FLUSH LOGS")
        .await
        .expect("flush logs");
    let services = Services::new();
    let random = uuid::Uuid::new_v4().to_string();
    let outcome = query_runtime_stats_with_executor(&*services.queries, &fx.profile, &random).await;
    assert!(
        matches!(outcome, QueryStatsOutcome::NotFound),
        "random id should be NotFound, got {outcome:?}"
    );
}

#[tokio::test]
async fn stats_lookup_returns_a_logged_query_with_profile_events_and_server_statistics() {
    let Some(fx) = fixture().await else {
        eprintln!("skipping: SQLLY_CLICKHOUSE_URL not set");
        return;
    };
    rows(
        &fx.client,
        "SELECT count() FROM numbers(3) /* sqlly-health-stats-probe */",
    )
    .await;
    execute_batch_on_client(&fx.client, "SYSTEM FLUSH LOGS")
        .await
        .expect("flush logs");

    let mut probe_id = None;
    for _ in 0..20 {
        let found = rows(
            &fx.client,
            "SELECT query_id FROM system.query_log \
             WHERE type = 'QueryFinish' AND query LIKE '%sqlly-health-stats-probe%' \
             AND query NOT LIKE '%system.query_log%' ORDER BY event_time DESC LIMIT 1",
        )
        .await;
        if let Some(row) = found.first() {
            probe_id = Some(text(&row[0]));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let query_id = probe_id.expect("probe query in the log after flush");

    let services = Services::new();
    let outcome =
        query_runtime_stats_with_executor(&*services.queries, &fx.profile, &query_id).await;
    match outcome {
        QueryStatsOutcome::Found(stats) => {
            assert_eq!(stats.query_id, query_id);
            assert_eq!(stats.source, StatsLogTable::QueryLog);
            assert_eq!(stats.exception, None);
            assert_eq!(stats.result_rows, 1, "count() over numbers(3)");
            assert!(stats.result_bytes > 0);
            assert!(stats.read_rows >= 1);
            assert!(stats.memory_bytes > 0);
            assert!(stats.profile_events_json.is_some());
            assert!(stats.settings_json.is_some());
            let server_stats = stats.to_server_statistics();
            assert_eq!(server_stats.request_id.as_deref(), Some(query_id.as_str()));
            assert_eq!(server_stats.result_rows, Some(1));
        }
        other => panic!("expected Found, got {other:?}"),
    }
}
