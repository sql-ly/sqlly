//! Refreshes of a semantic model over the Power BI REST API: history with
//! attempts, the schedule, starting one, cancelling one, and the refresh
//! summary of a capacity.
//!
//! A refresh loads the capacity the workspace runs on, and on a shared
//! capacity it counts against a daily limit. So a start is confirmed, sent
//! once, and never sent again: after a timeout the history says whether it
//! started.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{Value, json};

use crate::devops::may_have_been_applied;
use crate::export::{csv_field, csv_notice, md_cell};
use crate::model::ResourceKey;
use crate::plane::Plane;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Method, Sleeper, encode_path_segment, json_str,
    non_empty, parse_utc,
};
use crate::workspace_meta::Capacity;
use crate::write_plan::{ConfirmedWrite, WritePlan, WriteRisk};

/// Refreshes a model on shared capacity gets a day, scheduled ones included:
/// <https://learn.microsoft.com/en-us/rest/api/power-bi/datasets/refresh-dataset-in-group>
/// (read 2026-12-27).
pub const SHARED_DAILY_LIMIT: usize = 8;
/// Scheduled refreshes a model on Premium or Fabric capacity gets a day:
/// <https://learn.microsoft.com/en-us/power-bi/connect-data/refresh-data>
/// (read 2026-12-27).
pub const DEDICATED_SCHEDULED_LIMIT: usize = 48;
/// The service keeps at most this many entries per model.
pub const HISTORY_ENTRIES: usize = 60;
const REFRESHABLES_PAGE: usize = 100;
const REFRESHABLES_MAX_PAGES: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum RefreshState {
    Queued,
    InProgress,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    /// The service switched the refresh off, for example after repeated
    /// failures.
    Disabled,
    /// Ended, but the service does not say how; its own word is kept.
    Unknown(String),
}

impl RefreshState {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Queued | Self::InProgress)
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::Disabled)
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Queued => "Queued",
            Self::InProgress => "In progress",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::TimedOut => "Timed out",
            Self::Cancelled => "Cancelled",
            Self::Disabled => "Disabled",
            Self::Unknown(raw) => raw,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefreshError {
    pub code: Option<String>,
    pub message: Option<String>,
}

impl RefreshError {
    /// `serviceExceptionJson`: JSON inside a string. Text that is not the
    /// documented JSON is kept as the message.
    fn parse(entry: &Value) -> Option<Self> {
        let raw = non_empty(json_str(entry, "serviceExceptionJson"))?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => {
                let error = Self {
                    code: non_empty(json_str(&v, "errorCode")),
                    message: non_empty(json_str(&v, "errorDescription")),
                };
                (error.code.is_some() || error.message.is_some()).then_some(error)
            }
            _ => Some(Self {
                code: None,
                message: Some(raw),
            }),
        }
    }

    pub fn text(&self) -> String {
        match (&self.code, &self.message) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (Some(one), None) | (None, Some(one)) => one.clone(),
            (None, None) => String::new(),
        }
    }
}

/// One try at a refresh. The service gives the data load and the query cache
/// step the same number, so a number is not unique.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefreshAttempt {
    pub number: Option<u64>,
    /// `Data` or `Query`, as the service says it.
    pub kind: Option<String>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub error: Option<RefreshError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelRefresh {
    pub request_id: Option<String>,
    /// `Scheduled`, `OnDemand`, `ViaApi`, `ViaEnhancedApi`,
    /// `ViaXmlaEndpoint`, `OnDemandTraining`, or a newer word.
    pub kind: String,
    pub start: Option<DateTime<Utc>>,
    /// Missing while the refresh runs.
    pub end: Option<DateTime<Utc>>,
    pub state: RefreshState,
    pub error: Option<RefreshError>,
    pub attempts: Vec<RefreshAttempt>,
}

impl ModelRefresh {
    /// Seconds from start to end, or to `now` while it runs.
    pub fn duration_secs(&self, now: DateTime<Utc>) -> Option<i64> {
        let end = match self.end {
            Some(end) => end,
            None if self.state.is_running() => now,
            None => return None,
        };
        Some((end - self.start?).num_seconds().max(0))
    }

    /// The service only cancels refreshes started through the enhanced API.
    pub fn can_cancel(&self) -> bool {
        self.state.is_running() && self.kind == "ViaEnhancedApi" && self.request_id.is_some()
    }

    /// The refresh's own error, else the one of its last failed attempt.
    pub fn failure(&self) -> Option<&RefreshError> {
        self.error
            .as_ref()
            .or_else(|| self.attempts.iter().rev().find_map(|a| a.error.as_ref()))
    }
}

fn parse_state(entry: &Value, has_end: bool) -> RefreshState {
    // extendedStatus is the more exact word where it is sent.
    let extended = non_empty(json_str(entry, "extendedStatus")).filter(|s| s != "Unknown");
    let word = extended
        .or_else(|| non_empty(json_str(entry, "status")))
        .unwrap_or_else(|| "Unknown".into());
    match word.as_str() {
        "NotStarted" => RefreshState::Queued,
        "InProgress" => RefreshState::InProgress,
        "Completed" => RefreshState::Completed,
        "Failed" => RefreshState::Failed,
        "TimedOut" => RefreshState::TimedOut,
        "Cancelled" | "Canceled" => RefreshState::Cancelled,
        "Disabled" => RefreshState::Disabled,
        // Documented as "in progress, or the state cannot be read".
        "Unknown" if !has_end => RefreshState::InProgress,
        _ => RefreshState::Unknown(word),
    }
}

fn parse_refresh(entry: &Value) -> ModelRefresh {
    let end = parse_utc(entry, "endTime");
    let attempts = entry
        .get("refreshAttempts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|a| RefreshAttempt {
            number: a.get("attemptId").and_then(Value::as_u64),
            kind: non_empty(json_str(a, "type")),
            start: parse_utc(a, "startTime"),
            end: parse_utc(a, "endTime"),
            error: RefreshError::parse(a),
        })
        .collect();
    ModelRefresh {
        request_id: non_empty(json_str(entry, "requestId")),
        kind: non_empty(json_str(entry, "refreshType")).unwrap_or_else(|| "Unknown".into()),
        start: parse_utc(entry, "startTime"),
        end,
        state: parse_state(entry, end.is_some()),
        error: RefreshError::parse(entry),
        attempts,
    }
}

/// `{value:[…]}`, or the bare array one documentation page shows. Newest
/// first.
pub fn parse_refresh_history(body: &str) -> Result<Vec<ModelRefresh>, ApiError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("refresh history is not JSON: {e}")))?;
    let entries = root
        .as_array()
        .or_else(|| root.get("value").and_then(Value::as_array))
        .ok_or_else(|| ApiError::InvalidResponse("refresh history has no list".into()))?;
    let mut out: Vec<ModelRefresh> = entries.iter().map(parse_refresh).collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.start));
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefreshSchedule {
    pub enabled: bool,
    pub days: Vec<String>,
    pub times: Vec<String>,
    pub time_zone: Option<String>,
}

pub fn parse_refresh_schedule(body: &str) -> Result<RefreshSchedule, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("refresh schedule is not JSON: {e}")))?;
    Ok(schedule_from(&v))
}

fn schedule_from(v: &Value) -> RefreshSchedule {
    let words = |key: &str| {
        v.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect()
    };
    RefreshSchedule {
        enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        days: words("days"),
        times: words("times"),
        time_zone: non_empty(json_str(v, "localTimeZoneId")),
    }
}

/// A model of a capacity with its refresh totals over the last seven days.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Refreshable {
    pub id: String,
    pub name: String,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub refresh_count: Option<u64>,
    pub refresh_failures: Option<u64>,
    pub average_secs: Option<f64>,
    pub median_secs: Option<f64>,
    pub refreshes_per_day: Option<u64>,
    pub last: Option<ModelRefresh>,
    pub schedule: Option<RefreshSchedule>,
    pub owners: Vec<String>,
}

pub fn parse_refreshables(body: &str) -> Result<Vec<Refreshable>, ApiError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("refresh summary is not JSON: {e}")))?;
    let entries = root
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("refresh summary has no list".into()))?;
    Ok(entries
        .iter()
        .map(|v| {
            let count = |key: &str| v.get(key).and_then(Value::as_u64);
            let secs = |key: &str| v.get(key).and_then(Value::as_f64);
            let group = v.get("group");
            let id = non_empty(json_str(v, "id")).unwrap_or_default();
            Refreshable {
                name: non_empty(json_str(v, "name")).unwrap_or_else(|| id.clone()),
                id,
                workspace_id: group.and_then(|g| non_empty(json_str(g, "id"))),
                workspace_name: group.and_then(|g| non_empty(json_str(g, "name"))),
                refresh_count: count("refreshCount"),
                refresh_failures: count("refreshFailures"),
                average_secs: secs("averageDuration"),
                median_secs: secs("medianDuration"),
                refreshes_per_day: count("refreshesPerDay"),
                last: v
                    .get("lastRefresh")
                    .filter(|l| l.is_object())
                    .map(parse_refresh),
                schedule: v
                    .get("refreshSchedule")
                    .filter(|s| s.is_object())
                    .map(schedule_from),
                owners: v
                    .get("configuredBy")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect(),
            }
        })
        .collect())
}

/// Which daily limit a refresh started here falls under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RefreshLimit {
    /// Shared capacity: [`SHARED_DAILY_LIMIT`] a day, scheduled included.
    Shared,
    /// Premium or Fabric capacity: only the capacity's resources limit it.
    Dedicated,
    /// The workspace names a capacity this account cannot see.
    Unknown,
}

pub fn refresh_limit(capacity_id: Option<&str>, capacities: &[Capacity]) -> RefreshLimit {
    match capacity_id.filter(|id| !id.is_empty()) {
        None => RefreshLimit::Shared,
        Some(id) if capacities.iter().any(|c| c.id.eq_ignore_ascii_case(id)) => {
            RefreshLimit::Dedicated
        }
        Some(_) => RefreshLimit::Unknown,
    }
}

/// Refreshes of the last 24 hours that count against the shared limit:
/// scheduled ones and ones started over the API. "Refresh now" in the
/// service is documented as not counted. The service does not document when
/// its day starts, so this is a rolling window.
pub fn counted_last_day(history: &[ModelRefresh], now: DateTime<Utc>) -> usize {
    history
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "Scheduled" | "ViaApi" | "ViaEnhancedApi"))
        .filter(|r| {
            r.start
                .is_some_and(|start| start > now - Duration::hours(24))
        })
        .count()
}

/// What to process. Clearing data and partial commits are left out: both can
/// leave a table empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RefreshScope {
    /// Load data and recalculate.
    Full,
    /// Only what the model says needs it.
    Automatic,
    /// Load data without recalculating.
    DataOnly,
    /// Recalculate without loading data.
    Calculate,
}

impl RefreshScope {
    fn api_name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Automatic => "automatic",
            Self::DataOnly => "dataOnly",
            Self::Calculate => "calculate",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefreshRequest {
    /// The only form shared capacity accepts. It cannot be cancelled here.
    Standard,
    /// Premium and Fabric capacity: all or nothing, and can be cancelled.
    /// An empty table list means the whole model.
    Enhanced {
        scope: RefreshScope,
        tables: Vec<String>,
    },
}

impl RefreshRequest {
    /// The whole-model request the capacity accepts and that can be
    /// cancelled where possible.
    pub fn for_limit(limit: RefreshLimit) -> Self {
        match limit {
            RefreshLimit::Dedicated => Self::Enhanced {
                scope: RefreshScope::Full,
                tables: Vec::new(),
            },
            RefreshLimit::Shared | RefreshLimit::Unknown => Self::Standard,
        }
    }

    fn body(&self) -> Value {
        match self {
            Self::Standard => json!({ "notifyOption": "NoNotification" }),
            Self::Enhanced { scope, tables } => {
                // No retries: the user starts another one if they want it.
                let mut body = json!({
                    "type": scope.api_name(),
                    "commitMode": "transactional",
                    "retryCount": 0,
                });
                if !tables.is_empty() {
                    body["objects"] = tables.iter().map(|t| json!({ "table": t })).collect();
                }
                body
            }
        }
    }
}

fn refreshes_url(key: &ResourceKey) -> String {
    format!("{}/refreshes", dataset_url(Plane::PowerBi.base_url(), key))
}

pub(super) fn dataset_url(base: &str, key: &ResourceKey) -> String {
    format!(
        "{}/groups/{}/datasets/{}",
        base.trim_end_matches('/'),
        encode_path_segment(&key.workspace_id),
        encode_path_segment(&key.item_id)
    )
}

/// Starts a refresh. Medium risk: it uses capacity, or one of the day's few
/// refreshes, and replaces the data people query.
pub fn refresh_plan(key: &ResourceKey, model_name: &str, request: &RefreshRequest) -> WritePlan {
    WritePlan {
        operation: "models.refresh",
        plane: Plane::PowerBi,
        method: Method::Post,
        url: refreshes_url(key),
        body: Some(request.body().to_string()),
        target: model_name.to_string(),
        risk: WriteRisk::Medium,
    }
}

/// Cancels a running enhanced refresh ([`ModelRefresh::can_cancel`]). The
/// model keeps the data it had before.
pub fn cancel_plan(key: &ResourceKey, model_name: &str, request_id: &str) -> WritePlan {
    WritePlan {
        operation: "models.cancel_refresh",
        plane: Plane::PowerBi,
        method: Method::Delete,
        url: format!("{}/{}", refreshes_url(key), encode_path_segment(request_id)),
        body: None,
        target: model_name.to_string(),
        risk: WriteRisk::Medium,
    }
}

/// Why a refresh did not start, or may have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The service answered no: nothing started.
    Refused(ApiError),
    /// No clear answer came back. The refresh may be running; look at the
    /// history before starting another.
    MaybeStarted(ApiError),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(e) => write!(f, "The refresh was not started. {e}"),
            Self::MaybeStarted(e) => write!(
                f,
                "No clear answer came back, so the refresh may have started. Check the refresh history before starting another. {e}"
            ),
        }
    }
}

impl std::error::Error for StartError {}

fn start_error(e: ApiError) -> StartError {
    if may_have_been_applied(&e) {
        StartError::MaybeStarted(e)
    } else {
        StartError::Refused(e)
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// The model's last refreshes, newest first.
    pub async fn model_refresh_history(
        &self,
        key: &ResourceKey,
    ) -> Result<Vec<ModelRefresh>, ApiError> {
        let url = format!(
            "{}/refreshes?$top={HISTORY_ENTRIES}",
            dataset_url(self.base(), key)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        parse_refresh_history(&reply.body)
    }

    pub async fn model_refresh_schedule(
        &self,
        key: &ResourceKey,
    ) -> Result<RefreshSchedule, ApiError> {
        let url = format!("{}/refreshSchedule", dataset_url(self.base(), key));
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        parse_refresh_schedule(&reply.body)
    }

    /// Every model of a capacity with its refresh totals. `complete` is
    /// false when the page limit was reached.
    pub async fn capacity_refreshables(
        &self,
        capacity_id: &str,
    ) -> Result<crate::rest::Listing<Refreshable>, ApiError> {
        let mut items = Vec::new();
        for page in 0..REFRESHABLES_MAX_PAGES {
            let url = format!(
                "{}/capacities/{}/refreshables?$expand=group&$top={REFRESHABLES_PAGE}&$skip={}",
                self.base(),
                encode_path_segment(capacity_id),
                page * REFRESHABLES_PAGE
            );
            let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
            let found = parse_refreshables(&reply.body)?;
            let last_page = found.len() < REFRESHABLES_PAGE;
            items.extend(found);
            if last_page {
                return Ok(crate::rest::Listing {
                    items,
                    complete: true,
                });
            }
        }
        Ok(crate::rest::Listing {
            items,
            complete: false,
        })
    }

    /// Sends a confirmed [`refresh_plan`] once and returns the refresh's ID
    /// when the service names one.
    pub async fn start_model_refresh(
        &self,
        write: ConfirmedWrite,
    ) -> Result<Option<String>, StartError> {
        let plan = write.plan();
        // A cancel plan is a DELETE; it must not go out as a start.
        if plan.method != Method::Post {
            return Err(StartError::Refused(ApiError::UntrustedUrl(
                plan.url.clone(),
            )));
        }
        let reply = self.send_write_once(write).await.map_err(start_error)?;
        let from_location = reply
            .location
            .as_deref()
            .and_then(|l| l.trim_end_matches('/').rsplit_once("/refreshes/"))
            .map(|(_, id)| id.to_string());
        Ok(non_empty(from_location).or_else(|| non_empty(reply.request_id)))
    }
}

fn stamp(t: Option<DateTime<Utc>>) -> String {
    t.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// One row per refresh; the attempts are counted, not listed.
pub fn refreshes_to_csv(name: &str, history: &[ModelRefresh], now: DateTime<Utc>) -> String {
    let mut out = csv_notice(&format!(
        "Refreshes of {name}; the service keeps at most {HISTORY_ENTRIES}; read {}",
        stamp(Some(now))
    ));
    out.push_str("status,type,start_utc,end_utc,duration_seconds,attempts,error,request_id\r\n");
    for r in history {
        let cells = [
            csv_field(r.state.label()),
            csv_field(&r.kind),
            stamp(r.start),
            stamp(r.end),
            r.duration_secs(now)
                .map(|s| s.to_string())
                .unwrap_or_default(),
            r.attempts.len().to_string(),
            csv_field(&r.failure().map(RefreshError::text).unwrap_or_default()),
            csv_field(r.request_id.as_deref().unwrap_or("")),
        ];
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    out
}

pub fn refreshes_to_markdown(name: &str, history: &[ModelRefresh], now: DateTime<Utc>) -> String {
    let mut out = format!(
        "# Refreshes of {}\n\nRead {}. The service keeps at most {HISTORY_ENTRIES} refreshes.\n\n",
        md_cell(name),
        stamp(Some(now))
    );
    if history.is_empty() {
        out.push_str("No refresh in the history.\n");
        return out;
    }
    out.push_str(
        "| Status | Type | Start (UTC) | Seconds | Attempts | Error |\n|---|---|---|---|---|---|\n",
    );
    for r in history {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            md_cell(r.state.label()),
            md_cell(&r.kind),
            stamp(r.start),
            r.duration_secs(now)
                .map(|s| s.to_string())
                .unwrap_or_default(),
            r.attempts.len(),
            md_cell(&r.failure().map(RefreshError::text).unwrap_or_default()),
        ));
    }
    out
}

pub fn refreshables_to_csv(rows: &[Refreshable], complete: bool, now: DateTime<Utc>) -> String {
    let mut out = csv_notice(&format!(
        "Refresh totals of the last 7 days; {}; read {}",
        if complete { "complete" } else { "partial" },
        stamp(Some(now))
    ));
    out.push_str(
        "workspace,model,refreshes,failures,average_seconds,median_seconds,limit_per_day,last_status,last_start_utc,model_id\r\n",
    );
    let count = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_default();
    let secs = |v: Option<f64>| v.map(|v| format!("{v:.0}")).unwrap_or_default();
    for r in rows {
        let cells = [
            csv_field(r.workspace_name.as_deref().unwrap_or("")),
            csv_field(&r.name),
            count(r.refresh_count),
            count(r.refresh_failures),
            secs(r.average_secs),
            secs(r.median_secs),
            count(r.refreshes_per_day),
            csv_field(r.last.as_ref().map_or("", |l| l.state.label())),
            stamp(r.last.as_ref().and_then(|l| l.start)),
            csv_field(&r.id),
        ];
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
#[path = "refreshes_tests.rs"]
mod tests;
