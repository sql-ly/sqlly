//! Microsoft Fabric Run Operations, Spark/Livy stderr failure triage, and
//! SQL Analytics Endpoint metadata lag detection.
//!
//! Builds exact Fabric REST request plans (with dry-run summaries and safety
//! classifications) without sending network traffic directly.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::refresh::{RefreshTable, request_body as refresh_request_body};
use crate::rest::{FABRIC_API_BASE, encode_path_segment};

const POWERBI_API_BASE: &str = "https://api.powerbi.com/v1.0/myorg";

/// Operational risk classification for a planned Fabric run action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunSafetyLevel {
    /// Non-destructive metadata or read-adjacent refresh.
    Low,
    /// Triggers compute or modifies an in-flight execution.
    Medium,
    /// Cancels active work or triggers a full semantic model reload.
    High,
}

impl RunSafetyLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }
}

/// A schema-qualified table target for SQL Analytics Endpoint metadata refresh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlEndpointTableRef {
    pub schema: String,
    pub name: String,
}

/// Supported Fabric run operations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RunOperationRequest {
    TriggerPipeline {
        workspace_id: String,
        pipeline_id: String,
        parameters: BTreeMap<String, Value>,
    },
    TriggerNotebook {
        workspace_id: String,
        notebook_id: String,
        parameters: BTreeMap<String, Value>,
    },
    RefreshSemanticModel {
        workspace_id: String,
        model_id: String,
        refresh_type: String,
        commit_mode: Option<String>,
        tables: Vec<String>,
    },
    CancelJob {
        workspace_id: String,
        item_id: String,
        job_instance_id: String,
    },
    RetryJob {
        workspace_id: String,
        item_id: String,
        job_type: String,
        execution_data: Option<Value>,
    },
    RefreshSqlEndpointMetadata {
        workspace_id: String,
        sql_endpoint_id: String,
        tables: Vec<SqlEndpointTableRef>,
    },
}

/// Materialized REST plan for a Fabric run operation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunOperationPlan {
    pub operation: String,
    pub method: String,
    pub url: String,
    pub body: Option<Value>,
    pub dry_run_summary: String,
    pub safety_level: RunSafetyLevel,
    pub warnings: Vec<String>,
}

/// Build the exact Fabric REST URL, HTTP method, JSON payload, dry-run summary,
/// and safety level for a [`RunOperationRequest`].
pub fn plan_run_operation(req: &RunOperationRequest) -> RunOperationPlan {
    match req {
        RunOperationRequest::TriggerPipeline {
            workspace_id,
            pipeline_id,
            parameters,
        } => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/items/{}/jobs/instances?jobType=Pipeline",
                encode_path_segment(workspace_id),
                encode_path_segment(pipeline_id),
            );
            let body = if parameters.is_empty() {
                None
            } else {
                Some(json!({ "executionData": { "parameters": parameters } }))
            };
            RunOperationPlan {
                operation: "TriggerPipeline".into(),
                method: "POST".into(),
                url,
                body,
                dry_run_summary: format!(
                    "Trigger Data Pipeline `{pipeline_id}` in workspace `{workspace_id}` with {} parameter(s).",
                    parameters.len()
                ),
                safety_level: RunSafetyLevel::Medium,
                warnings: Vec::new(),
            }
        }
        RunOperationRequest::TriggerNotebook {
            workspace_id,
            notebook_id,
            parameters,
        } => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/items/{}/jobs/instances?jobType=RunNotebook",
                encode_path_segment(workspace_id),
                encode_path_segment(notebook_id),
            );
            let body = if parameters.is_empty() {
                None
            } else {
                let formatted: serde_json::Map<String, Value> = parameters
                    .iter()
                    .map(|(k, v)| (k.clone(), json!({ "value": v })))
                    .collect();
                Some(json!({ "executionData": { "parameters": formatted } }))
            };
            RunOperationPlan {
                operation: "TriggerNotebook".into(),
                method: "POST".into(),
                url,
                body,
                dry_run_summary: format!(
                    "Trigger Notebook `{notebook_id}` in workspace `{workspace_id}` with {} parameter(s).",
                    parameters.len()
                ),
                safety_level: RunSafetyLevel::Medium,
                warnings: Vec::new(),
            }
        }
        RunOperationRequest::RefreshSemanticModel {
            workspace_id,
            model_id,
            refresh_type,
            commit_mode,
            tables,
        } => {
            let url = format!(
                "{POWERBI_API_BASE}/groups/{}/datasets/{}/refreshes",
                encode_path_segment(workspace_id),
                encode_path_segment(model_id),
            );
            let mut payload = serde_json::Map::new();
            payload.insert("type".into(), json!(refresh_type));
            if let Some(mode) = commit_mode.as_deref().filter(|s| !s.trim().is_empty()) {
                payload.insert("commitMode".into(), json!(mode));
            }
            if !tables.is_empty() {
                let objects: Vec<Value> = tables.iter().map(|t| json!({ "table": t })).collect();
                payload.insert("objects".into(), Value::Array(objects));
            }
            let is_full = refresh_type.eq_ignore_ascii_case("full") && tables.is_empty();
            let mut warnings = Vec::new();
            if is_full {
                warnings.push(
                    "Full semantic model refresh with no table filter can spike capacity CU and memory.".into(),
                );
            }
            RunOperationPlan {
                operation: "RefreshSemanticModel".into(),
                method: "POST".into(),
                url,
                body: Some(Value::Object(payload)),
                dry_run_summary: format!(
                    "Refresh Semantic Model `{model_id}` in workspace `{workspace_id}` (type={refresh_type}, tables={}).",
                    if tables.is_empty() {
                        "all".to_string()
                    } else {
                        tables.join(", ")
                    }
                ),
                safety_level: if is_full {
                    RunSafetyLevel::High
                } else {
                    RunSafetyLevel::Medium
                },
                warnings,
            }
        }
        RunOperationRequest::CancelJob {
            workspace_id,
            item_id,
            job_instance_id,
        } => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/items/{}/jobs/instances/{}/cancel",
                encode_path_segment(workspace_id),
                encode_path_segment(item_id),
                encode_path_segment(job_instance_id),
            );
            RunOperationPlan {
                operation: "CancelJob".into(),
                method: "POST".into(),
                url,
                body: None,
                dry_run_summary: format!(
                    "Cancel running job instance `{job_instance_id}` on item `{item_id}` in workspace `{workspace_id}`."
                ),
                safety_level: RunSafetyLevel::High,
                warnings: vec![
                    "Cancelling an in-flight job may leave downstream pipeline steps incomplete."
                        .into(),
                ],
            }
        }
        RunOperationRequest::RetryJob {
            workspace_id,
            item_id,
            job_type,
            execution_data,
        } => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/items/{}/jobs/instances?jobType={}",
                encode_path_segment(workspace_id),
                encode_path_segment(item_id),
                encode_path_segment(job_type),
            );
            let body = execution_data
                .as_ref()
                .map(|ed| json!({ "executionData": ed }));
            RunOperationPlan {
                operation: "RetryJob".into(),
                method: "POST".into(),
                url,
                body,
                dry_run_summary: format!(
                    "Retry `{job_type}` job on item `{item_id}` in workspace `{workspace_id}`."
                ),
                safety_level: RunSafetyLevel::Medium,
                warnings: Vec::new(),
            }
        }
        RunOperationRequest::RefreshSqlEndpointMetadata {
            workspace_id,
            sql_endpoint_id,
            tables,
        } => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/sqlEndpoints/{}/refreshMetadata",
                encode_path_segment(workspace_id),
                encode_path_segment(sql_endpoint_id),
            );
            let refresh_tables: Vec<RefreshTable> = tables
                .iter()
                .map(|t| RefreshTable {
                    schema: t.schema.clone(),
                    name: t.name.clone(),
                })
                .collect();
            let body_str = refresh_request_body(&refresh_tables);
            let body: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
            RunOperationPlan {
                operation: "RefreshSqlEndpointMetadata".into(),
                method: "POST".into(),
                url,
                body: Some(body),
                dry_run_summary: format!(
                    "Sync SQL Analytics Endpoint `{sql_endpoint_id}` metadata in workspace `{workspace_id}` ({} table filter(s)).",
                    tables.len()
                ),
                safety_level: RunSafetyLevel::Low,
                warnings: Vec::new(),
            }
        }
    }
}

/// Root-cause categories recognized from Spark / Livy driver stderr logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SparkFailureCategory {
    OutOfMemory,
    DeltaConcurrencyConflict,
    DeltaProtocolMismatch,
    OneLakeAuthFailure,
    MissingPythonDependency,
    SchemaMismatch,
    ShuffleFetchFailure,
    ExecutionTimeout,
    Unknown,
}

impl SparkFailureCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::OutOfMemory => "Out of Memory / GC Overhead",
            Self::DeltaConcurrencyConflict => "Delta Concurrent Append / Write Conflict",
            Self::DeltaProtocolMismatch => "Delta Protocol Version Mismatch",
            Self::OneLakeAuthFailure => "OneLake Authentication / Authorization Failure",
            Self::MissingPythonDependency => "Missing Python Package / Module",
            Self::SchemaMismatch => "Delta / Spark Schema Mismatch",
            Self::ShuffleFetchFailure => "Spark Shuffle Fetch Failure",
            Self::ExecutionTimeout => "Spark / Livy Execution Timeout",
            Self::Unknown => "Unclassified Spark Failure",
        }
    }
}

/// Confidence level of the stderr diagnosis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosisConfidence {
    High,
    Medium,
    Low,
}

/// Structured diagnosis produced from Spark / Livy stderr output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparkFailureDiagnosis {
    pub category: SparkFailureCategory,
    pub confidence: DiagnosisConfidence,
    pub summary: String,
    pub matched_lines: Vec<String>,
    pub remediation_steps: Vec<String>,
}

struct FailureRule {
    category: SparkFailureCategory,
    confidence: DiagnosisConfidence,
    patterns: &'static [&'static str],
    summary: &'static str,
    remediation: &'static [&'static str],
}

const SPARK_RULES: &[FailureRule] = &[
    FailureRule {
        category: SparkFailureCategory::OutOfMemory,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "java.lang.outofmemoryerror",
            "gc overhead limit exceeded",
            "container killed by yarn for exceeding memory limits",
            "spark.driver.memory",
            "exit code: 137",
            "memoryerror",
        ],
        summary: "Spark driver or executor exhausted available JVM/container memory.",
        remediation: &[
            "Avoid `.collect()` / `.toPandas()` on large DataFrames on the driver.",
            "Increase executor/driver memory or switch to a larger Fabric Spark node size.",
            "Repartition skewed joins and enable Adaptive Query Execution (AQE).",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::DeltaConcurrencyConflict,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "concurrentappendexception",
            "concurrentdeleteaddedexception",
            "concurrentmodificationexception",
            "metadatachangedexception",
            "protocolchangedexception",
        ],
        summary: "Two writers modified the same Delta table partitions concurrently.",
        remediation: &[
            "Stagger overlapping notebooks/pipelines writing to the same Delta table.",
            "Partition writes cleanly by non-overlapping keys (e.g. ingestion date).",
            "Add bounded retry with exponential backoff around Delta MERGE/OVERWRITE.",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::DeltaProtocolMismatch,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "unsupported delta table protocol",
            "minreaderversion",
            "minwriterversion",
            "invalidprotocolversionexception",
            "table features are not supported",
        ],
        summary: "Delta table protocol version or table feature is incompatible with this Spark runtime.",
        remediation: &[
            "Upgrade the Fabric Environment Spark runtime to match the table's minReaderVersion/minWriterVersion.",
            "Check whether Deletion Vectors, Column Mapping, or Liquid Clustering were enabled by a newer writer.",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::OneLakeAuthFailure,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "statuscode=403",
            "statuscode=401",
            "authorizationpermissionmismatch",
            "accesscontrolexception",
            "this request is not authorized to perform this operation",
            "expiredtoken",
        ],
        summary: "OneLake storage rejected the Spark session credentials (HTTP 401/403).",
        remediation: &[
            "Verify workspace role (Contributor+) and OneLake Data Access Roles for the executing identity.",
            "If reading through a Shortcut, confirm the target ADLS/S3/GCS connection credential has not expired.",
            "Re-authenticate or verify Service Principal API access in Fabric Tenant Settings.",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::MissingPythonDependency,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "modulenotfounderror",
            "no module named",
            "importerror:",
            "could not find a version that satisfies the requirement",
        ],
        summary: "A required Python library is missing from the Fabric Environment or failed PyPI resolution.",
        remediation: &[
            "Pin the package in the attached Fabric Environment (Public or Custom libraries) and publish the environment.",
            "Avoid unpinned `%pip install` in production notebooks; verify wheel compatibility with the Python version.",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::SchemaMismatch,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "analysisexception: a schema mismatch detected",
            "failed to merge fields",
            "cannot up cast",
            "deltaanalysisexception",
            "schema mismatch",
        ],
        summary: "Incoming DataFrame schema does not match the target Delta table schema.",
        remediation: &[
            "Explicitly cast columns to the target Delta schema before writing.",
            "Enable `mergeSchema` only when additive schema evolution is intentional.",
            "Inspect recent upstream schema drift before retrying the write.",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::ShuffleFetchFailure,
        confidence: DiagnosisConfidence::High,
        patterns: &[
            "fetchfailedexception",
            "failed to connect to",
            "executorlostfailure",
            "metadatafetchfailedexception",
        ],
        summary: "Spark lost an executor or failed to fetch shuffle blocks during a wide transformation.",
        remediation: &[
            "Mitigate data skew (salting or AQE skew join handling) so one executor does not saturate disk/memory.",
            "Increase `spark.sql.shuffle.partitions` for large shuffles or enable dynamic allocation headroom.",
        ],
    },
    FailureRule {
        category: SparkFailureCategory::ExecutionTimeout,
        confidence: DiagnosisConfidence::Medium,
        patterns: &[
            "sockettimeoutexception",
            "read timed out",
            "session timed out",
            "livy session has failed",
            "execution timed out",
        ],
        summary: "Spark or Livy session timed out waiting for compute or an external service.",
        remediation: &[
            "Check Fabric capacity throttling windows during the run timestamp.",
            "Increase the pipeline activity or Livy session timeout and break monolithic notebooks into smaller stages.",
        ],
    },
];

/// Classify Spark/Livy driver `stderr` into a structured failure diagnosis.
pub fn classify_spark_stderr(stderr: &str) -> SparkFailureDiagnosis {
    let lines: Vec<&str> = stderr.lines().collect();
    for rule in SPARK_RULES {
        let matched: Vec<String> = lines
            .iter()
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                rule.patterns.iter().any(|p| lower.contains(p))
            })
            .take(5)
            .map(|l| l.trim().to_string())
            .collect();

        if !matched.is_empty() {
            return SparkFailureDiagnosis {
                category: rule.category,
                confidence: rule.confidence,
                summary: rule.summary.to_string(),
                matched_lines: matched,
                remediation_steps: rule.remediation.iter().map(|s| (*s).to_string()).collect(),
            };
        }
    }

    let sample_lines: Vec<String> = lines
        .iter()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .map(|l| l.trim().to_string())
        .collect();

    SparkFailureDiagnosis {
        category: SparkFailureCategory::Unknown,
        confidence: DiagnosisConfidence::Low,
        summary: "No known Spark/Livy error signature matched; inspect the tail of driver stderr."
            .into(),
        matched_lines: sample_lines,
        remediation_steps: vec![
            "Review the full Livy driver and executor logs in Fabric Monitoring Hub.".into(),
            "Correlate the failure timestamp with Capacity Metrics throttling windows.".into(),
        ],
    }
}

/// Input comparing a Lakehouse Delta table's latest commit against its SQL
/// Analytics Endpoint's last metadata sync timestamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlEndpointSyncInput {
    pub workspace_id: String,
    pub lakehouse_id: String,
    pub sql_endpoint_id: String,
    pub schema_name: Option<String>,
    pub table_name: String,
    pub delta_commit_version: u64,
    pub delta_commit_utc: DateTime<Utc>,
    pub sql_endpoint_last_sync_utc: Option<DateTime<Utc>>,
    /// Maximum acceptable metadata sync lag in seconds before flagging stale.
    pub max_acceptable_lag_secs: i64,
}

/// Result of checking SQL Analytics Endpoint metadata lag against Delta log commits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SqlEndpointSyncCheck {
    pub table_name: String,
    pub delta_commit_version: u64,
    pub delta_commit_utc: DateTime<Utc>,
    pub sql_endpoint_last_sync_utc: Option<DateTime<Utc>>,
    pub lag_secs: Option<i64>,
    pub is_stale: bool,
    pub detail: String,
    pub refresh_plan: Option<RunOperationPlan>,
}

/// Compare Delta commit timestamp vs. SQL Analytics Endpoint last sync timestamp
/// and emit a targeted `RefreshSqlEndpointMetadata` REST plan when stale.
pub fn check_sql_endpoint_sync(input: &SqlEndpointSyncInput) -> SqlEndpointSyncCheck {
    let schema = input
        .schema_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("dbo")
        .to_string();

    let (lag_secs, is_stale, detail) = match input.sql_endpoint_last_sync_utc {
        None => (
            None,
            true,
            format!(
                "SQL Analytics Endpoint has never synced table `{schema}.{}` (Delta v{} committed at {}).",
                input.table_name,
                input.delta_commit_version,
                input.delta_commit_utc.to_rfc3339()
            ),
        ),
        Some(sync_utc) => {
            let lag = (input.delta_commit_utc - sync_utc).num_seconds();
            if lag > input.max_acceptable_lag_secs {
                (
                    Some(lag),
                    true,
                    format!(
                        "SQL Analytics Endpoint metadata lags Delta v{} by {}s (threshold {}s).",
                        input.delta_commit_version, lag, input.max_acceptable_lag_secs
                    ),
                )
            } else {
                (
                    Some(lag.max(0)),
                    false,
                    format!(
                        "SQL Analytics Endpoint metadata is up to date with Delta v{} (lag {}s <= {}s).",
                        input.delta_commit_version,
                        lag.max(0),
                        input.max_acceptable_lag_secs
                    ),
                )
            }
        }
    };

    let refresh_plan = if is_stale {
        Some(plan_run_operation(
            &RunOperationRequest::RefreshSqlEndpointMetadata {
                workspace_id: input.workspace_id.clone(),
                sql_endpoint_id: input.sql_endpoint_id.clone(),
                tables: vec![SqlEndpointTableRef {
                    schema,
                    name: input.table_name.clone(),
                }],
            },
        ))
    } else {
        None
    };

    SqlEndpointSyncCheck {
        table_name: input.table_name.clone(),
        delta_commit_version: input.delta_commit_version,
        delta_commit_utc: input.delta_commit_utc,
        sql_endpoint_last_sync_utc: input.sql_endpoint_last_sync_utc,
        lag_secs,
        is_stale,
        detail,
        refresh_plan,
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn plans_all_run_operations_with_exact_fabric_urls() {
        let mut params = BTreeMap::new();
        params.insert("run_date".into(), json!("2026-06-15"));

        let pipe = plan_run_operation(&RunOperationRequest::TriggerPipeline {
            workspace_id: "ws-1".into(),
            pipeline_id: "pl-1".into(),
            parameters: params.clone(),
        });
        assert_eq!(pipe.method, "POST");
        assert!(
            pipe.url
                .ends_with("/workspaces/ws-1/items/pl-1/jobs/instances?jobType=Pipeline")
        );
        assert_eq!(pipe.safety_level, RunSafetyLevel::Medium);

        let nb = plan_run_operation(&RunOperationRequest::TriggerNotebook {
            workspace_id: "ws-1".into(),
            notebook_id: "nb-1".into(),
            parameters: params,
        });
        assert!(
            nb.url
                .ends_with("/workspaces/ws-1/items/nb-1/jobs/instances?jobType=RunNotebook")
        );

        let sm = plan_run_operation(&RunOperationRequest::RefreshSemanticModel {
            workspace_id: "ws-1".into(),
            model_id: "sm-1".into(),
            refresh_type: "full".into(),
            commit_mode: Some("transactional".into()),
            tables: vec![],
        });
        assert_eq!(
            sm.url,
            "https://api.powerbi.com/v1.0/myorg/groups/ws-1/datasets/sm-1/refreshes"
        );
        assert_eq!(sm.safety_level, RunSafetyLevel::High);
        assert!(!sm.warnings.is_empty());

        let cancel = plan_run_operation(&RunOperationRequest::CancelJob {
            workspace_id: "ws-1".into(),
            item_id: "nb-1".into(),
            job_instance_id: "job-99".into(),
        });
        assert!(
            cancel
                .url
                .ends_with("/workspaces/ws-1/items/nb-1/jobs/instances/job-99/cancel")
        );
        assert_eq!(cancel.safety_level, RunSafetyLevel::High);

        let retry = plan_run_operation(&RunOperationRequest::RetryJob {
            workspace_id: "ws-1".into(),
            item_id: "nb-1".into(),
            job_type: "RunNotebook".into(),
            execution_data: Some(json!({ "retry": true })),
        });
        assert!(
            retry
                .url
                .ends_with("/workspaces/ws-1/items/nb-1/jobs/instances?jobType=RunNotebook")
        );
    }

    #[test]
    fn classifies_all_major_spark_stderr_signatures() {
        let cases = [
            (
                "Exception in thread main java.lang.OutOfMemoryError: GC overhead limit exceeded",
                SparkFailureCategory::OutOfMemory,
            ),
            (
                "io.delta.exceptions.ConcurrentAppendException: Files were added to partition",
                SparkFailureCategory::DeltaConcurrencyConflict,
            ),
            (
                "Unsupported Delta table protocol version: minReaderVersion=3",
                SparkFailureCategory::DeltaProtocolMismatch,
            ),
            (
                "Operation failed: AuthorizationPermissionMismatch, StatusCode=403",
                SparkFailureCategory::OneLakeAuthFailure,
            ),
            (
                "ModuleNotFoundError: No module named 'great_expectations'",
                SparkFailureCategory::MissingPythonDependency,
            ),
            (
                "AnalysisException: A schema mismatch detected when writing to the Delta table",
                SparkFailureCategory::SchemaMismatch,
            ),
            (
                "org.apache.spark.shuffle.FetchFailedException: Failed to connect to executor",
                SparkFailureCategory::ShuffleFetchFailure,
            ),
            (
                "java.net.SocketTimeoutException: Read timed out",
                SparkFailureCategory::ExecutionTimeout,
            ),
            (
                "Some completely novel custom assertion error",
                SparkFailureCategory::Unknown,
            ),
        ];

        for (stderr, expected) in cases {
            let diag = classify_spark_stderr(stderr);
            assert_eq!(diag.category, expected, "failed for stderr: {stderr}");
            assert!(!diag.remediation_steps.is_empty());
        }
    }

    #[test]
    fn sql_endpoint_sync_check_flags_lag_and_emits_refresh_plan() {
        let commit = Utc.with_ymd_and_hms(2026, 6, 15, 12, 30, 0).unwrap();
        let old_sync = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();

        let stale = check_sql_endpoint_sync(&SqlEndpointSyncInput {
            workspace_id: "ws-prod".into(),
            lakehouse_id: "lh-1".into(),
            sql_endpoint_id: "ep-1".into(),
            schema_name: Some("gold".into()),
            table_name: "fact_orders".into(),
            delta_commit_version: 42,
            delta_commit_utc: commit,
            sql_endpoint_last_sync_utc: Some(old_sync),
            max_acceptable_lag_secs: 300,
        });
        assert!(stale.is_stale);
        assert_eq!(stale.lag_secs, Some(1800));
        let plan = stale.refresh_plan.expect("expected refresh plan");
        assert!(
            plan.url
                .ends_with("/workspaces/ws-prod/sqlEndpoints/ep-1/refreshMetadata")
        );
        assert_eq!(plan.safety_level, RunSafetyLevel::Low);

        let fresh = check_sql_endpoint_sync(&SqlEndpointSyncInput {
            workspace_id: "ws-prod".into(),
            lakehouse_id: "lh-1".into(),
            sql_endpoint_id: "ep-1".into(),
            schema_name: None,
            table_name: "fact_orders".into(),
            delta_commit_version: 42,
            delta_commit_utc: commit,
            sql_endpoint_last_sync_utc: Some(commit),
            max_acceptable_lag_secs: 300,
        });
        assert!(!fresh.is_stale);
        assert!(fresh.refresh_plan.is_none());
    }
}
