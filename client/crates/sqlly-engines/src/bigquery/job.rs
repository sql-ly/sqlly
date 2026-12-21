//! Reading `Job` resources: state, errors, statistics and dry runs. Pure.

use serde_json::Value;
use sqlly_core::ServerStatistics;

use super::api::{ApiError, SqlPosition};
use super::decode::{DecodeError, Field, schema_fields};
use super::request::JobRef;

/// An int64 the API sends as a string (or, leniently, as a number). `None`
/// when it is missing or unreadable, never zero.
pub fn int(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// BI Engine acceleration metadata reported on `statistics.query.biEngineStatistics`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiEngineStats {
    pub mode: Option<String>,
    pub acceleration_mode: Option<String>,
    /// `(code, message)` pairs explaining why BI Engine was partial or disabled.
    pub reasons: Vec<(String, String)>,
}

impl BiEngineStats {
    fn summary_label(&self) -> Option<String> {
        let mode = self.mode.as_deref().or(self.acceleration_mode.as_deref())?;
        let codes: Vec<&str> = self
            .reasons
            .iter()
            .filter_map(|(code, _)| (!code.is_empty()).then_some(code.as_str()))
            .collect();
        if codes.is_empty() {
            Some(format!("BI Engine ({mode})"))
        } else {
            Some(format!("BI Engine ({mode}: {})", codes.join(", ")))
        }
    }
}

/// A `Job` resource, as `jobs.insert`, `jobs.get` and `jobs.list` return it.
#[derive(Debug, Clone)]
pub struct Job(pub Value);

/// How a finished statement's outcome is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Rows are fetched with `getQueryResults`.
    Rows,
    /// Each statement ran as a child job.
    Script,
    /// No rows: the affected-row count, where one is reported.
    Affected(u64),
}

impl Job {
    /// The job's own reference; what it does not say is taken from `sent`.
    pub fn reference(&self, sent: &JobRef) -> JobRef {
        let reference = &self.0["jobReference"];
        JobRef {
            project: text(&reference["projectId"]).unwrap_or_else(|| sent.project.clone()),
            job_id: text(&reference["jobId"]).unwrap_or_else(|| sent.job_id.clone()),
            location: text(&reference["location"]).or_else(|| sent.location.clone()),
        }
    }

    pub fn is_job(&self) -> bool {
        self.0["jobReference"]["jobId"].is_string() && self.0["status"]["state"].is_string()
    }

    pub fn is_done(&self) -> bool {
        self.0["status"]["state"].as_str() == Some("DONE")
    }

    /// Why the job failed. `status.errors` alone does not mean failure.
    pub fn failure(&self) -> Option<ApiError> {
        ApiError::from_proto(&self.0["status"]["errorResult"])
    }

    /// Non-fatal problems of a job that succeeded.
    pub fn warnings(&self) -> Vec<String> {
        if self.failure().is_some() {
            return Vec::new();
        }
        self.0["status"]["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(ApiError::from_proto)
            .map(|error| error.message)
            .collect()
    }

    pub fn statement_type(&self) -> Option<String> {
        text(&self.0["statistics"]["query"]["statementType"])
    }

    /// BigQuery session id returned on `statistics.sessionInfo.sessionId`, if any.
    pub fn session_id(&self) -> Option<String> {
        text(&self.0["statistics"]["sessionInfo"]["sessionId"])
    }

    /// BI Engine acceleration details, when BigQuery returned `biEngineStatistics`.
    pub fn bi_engine_statistics(&self) -> Option<BiEngineStats> {
        let query = &self.0["statistics"]["query"];
        let bi = if query["biEngineStatistics"].is_object() {
            &query["biEngineStatistics"]
        } else if self.0["statistics"]["biEngineStatistics"].is_object() {
            &self.0["statistics"]["biEngineStatistics"]
        } else {
            return None;
        };
        let mode = text(&bi["biEngineMode"]);
        let acceleration_mode = text(&bi["accelerationMode"]);
        let reasons: Vec<(String, String)> = bi["biEngineReasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|reason| {
                let code = text(&reason["code"]).unwrap_or_default();
                let message = text(&reason["message"]).unwrap_or_default();
                if code.is_empty() && message.is_empty() {
                    None
                } else {
                    Some((code, message))
                }
            })
            .collect();
        if mode.is_none() && acceleration_mode.is_none() && reasons.is_empty() {
            return None;
        }
        Some(BiEngineStats {
            mode,
            acceleration_mode,
            reasons,
        })
    }

    /// Whether a script child only evaluated an expression (an `IF`
    /// condition, a `SET` value), which the user did not write as a query.
    pub fn is_expression(&self) -> bool {
        self.0["statistics"]["scriptStatistics"]["evaluationKind"].as_str() == Some("EXPRESSION")
    }

    pub fn outcome(&self) -> Outcome {
        let Some(kind) = self.statement_type() else {
            return Outcome::Rows;
        };
        if kind == "SCRIPT" {
            return Outcome::Script;
        }
        let verb = kind.split('_').next().unwrap_or_default();
        if matches!(
            verb,
            "INSERT"
                | "UPDATE"
                | "DELETE"
                | "MERGE"
                | "TRUNCATE"
                | "CREATE"
                | "DROP"
                | "ALTER"
                | "UNDROP"
                | "GRANT"
                | "REVOKE"
                | "EXPORT"
                | "LOAD"
                | "ASSERT"
                | "BEGIN"
                | "COMMIT"
                | "ROLLBACK"
        ) {
            let affected = int(&self.0["statistics"]["query"]["numDmlAffectedRows"]);
            return Outcome::Affected(affected.unwrap_or(0));
        }
        Outcome::Rows
    }

    /// What the server reported about the run. Missing numbers stay `None`.
    pub fn statistics(&self) -> ServerStatistics {
        let all = &self.0["statistics"];
        let query = &all["query"];
        let span = |from: &Value, to: &Value| Some(int(to)?.checked_sub(int(from)?)? as f64);
        let stages = query["queryPlan"].as_array();
        let spilled = stages.and_then(|stages| {
            let spills: Vec<u64> = stages
                .iter()
                .filter_map(|stage| int(&stage["shuffleOutputBytesSpilled"]))
                .collect();
            (!spills.is_empty()).then(|| spills.iter().sum())
        });
        let reservation = text(&all["reservation_id"]);
        let bi_label = self
            .bi_engine_statistics()
            .and_then(|bi| bi.summary_label());
        let compute_name = match (reservation, bi_label) {
            (Some(res), Some(bi)) => Some(format!("{res} ({bi})")),
            (Some(res), None) => Some(res),
            (None, Some(bi)) => Some(bi),
            (None, None) => None,
        };
        ServerStatistics {
            request_id: text(&self.0["jobReference"]["jobId"]),
            server_duration_ms: span(&all["startTime"], &all["endTime"]),
            queued_ms: span(&all["creationTime"], &all["startTime"]),
            bytes_scanned: int(&query["totalBytesProcessed"])
                .or_else(|| int(&all["totalBytesProcessed"])),
            bytes_billed: int(&query["totalBytesBilled"]),
            slot_ms: int(&query["totalSlotMs"]).or_else(|| int(&all["totalSlotMs"])),
            cache_hit: query["cacheHit"].as_bool(),
            partitions_scanned: int(&query["totalPartitionsProcessed"]),
            bytes_spilled: spilled,
            rows_written: int(&query["numDmlAffectedRows"]),
            compute_name,
            statement_type: self.statement_type(),
            raw_json: if all.is_object() {
                all.to_string()
            } else {
                String::new()
            },
            ..ServerStatistics::default()
        }
    }
}

/// How far a dry run's byte count can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accuracy {
    Precise,
    /// The query reads at least this much.
    LowerBound,
    /// The query reads at most this much.
    UpperBound,
    Unknown,
}

/// `project.dataset.name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRef {
    pub project: String,
    pub dataset: String,
    pub name: String,
}

/// What the server says is wrong with a query, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryProblem {
    pub message: String,
    pub reason: String,
    pub position: Option<SqlPosition>,
}

impl From<ApiError> for QueryProblem {
    fn from(error: ApiError) -> Self {
        Self {
            position: error.position(),
            message: error.message,
            reason: error.reason,
        }
    }
}

/// A dry run's answer. Nothing ran and nothing was billed.
#[derive(Debug, Clone, PartialEq)]
pub struct DryRun {
    /// An estimate, to be read with `accuracy`. `None` when not reported.
    /// The service reports 0 for a table with row-level security, so 0 with
    /// referenced tables does not mean free.
    pub bytes_processed: Option<u64>,
    pub accuracy: Accuracy,
    pub statement_type: Option<String>,
    pub referenced_tables: Vec<ObjectRef>,
    pub referenced_routines: Vec<ObjectRef>,
    pub schema: Vec<Field>,
    /// Names of query parameters the text uses without values.
    pub undeclared_parameters: Vec<String>,
    pub location: Option<String>,
    pub error: Option<QueryProblem>,
}

impl DryRun {
    pub fn failed(error: ApiError) -> Self {
        Self {
            bytes_processed: None,
            accuracy: Accuracy::Unknown,
            statement_type: None,
            referenced_tables: Vec::new(),
            referenced_routines: Vec::new(),
            schema: Vec::new(),
            undeclared_parameters: Vec::new(),
            location: None,
            error: Some(error.into()),
        }
    }

    pub fn from_job(job: &Job) -> Result<Self, DecodeError> {
        let query = &job.0["statistics"]["query"];
        if !query.is_object() && job.failure().is_none() {
            return Err(DecodeError("the dry run has no statistics".to_string()));
        }
        let references = |list: &Value, name: &str| {
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    Some(ObjectRef {
                        project: text(&item["projectId"])?,
                        dataset: text(&item["datasetId"])?,
                        name: text(&item[name])?,
                    })
                })
                .collect()
        };
        Ok(Self {
            bytes_processed: int(&query["totalBytesProcessed"])
                .or_else(|| int(&job.0["statistics"]["totalBytesProcessed"])),
            accuracy: match query["totalBytesProcessedAccuracy"].as_str() {
                Some("PRECISE") => Accuracy::Precise,
                Some("LOWER_BOUND") => Accuracy::LowerBound,
                Some("UPPER_BOUND") => Accuracy::UpperBound,
                _ => Accuracy::Unknown,
            },
            statement_type: job.statement_type(),
            referenced_tables: references(&query["referencedTables"], "tableId"),
            referenced_routines: references(&query["referencedRoutines"], "routineId"),
            schema: schema_fields(&query["schema"])?,
            undeclared_parameters: query["undeclaredQueryParameters"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| text(&p["name"]).unwrap_or_else(|| "?".to_string()))
                .collect(),
            location: text(&job.0["jobReference"]["location"]),
            error: job.failure().map(Into::into),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unreported_numbers_are_none_not_zero() {
        let stats = Job(json!({ "statistics": { "query": {} } })).statistics();
        assert_eq!(stats.bytes_billed, None);
        assert_eq!(stats.slot_ms, None);
        assert_eq!(stats.cache_hit, None);
        assert_eq!(stats.queued_ms, None);
        assert_eq!(stats.bytes_spilled, None);
        assert_eq!(int(&json!("x")), None);
        assert_eq!(int(&json!("-1")), None);
    }

    #[test]
    fn statistics_come_from_the_finished_job() {
        let stats = Job(json!({
            "jobReference": { "jobId": "sqlly_1" },
            "statistics": {
                "creationTime": "1000", "startTime": "1250", "endTime": "2250",
                "query": {
                    "totalBytesProcessed": "5000", "totalBytesBilled": "10485760",
                    "totalSlotMs": "42", "cacheHit": false, "statementType": "SELECT",
                    "totalPartitionsProcessed": "3",
                    "queryPlan": [
                        { "shuffleOutputBytesSpilled": "7" },
                        { "shuffleOutputBytesSpilled": "5" },
                        {}
                    ]
                }
            }
        }))
        .statistics();
        assert_eq!(stats.request_id.as_deref(), Some("sqlly_1"));
        assert_eq!(stats.queued_ms, Some(250.0));
        assert_eq!(stats.server_duration_ms, Some(1000.0));
        assert_eq!(stats.bytes_scanned, Some(5000));
        assert_eq!(stats.bytes_billed, Some(10_485_760));
        assert_eq!(stats.slot_ms, Some(42));
        assert_eq!(stats.cache_hit, Some(false));
        assert_eq!(stats.partitions_scanned, Some(3));
        assert_eq!(stats.partitions_total, None);
        assert_eq!(stats.bytes_spilled, Some(12));
        assert!(stats.raw_json.contains("queryPlan"));
    }

    #[test]
    fn bi_engine_statistics_are_captured_in_compute_name_and_raw_json() {
        let job = Job(json!({
            "jobReference": { "jobId": "sqlly_bi" },
            "statistics": {
                "reservation_id": "projects/p/locations/US/reservations/bi",
                "query": {
                    "statementType": "SELECT",
                    "biEngineStatistics": {
                        "biEngineMode": "PARTIAL",
                        "biEngineReasons": [
                            { "code": "INPUT_TOO_LARGE", "message": "Table exceeds BI Engine capacity" }
                        ]
                    }
                }
            }
        }));
        let bi = job.bi_engine_statistics().unwrap();
        assert_eq!(bi.mode.as_deref(), Some("PARTIAL"));
        assert_eq!(bi.reasons.len(), 1);
        assert_eq!(bi.reasons[0].0, "INPUT_TOO_LARGE");

        let stats = job.statistics();
        assert_eq!(
            stats.compute_name.as_deref(),
            Some("projects/p/locations/US/reservations/bi (BI Engine (PARTIAL: INPUT_TOO_LARGE))")
        );
        assert!(stats.raw_json.contains("biEngineStatistics"));
        assert!(stats.raw_json.contains("INPUT_TOO_LARGE"));
    }

    #[test]
    fn errors_without_an_error_result_are_warnings() {
        let warned = Job(json!({ "status": {
            "state": "DONE", "errors": [{ "reason": "x", "message": "careful" }]
        } }));
        assert!(warned.failure().is_none());
        assert_eq!(warned.warnings(), ["careful"]);
        let failed = Job(json!({ "status": {
            "state": "DONE",
            "errorResult": { "reason": "invalidQuery", "message": "bad at [2:3]" },
            "errors": [{ "message": "bad at [2:3]" }]
        } }));
        assert_eq!(
            failed.failure().unwrap().position(),
            Some(SqlPosition { line: 2, column: 3 })
        );
        assert!(failed.warnings().is_empty());
    }

    #[test]
    fn statement_types_decide_how_a_result_is_shown() {
        let outcome = |kind: &str| {
            Job(json!({ "statistics": { "query": {
                "statementType": kind, "numDmlAffectedRows": "3"
            } } }))
            .outcome()
        };
        assert_eq!(outcome("SELECT"), Outcome::Rows);
        assert_eq!(outcome("SCRIPT"), Outcome::Script);
        assert_eq!(outcome("MERGE"), Outcome::Affected(3));
        assert_eq!(outcome("CREATE_TABLE_AS_SELECT"), Outcome::Affected(3));
        assert_eq!(outcome("SOMETHING_NEW"), Outcome::Rows);
    }

    #[test]
    fn a_dry_run_reports_size_accuracy_and_lineage() {
        let dry = DryRun::from_job(&Job(json!({
            "jobReference": { "projectId": "p", "location": "EU" },
            "status": { "state": "DONE" },
            "statistics": { "query": {
                "totalBytesProcessed": "123", "totalBytesProcessedAccuracy": "UPPER_BOUND",
                "statementType": "SELECT",
                "referencedTables": [{ "projectId": "p", "datasetId": "d", "tableId": "t" }],
                "schema": { "fields": [{ "name": "a", "type": "INTEGER" }] },
                "undeclaredQueryParameters": [{ "name": "x" }]
            } }
        })))
        .unwrap();
        assert_eq!(dry.bytes_processed, Some(123));
        assert_eq!(dry.accuracy, Accuracy::UpperBound);
        assert_eq!(dry.referenced_tables[0].name, "t");
        assert_eq!(dry.schema[0].type_name(), "INT64");
        assert_eq!(dry.undeclared_parameters, ["x"]);
        assert_eq!(dry.location.as_deref(), Some("EU"));
        assert!(DryRun::from_job(&Job(json!({}))).is_err());
    }
}
