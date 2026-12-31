//! Mirrored databases: is every table still replicating?
//!
//! The mirror's own status is not enough. It can say Running while its
//! tables stopped, and a mirror paused with its capacity stays Paused after
//! the capacity is resumed. The verdict here comes from each table's status,
//! last sync time, delay and error; the mirror's status only adds to it.
//!
//! Two different numbers are called lag, and both are kept:
//! - the delay the service reports: from the commit in the source to the
//!   commit in OneLake, for the last change it processed;
//! - the time since the last sync: from the last processed change to now. It
//!   also grows when the source simply had no changes.
//!
//! Both calls are POSTs that change nothing and need only read permission.
//! - <https://learn.microsoft.com/en-us/rest/api/fabric/mirroreddatabase/mirroring/get-mirroring-status>
//! - <https://learn.microsoft.com/en-us/rest/api/fabric/mirroreddatabase/mirroring/get-tables-mirroring-status>
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/monitor>
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/troubleshooting>

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::model::{FactSource, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Method, Page, Sleeper, classify,
    encode_path_segment, json_str, non_empty, parse_utc,
};

/// The longest gap accepted unless the user picks another.
pub const DEFAULT_MAX_LAG_SECS: u64 = 60 * 60;
/// A sync time this far ahead of this computer's clock is a clock
/// difference, not a sync in the future.
const CLOCK_SLACK_SECS: i64 = 120;

pub const DOCS_MONITOR: &str = "https://learn.microsoft.com/en-us/fabric/mirroring/monitor";
pub const DOCS_TROUBLESHOOTING: &str =
    "https://learn.microsoft.com/en-us/fabric/mirroring/troubleshooting";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum MirrorStatus {
    Initializing,
    Initialized,
    Starting,
    Running,
    Paused,
    Stopping,
    Stopped,
    /// A status this version does not know.
    Other(String),
}

impl MirrorStatus {
    pub fn from_api(s: &str) -> Self {
        match s {
            "Initializing" => Self::Initializing,
            "Initialized" => Self::Initialized,
            "Starting" => Self::Starting,
            "Running" => Self::Running,
            "Paused" => Self::Paused,
            "Stopping" => Self::Stopping,
            "Stopped" => Self::Stopped,
            other => Self::Other(other.to_string()),
        }
    }

    /// The status in the service's own word.
    pub fn api_name(&self) -> &str {
        match self {
            Self::Initializing => "Initializing",
            Self::Initialized => "Initialized",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Paused => "Paused",
            Self::Stopping => "Stopping",
            Self::Stopped => "Stopped",
            Self::Other(s) => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MirrorError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MirrorState {
    pub status: MirrorStatus,
    pub error: Option<MirrorError>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MirrorTable {
    pub schema: String,
    pub name: String,
    /// The service's own word: Initialized, Snapshotting, Replicating,
    /// Reseeding, Stopped, Failed.
    pub status: String,
    /// Inserts, updates and deletes processed so far. Not the row count.
    pub processed_rows: Option<u64>,
    pub processed_bytes: Option<u64>,
    /// When a change was last processed (UTC).
    pub last_sync: Option<DateTime<Utc>>,
    /// Source commit to target commit of that change. The service leaves it
    /// out when it does not know the source commit time.
    pub latency_secs: Option<u64>,
    pub error: Option<MirrorError>,
}

impl MirrorTable {
    pub fn display(&self) -> String {
        if self.schema.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }
}

fn parse_error(v: &Value) -> Option<MirrorError> {
    let e = v.get("error").filter(|e| e.is_object())?;
    let code = json_str(e, "errorCode").unwrap_or_default();
    let message = json_str(e, "message").unwrap_or_default();
    (!code.is_empty() || !message.is_empty()).then_some(MirrorError { code, message })
}

fn parse_json(body: &str) -> Result<Value, ApiError> {
    serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("mirroring reply is not JSON: {e}")))
}

pub fn parse_mirror_state(body: &str) -> Result<MirrorState, ApiError> {
    let v = parse_json(body)?;
    let status = non_empty(json_str(&v, "status"))
        .ok_or_else(|| ApiError::InvalidResponse("mirroring reply has no `status`".into()))?;
    Ok(MirrorState {
        status: MirrorStatus::from_api(&status),
        error: parse_error(&v),
    })
}

/// `{data:[…],continuationToken?,continuationUri?}`. The list is under
/// `data`, not `value` as in Fabric's other listings.
pub fn parse_mirror_tables(body: &str) -> Result<Page<MirrorTable>, ApiError> {
    let v = parse_json(body)?;
    let list = v
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("table status reply has no `data` list".into()))?;
    let count = |m: Option<&Value>, key: &str| -> Option<u64> {
        let n = m?.get(key)?;
        n.as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
    };
    let items = list
        .iter()
        .map(|t| {
            let metrics = t.get("metrics");
            MirrorTable {
                schema: json_str(t, "sourceSchemaName").unwrap_or_default(),
                // Kept without a name too: it may be the one that failed.
                name: non_empty(json_str(t, "sourceTableName"))
                    .or_else(|| non_empty(json_str(t, "sourceObjectName")))
                    .unwrap_or_else(|| "(no name)".into()),
                status: json_str(t, "status").unwrap_or_default(),
                processed_rows: count(metrics, "processedRows"),
                processed_bytes: count(metrics, "processedBytes"),
                // An unset .NET date is the year 1, which is "never".
                last_sync: metrics
                    .and_then(|m| parse_utc(m, "lastSyncDateTime"))
                    .filter(|t| t.timestamp() > 0),
                latency_secs: count(metrics, "lastSyncLatencyInSeconds"),
                error: parse_error(t),
            }
        })
        .collect();
    Ok(Page {
        items,
        continuation_token: non_empty(json_str(&v, "continuationToken")),
        continuation_uri: non_empty(json_str(&v, "continuationUri")),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum TableVerdict {
    /// Synced within the accepted gap.
    Current,
    /// The first copy or a new full copy is running.
    Copying,
    /// The last processed change took longer than the accepted gap.
    Slow,
    /// Nothing was synced for longer than the accepted gap, or the time of
    /// the last sync makes no sense. The source may have had no changes.
    NoRecentSync,
    /// Not synced once.
    NeverSynced,
    /// The mirror as a whole is not replicating.
    MirrorHalted,
    Stopped,
    Failed,
}

impl TableVerdict {
    pub fn is_problem(self) -> bool {
        !matches!(self, Self::Current | Self::Copying)
    }

    /// Stable name for exports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Copying => "copying",
            Self::Slow => "slow",
            Self::NoRecentSync => "no_recent_sync",
            Self::NeverSynced => "never_synced",
            Self::MirrorHalted => "mirror_halted",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MirrorVerdict {
    /// Running, and every table is current or still copying.
    Healthy,
    /// The capacity is not active, so nothing replicates.
    CapacityPaused,
    /// Paused. Resuming the capacity does not end this.
    Paused,
    Stopped,
    /// Being set up or started.
    Starting,
    /// Says Running, and not one table synced within the accepted gap. A
    /// source without changes looks the same, so this is a question and not
    /// a finding.
    RunningButStalled,
    /// Says Running, and some tables have a problem.
    SomeTables,
    /// Running with no tables to judge it by.
    NoTables,
    /// The status is not one this version knows.
    Unknown,
}

impl MirrorVerdict {
    pub fn is_problem(self) -> bool {
        !matches!(self, Self::Healthy | Self::Starting)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::CapacityPaused => "capacity_paused",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::RunningButStalled => "running_but_stalled",
            Self::SomeTables => "some_tables",
            Self::NoTables => "no_tables",
            Self::Unknown => "unknown",
        }
    }
}

/// Which clock a lag value was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum LagBasis {
    /// `lastSyncLatencyInSeconds`, as the service reports it.
    ReportedDelay,
    /// Now minus `lastSyncDateTime`, both UTC.
    SinceLastSync,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TableReport {
    pub table: MirrorTable,
    pub verdict: TableVerdict,
    /// Now minus the last sync, never negative.
    pub since_sync_secs: Option<u64>,
}

impl TableReport {
    /// The larger of the two lags, and which one it is. A stopped table
    /// keeps reporting the small delay of its last change, so that number
    /// alone would hide it.
    pub fn lag(&self) -> Option<(u64, LagBasis)> {
        let delay = self
            .table
            .latency_secs
            .map(|s| (s, LagBasis::ReportedDelay));
        let since = self.since_sync_secs.map(|s| (s, LagBasis::SinceLastSync));
        match (delay, since) {
            (Some(d), Some(s)) => Some(if d.0 > s.0 { d } else { s }),
            (d, s) => d.or(s),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MirrorReport {
    #[serde(skip)]
    pub mirror: ResourceKey,
    pub status: MirrorStatus,
    pub error: Option<MirrorError>,
    /// The capacity's state as the service names it; `None` when it could
    /// not be read.
    pub capacity_state: Option<String>,
    pub verdict: MirrorVerdict,
    /// Problems first, then by name.
    pub tables: Vec<TableReport>,
    /// Every table was listed.
    pub complete: bool,
    pub max_lag_secs: u64,
    pub read_at: DateTime<Utc>,
    #[serde(skip)]
    pub source: FactSource,
}

/// One table's lag as plain data, for alert rules.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LagValue {
    pub table: String,
    pub seconds: f64,
    pub basis: LagBasis,
    pub observed_at: DateTime<Utc>,
}

impl MirrorReport {
    pub fn problem_tables(&self) -> usize {
        self.tables
            .iter()
            .filter(|t| t.verdict.is_problem())
            .count()
    }

    /// Whether anyone should look at this mirror: a problem, a table that
    /// failed while the mirror is only starting, or a list with tables
    /// missing, which cannot show that all is well.
    pub fn needs_attention(&self) -> bool {
        self.verdict.is_problem()
            || !self.complete
            || self
                .tables
                .iter()
                .any(|t| matches!(t.verdict, TableVerdict::Failed | TableVerdict::Stopped))
    }

    /// The verdict's stable name for exports. A list with tables missing
    /// never reads as healthy.
    pub fn verdict_name(&self) -> &'static str {
        if self.verdict == MirrorVerdict::Healthy && !self.complete {
            "not_every_table_checked"
        } else {
            self.verdict.as_str()
        }
    }

    pub fn lag_values(&self) -> Vec<LagValue> {
        self.tables
            .iter()
            .filter_map(|t| {
                let (seconds, basis) = t.lag()?;
                Some(LagValue {
                    table: t.table.display(),
                    seconds: seconds as f64,
                    basis,
                    observed_at: self.read_at,
                })
            })
            .collect()
    }

    /// Rows processed since `earlier`, per table in this report's order.
    /// `None` when a count is missing or went down (a new full copy starts
    /// counting again).
    pub fn rows_since(&self, earlier: &MirrorReport) -> Vec<Option<u64>> {
        self.tables
            .iter()
            .map(|now| {
                let before = earlier.tables.iter().find(|t| {
                    t.table.schema == now.table.schema && t.table.name == now.table.name
                })?;
                now.table
                    .processed_rows?
                    .checked_sub(before.table.processed_rows?)
            })
            .collect()
    }

    /// The report with another accepted gap, from the same reading.
    pub fn with_max_lag(&self, max_lag_secs: u64) -> Self {
        assess(MirrorReading {
            mirror: self.mirror.clone(),
            state: MirrorState {
                status: self.status.clone(),
                error: self.error.clone(),
            },
            capacity_state: self.capacity_state.clone(),
            tables: Listing {
                items: self.tables.iter().map(|t| t.table.clone()).collect(),
                complete: self.complete,
            },
            max_lag_secs,
            read_at: self.read_at,
            source: self.source,
        })
    }
}

/// What was read, before it is judged.
#[derive(Clone, Debug)]
pub struct MirrorReading {
    pub mirror: ResourceKey,
    pub state: MirrorState,
    pub capacity_state: Option<String>,
    pub tables: Listing<MirrorTable>,
    pub max_lag_secs: u64,
    pub read_at: DateTime<Utc>,
    pub source: FactSource,
}

fn capacity_is_down(state: Option<&str>) -> bool {
    state.is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("active"))
}

pub fn assess(reading: MirrorReading) -> MirrorReport {
    let MirrorReading {
        mirror,
        state,
        capacity_state,
        tables,
        max_lag_secs,
        read_at,
        source,
    } = reading;
    let capacity_down = capacity_is_down(capacity_state.as_deref());
    let halted = capacity_down
        || matches!(
            state.status,
            MirrorStatus::Paused | MirrorStatus::Stopping | MirrorStatus::Stopped
        );
    let mut rows: Vec<TableReport> = tables
        .items
        .into_iter()
        .map(|table| judge_table(table, halted, max_lag_secs, read_at))
        .collect();
    rows.sort_by(|a, b| {
        b.verdict
            .is_problem()
            .cmp(&a.verdict.is_problem())
            .then_with(|| a.table.schema.cmp(&b.table.schema))
            .then_with(|| a.table.name.cmp(&b.table.name))
    });
    let problems = rows.iter().filter(|r| r.verdict.is_problem()).count();
    // Failed tables that synced a minute ago are a problem of their own, not
    // a mirror gone quiet.
    let quiet = rows.iter().all(|r| {
        r.verdict.is_problem() && r.since_sync_secs.is_none_or(|secs| secs > max_lag_secs)
    });
    let verdict = match &state.status {
        _ if capacity_down => MirrorVerdict::CapacityPaused,
        MirrorStatus::Paused => MirrorVerdict::Paused,
        MirrorStatus::Stopping | MirrorStatus::Stopped => MirrorVerdict::Stopped,
        MirrorStatus::Initializing | MirrorStatus::Initialized | MirrorStatus::Starting => {
            MirrorVerdict::Starting
        }
        MirrorStatus::Other(_) => MirrorVerdict::Unknown,
        MirrorStatus::Running if rows.is_empty() => MirrorVerdict::NoTables,
        MirrorStatus::Running if quiet => MirrorVerdict::RunningButStalled,
        MirrorStatus::Running if problems > 0 || state.error.is_some() => MirrorVerdict::SomeTables,
        MirrorStatus::Running => MirrorVerdict::Healthy,
    };
    MirrorReport {
        mirror,
        status: state.status,
        error: state.error,
        capacity_state,
        verdict,
        tables: rows,
        complete: tables.complete,
        max_lag_secs,
        read_at,
        source,
    }
}

fn judge_table(
    table: MirrorTable,
    halted: bool,
    max_lag_secs: u64,
    now: DateTime<Utc>,
) -> TableReport {
    // A sync slightly ahead of this clock is "just now". One far ahead says
    // nothing about age, so none is given.
    let since = table.last_sync.map(|t| (now - t).num_seconds());
    let since_sync_secs = since
        .filter(|s| *s >= -CLOCK_SLACK_SECS)
        .map(|s| s.max(0) as u64);
    let over = |secs: Option<u64>| secs.is_some_and(|s| s > max_lag_secs);
    let status = table.status.to_ascii_lowercase();
    let verdict = if status == "failed" || table.error.is_some() {
        TableVerdict::Failed
    } else if matches!(status.as_str(), "stopped" | "stopping" | "paused") {
        TableVerdict::Stopped
    } else if halted {
        TableVerdict::MirrorHalted
    } else if matches!(status.as_str(), "snapshotting" | "reseeding") {
        TableVerdict::Copying
    } else if table.last_sync.is_none() {
        TableVerdict::NeverSynced
    } else if since_sync_secs.is_none_or(|s| s > max_lag_secs) {
        TableVerdict::NoRecentSync
    } else if over(table.latency_secs) {
        TableVerdict::Slow
    } else {
        TableVerdict::Current
    };
    TableReport {
        table,
        verdict,
        since_sync_secs,
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    fn mirror_url(&self, mirror: &ResourceKey, call: &str) -> String {
        format!(
            "{}/workspaces/{}/mirroredDatabases/{}/{call}",
            self.base(),
            encode_path_segment(&mirror.workspace_id),
            encode_path_segment(&mirror.item_id)
        )
    }

    /// A POST that only reads, so it may be repeated after a throttle.
    async fn post_read(&self, url: &str) -> Result<String, ApiError> {
        self.retry_throttled(|| async {
            let reply = self.send_with(Method::Post, url, None).await?;
            classify(&reply)?;
            Ok(reply.body)
        })
        .await
    }

    pub async fn mirroring_status(&self, mirror: &ResourceKey) -> Result<MirrorState, ApiError> {
        let body = self
            .post_read(&self.mirror_url(mirror, "getMirroringStatus"))
            .await?;
        parse_mirror_state(&body)
    }

    /// Every table's status, page by page. `complete` is false when the page
    /// limit was reached.
    pub async fn mirrored_tables(
        &self,
        mirror: &ResourceKey,
    ) -> Result<Listing<MirrorTable>, ApiError> {
        let first = self.mirror_url(mirror, "getTablesMirroringStatus");
        let mut url = first.clone();
        let mut items = Vec::new();
        for _ in 0..self.limits.max_pages {
            let page = parse_mirror_tables(&self.post_read(&url).await?)?;
            items.extend(page.items);
            let next = match (page.continuation_token, page.continuation_uri) {
                (Some(token), _) => {
                    format!("{first}?continuationToken={}", encode_path_segment(&token))
                }
                (None, Some(uri)) if self.is_own_url(&uri) => uri,
                (None, Some(uri)) => return Err(ApiError::UntrustedUrl(uri)),
                (None, None) => {
                    return Ok(Listing {
                        items,
                        complete: true,
                    });
                }
            };
            if next == url {
                break;
            }
            url = next;
        }
        Ok(Listing {
            items,
            complete: false,
        })
    }

    /// Reads one mirror and judges it. The capacity's state is read first: a
    /// paused capacity makes the mirror's own calls fail, and that is the
    /// answer rather than an error.
    pub async fn check_mirror(
        &self,
        mirror: &ResourceKey,
        capacity_id: Option<&str>,
        max_lag_secs: u64,
        now: DateTime<Utc>,
    ) -> Result<MirrorReport, ApiError> {
        let capacity_state = match capacity_id {
            // Capacities the account may not see are simply absent.
            Some(id) => self.list_capacities().await.ok().and_then(|list| {
                list.items
                    .into_iter()
                    .find(|c| c.id.eq_ignore_ascii_case(id))
                    .map(|c| c.state)
                    .filter(|s| !s.is_empty())
            }),
            None => None,
        };
        let read = async {
            let state = self.mirroring_status(mirror).await?;
            Ok::<_, ApiError>((state, self.mirrored_tables(mirror).await?))
        }
        .await;
        let (state, tables) = match read {
            Ok(read) => read,
            Err(_) if capacity_is_down(capacity_state.as_deref()) => (
                MirrorState {
                    status: MirrorStatus::Other(String::new()),
                    error: None,
                },
                Listing {
                    items: Vec::new(),
                    complete: false,
                },
            ),
            Err(e) => return Err(e),
        };
        Ok(assess(MirrorReading {
            mirror: mirror.clone(),
            state,
            capacity_state,
            tables,
            max_lag_secs,
            read_at: now,
            source: FactSource::FabricRest,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeTransport, NoSleep, reply, reply_h, run};
    use chrono::TimeDelta;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: "m".into(),
        }
    }

    fn table(name: &str, status: &str, minutes_ago: Option<i64>) -> MirrorTable {
        MirrorTable {
            schema: "dbo".into(),
            name: name.into(),
            status: status.into(),
            processed_rows: Some(10),
            processed_bytes: Some(100),
            last_sync: minutes_ago.map(|m| now() - TimeDelta::minutes(m)),
            latency_secs: Some(2),
            error: None,
        }
    }

    fn report(status: &str, capacity: Option<&str>, tables: Vec<MirrorTable>) -> MirrorReport {
        assess(MirrorReading {
            mirror: key(),
            state: MirrorState {
                status: MirrorStatus::from_api(status),
                error: None,
            },
            capacity_state: capacity.map(str::to_string),
            tables: Listing {
                items: tables,
                complete: true,
            },
            max_lag_secs: 3600,
            read_at: now(),
            source: FactSource::FabricRest,
        })
    }

    const TABLES: &str = r#"{"data":[
        {"sourceObjectType":"Table","sourceSchemaName":"dbo","sourceTableName":"orders","status":"Replicating",
         "metrics":{"processedBytes":1247,"processedRows":6,"lastSyncDateTime":"2026-12-20T11:59:30.1234567Z","lastSyncLatencyInSeconds":12}},
        {"sourceSchemaName":"dbo","sourceTableName":"new","status":"Initialized",
         "metrics":{"processedBytes":0,"processedRows":0,"lastSyncDateTime":"0001-01-01T00:00:00"}},
        {"sourceSchemaName":"dbo","sourceTableName":"bad","status":"Failed","error":{"errorCode":"E1","message":"The source table doesn't exist"}}
    ],"continuationToken":"a b","continuationUri":"https://api.fabric.microsoft.com/v1/next"}"#;

    #[test]
    fn the_documented_table_reply_is_read_from_data() {
        let page = parse_mirror_tables(TABLES).unwrap();
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.items[0].processed_rows, Some(6));
        assert_eq!(page.items[0].latency_secs, Some(12));
        assert!(page.items[0].last_sync.is_some());
        assert_eq!(page.items[1].last_sync, None, "year 1 is never");
        assert_eq!(page.items[1].latency_secs, None, "left out, not zero");
        assert_eq!(page.items[2].error.as_ref().unwrap().code, "E1");
        assert!(parse_mirror_tables(r#"{"value":[]}"#).is_err());
    }

    #[test]
    fn running_with_no_recent_sync_is_not_healthy() {
        let r = report(
            "Running",
            Some("Active"),
            vec![
                table("a", "Replicating", Some(600)),
                table("b", "Replicating", Some(700)),
            ],
        );
        assert_eq!(r.verdict, MirrorVerdict::RunningButStalled);
        assert!(r.verdict.is_problem());
        assert_eq!(r.tables[0].verdict, TableVerdict::NoRecentSync);
        assert_eq!(
            r.tables[0].lag(),
            Some((36_000, LagBasis::SinceLastSync)),
            "the old change's small delay must not hide the gap"
        );
        let r = report(
            "Running",
            None,
            vec![
                table("a", "Replicating", Some(1)),
                table("b", "Replicating", Some(700)),
            ],
        );
        assert_eq!(r.verdict, MirrorVerdict::SomeTables);
        assert_eq!(r.tables[0].table.name, "b", "problems come first");
        assert_eq!(r.problem_tables(), 1);
    }

    #[test]
    fn a_partial_list_and_a_failure_while_starting_are_not_all_clear() {
        let fresh = || vec![table("a", "Replicating", Some(1))];
        let mut r = report("Running", None, fresh());
        assert!(!r.needs_attention());
        assert_eq!(r.verdict_name(), "healthy");
        r.complete = false;
        assert!(r.needs_attention());
        assert_eq!(r.verdict_name(), "not_every_table_checked");
        assert!(!report("Starting", None, fresh()).needs_attention());
        let failed = vec![table("a", "Failed", None)];
        assert!(report("Starting", None, failed).needs_attention());
    }

    #[test]
    fn failed_tables_that_just_synced_are_not_a_quiet_mirror() {
        let r = report("Running", None, vec![table("a", "Failed", Some(1))]);
        assert_eq!(r.verdict, MirrorVerdict::SomeTables);
        let r = report("Running", None, vec![table("a", "Stopping", Some(1))]);
        assert_eq!(r.tables[0].verdict, TableVerdict::Stopped);
    }

    #[test]
    fn a_table_without_a_name_is_still_counted() {
        let page = parse_mirror_tables(r#"{"data":[{"status":"Failed"}]}"#).unwrap();
        assert_eq!(page.items.len(), 1);
    }

    #[test]
    fn a_resumed_capacity_does_not_make_a_paused_mirror_healthy() {
        let fresh = vec![table("a", "Replicating", Some(1))];
        let r = report("Paused", Some("Active"), fresh.clone());
        assert_eq!(r.verdict, MirrorVerdict::Paused);
        assert_eq!(r.tables[0].verdict, TableVerdict::MirrorHalted);
        let r = report("Running", Some("Inactive"), fresh.clone());
        assert_eq!(r.verdict, MirrorVerdict::CapacityPaused);
        assert_eq!(
            report("Running", Some("Active"), fresh).verdict,
            MirrorVerdict::Healthy
        );
        assert_eq!(
            report("Running", Some("Active"), vec![]).verdict,
            MirrorVerdict::NoTables
        );
        assert_eq!(
            report("Hibernating", None, vec![]).verdict,
            MirrorVerdict::Unknown
        );
    }

    #[test]
    fn slow_copying_never_synced_and_clock_differences_are_told_apart() {
        let mut slow = table("slow", "Replicating", Some(1));
        slow.latency_secs = Some(7200);
        let ahead = table("ahead", "Replicating", Some(-1));
        let far_ahead = table("far", "Replicating", Some(-600));
        let r = report(
            "Running",
            None,
            vec![
                slow,
                table("copy", "Snapshotting", None),
                table("never", "Replicating", None),
                ahead,
                far_ahead,
            ],
        );
        let of = |n: &str| r.tables.iter().find(|t| t.table.name == n).unwrap();
        assert_eq!(of("slow").verdict, TableVerdict::Slow);
        assert_eq!(of("slow").lag(), Some((7200, LagBasis::ReportedDelay)));
        assert_eq!(of("copy").verdict, TableVerdict::Copying);
        assert_eq!(of("never").verdict, TableVerdict::NeverSynced);
        assert_eq!(of("ahead").since_sync_secs, Some(0));
        assert_eq!(of("far").since_sync_secs, None);
        assert_eq!(
            of("far").verdict,
            TableVerdict::NoRecentSync,
            "an age nobody knows is not up to date"
        );
    }

    #[test]
    fn another_threshold_judges_the_same_reading_again() {
        let r = report("Running", None, vec![table("a", "Replicating", Some(90))]);
        assert_eq!(r.verdict, MirrorVerdict::RunningButStalled);
        assert_eq!(r.with_max_lag(3 * 3600).verdict, MirrorVerdict::Healthy);
    }

    #[test]
    fn row_progress_needs_two_counts_and_survives_a_new_full_copy() {
        let before = report("Running", None, vec![table("a", "Replicating", Some(5))]);
        let mut t = table("a", "Replicating", Some(1));
        t.processed_rows = Some(25);
        let mut reset = table("a", "Reseeding", Some(1));
        reset.processed_rows = Some(1);
        assert_eq!(
            report("Running", None, vec![t]).rows_since(&before),
            vec![Some(15)]
        );
        assert_eq!(
            report("Running", None, vec![reset]).rows_since(&before),
            vec![None]
        );
    }

    #[test]
    fn table_pages_are_posted_and_a_foreign_next_link_is_refused() {
        let t = FakeTransport::new(vec![reply(200, TABLES), reply(200, r#"{"data":[]}"#)]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let list = run(client.mirrored_tables(&key())).unwrap();
        assert!(list.complete);
        assert_eq!(list.items.len(), 3);
        assert!(t.requests().iter().all(|r| r.method == Method::Post));
        assert!(t.urls()[1].ends_with(
            "/workspaces/ws/mirroredDatabases/m/getTablesMirroringStatus?continuationToken=a%20b"
        ));
        let t = FakeTransport::new(vec![reply(
            200,
            r#"{"data":[],"continuationUri":"https://evil.example/x"}"#,
        )]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.mirrored_tables(&key())),
            Err(ApiError::UntrustedUrl(_))
        ));
    }

    #[test]
    fn a_paused_capacity_is_the_answer_when_the_mirror_cannot_be_read() {
        let caps = |state: &str| {
            reply(
                200,
                &format!(
                    r#"{{"value":[{{"id":"CAP","displayName":"c","sku":"F64","region":"r","state":"{state}"}}]}}"#
                ),
            )
        };
        let t = FakeTransport::new(vec![caps("Inactive"), reply(404, "{}")]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let r = run(client.check_mirror(&key(), Some("cap"), 60, now())).unwrap();
        assert_eq!(r.verdict, MirrorVerdict::CapacityPaused);
        assert!(!r.complete);
        let t = FakeTransport::new(vec![caps("Active"), reply(404, "{}")]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(run(client.check_mirror(&key(), Some("cap"), 60, now())).is_err());
    }

    #[test]
    fn a_throttled_status_read_is_tried_again() {
        let t = FakeTransport::new(vec![
            reply_h(429, &[("Retry-After", "1")], "{}"),
            reply(200, r#"{"status":"Running"}"#),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(
            run(client.mirroring_status(&key())).unwrap().status,
            MirrorStatus::Running
        );
    }
}
