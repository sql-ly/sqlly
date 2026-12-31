//! SQL audit logs of a warehouse, SQL database or SQL analytics endpoint.
//!
//! The logs are XEL files in OneLake, read with
//! `sys.fn_get_audit_file_v2`. Every query here carries a start and an end,
//! a row limit, and a folder address built from two checked GUIDs. Records
//! hold statements and people's names: nothing in this module logs them.
//!
//! An empty answer does not mean nothing happened. Auditing is off by
//! default, only the configured event groups are recorded, and Microsoft
//! notes that events can be dropped under heavy load.
//!
//! <https://learn.microsoft.com/en-us/sql/relational-databases/system-functions/sys-fn-get-audit-file-v2-transact-sql?view=fabric>
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/sql-audit-logs>

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::Value;

use super::{CallFailure, RowSet, cell, flag};
use crate::model::ItemType;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Sleeper, encode_path_segment, json_str,
};

/// Longest range one query reads.
pub const MAX_RANGE_DAYS: i64 = 31;
/// Most records one query returns.
pub const MAX_RECORDS: usize = 5000;
/// Longest text filter.
const MAX_FILTER: usize = 200;
/// The function's `statement` column holds this many characters; a longer
/// statement continues in records with the next sequence numbers.
pub const STATEMENT_CHARS: usize = 4000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditQuery {
    pub workspace_id: String,
    /// The item whose folder holds the logs. For a lakehouse this is its
    /// SQL analytics endpoint, not the lakehouse.
    pub item_id: String,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub principal: String,
    pub object: String,
    pub statement: String,
    /// Only records whose permission check failed.
    pub denied_only: bool,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditQueryError {
    /// An ID that is not a GUID; it would end up in a file address.
    BadId(String),
    EmptyRange,
    RangeTooLong,
    BadLimit,
    FilterTooLong,
}

impl std::fmt::Display for AuditQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadId(id) => write!(f, "'{id}' is not an item or workspace ID (a GUID)"),
            Self::EmptyRange => write!(f, "the end of the time range must be after its start"),
            Self::RangeTooLong => {
                write!(f, "the time range can be at most {MAX_RANGE_DAYS} days")
            }
            Self::BadLimit => write!(f, "the limit must be between 1 and {MAX_RECORDS}"),
            Self::FilterTooLong => {
                write!(f, "a filter can be at most {MAX_FILTER} characters")
            }
        }
    }
}

fn is_guid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `text` as a T-SQL string literal.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A `LIKE` pattern that finds `text` anywhere, with its wildcards taken
/// literally. Used with `ESCAPE '\'`. The columns are nvarchar, and only an
/// `N` literal keeps characters outside a database's code page.
/// Warehouses and SQL analytics endpoints take `N` literals too:
/// <https://learn.microsoft.com/en-us/sql/relational-databases/system-stored-procedures/sp-executesql-transact-sql?view=fabric>
fn contains(text: &str) -> String {
    let mut out = String::from("%");
    for c in text.trim().chars() {
        if matches!(c, '\\' | '%' | '_' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    format!("N{}", literal(&out))
}

impl AuditQuery {
    /// Checks the range, IDs, limit and filters, and writes the statement.
    /// It asks for one record more than the limit, to tell a cut answer.
    pub fn sql(&self) -> Result<String, AuditQueryError> {
        for id in [&self.workspace_id, &self.item_id] {
            if !is_guid(id) {
                return Err(AuditQueryError::BadId(id.clone()));
            }
        }
        if self.to <= self.from {
            return Err(AuditQueryError::EmptyRange);
        }
        if self.to - self.from > Duration::days(MAX_RANGE_DAYS) {
            return Err(AuditQueryError::RangeTooLong);
        }
        if !(1..=MAX_RECORDS).contains(&self.limit) {
            return Err(AuditQueryError::BadLimit);
        }
        let mut filters = Vec::new();
        for (text, columns) in [
            (
                &self.principal,
                &["server_principal_name", "database_principal_name"][..],
            ),
            (&self.object, &["schema_name", "object_name"][..]),
            (&self.statement, &["statement"][..]),
        ] {
            if text.trim().is_empty() {
                continue;
            }
            if text.chars().count() > MAX_FILTER {
                return Err(AuditQueryError::FilterTooLong);
            }
            let pattern = contains(text);
            let any: Vec<String> = columns
                .iter()
                .map(|c| format!("{c} LIKE {pattern} ESCAPE '\\'"))
                .collect();
            filters.push(format!("({})", any.join(" OR ")));
        }
        if self.denied_only {
            filters.push("succeeded = 0".to_string());
        }
        let folder = format!(
            "https://onelake.blob.fabric.microsoft.com/{}/{}/Audit/sqldbauditlogs/",
            self.workspace_id, self.item_id
        );
        let time = |t: DateTime<Utc>| literal(&t.to_rfc3339_opts(SecondsFormat::Secs, true));
        let mut sql = format!(
            "SELECT TOP ({}) event_time, sequence_number, action_id, succeeded, server_principal_name, database_principal_name, database_name, schema_name, object_name, statement, client_ip, application_name, duration_milliseconds, response_rows, affected_rows\nFROM sys.fn_get_audit_file_v2({}, DEFAULT, DEFAULT, {}, {})",
            self.limit + 1,
            literal(&folder),
            time(self.from),
            time(self.to),
        );
        if !filters.is_empty() {
            sql.push_str("\nWHERE ");
            sql.push_str(&filters.join("\n  AND "));
        }
        sql.push_str("\nORDER BY event_time DESC, sequence_number");
        Ok(sql)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub time: String,
    /// Above 1 for the later parts of a long statement.
    pub sequence: u32,
    pub action: String,
    /// Whether the permission check passed. Not whether the statement
    /// succeeded, except for sign-ins.
    pub allowed: Option<bool>,
    pub principal: Option<String>,
    pub database: Option<String>,
    pub object: Option<String>,
    pub statement: Option<String>,
    pub client_ip: Option<String>,
    pub application: Option<String>,
    pub duration_ms: Option<String>,
    pub rows_returned: Option<String>,
    pub rows_affected: Option<String>,
}

/// Names and statements stay out of anything that prints a record.
impl std::fmt::Debug for AuditRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AuditRecord({}, {})", self.time, self.action)
    }
}

/// Up to `limit` records and whether there were no more.
pub fn parse_records(rows: &RowSet, limit: usize) -> Result<(Vec<AuditRecord>, bool), String> {
    let time = rows.column("event_time")?;
    let sequence = rows.column("sequence_number")?;
    let action = rows.column("action_id")?;
    let succeeded = rows.column("succeeded")?;
    let server_principal = rows.column("server_principal_name")?;
    let database_principal = rows.column("database_principal_name")?;
    let database = rows.column("database_name")?;
    let schema = rows.column("schema_name")?;
    let object = rows.column("object_name")?;
    let statement = rows.column("statement")?;
    let ip = rows.column("client_ip")?;
    let application = rows.column("application_name")?;
    let duration = rows.column("duration_milliseconds")?;
    let returned = rows.column("response_rows")?;
    let affected = rows.column("affected_rows")?;
    let records = rows
        .rows
        .iter()
        .take(limit)
        .map(|row| {
            let text = |ix| cell(row, ix).map(str::to_string);
            AuditRecord {
                time: text(time).unwrap_or_default(),
                sequence: cell(row, sequence)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1),
                action: text(action).unwrap_or_default(),
                allowed: cell(row, succeeded).map(|v| flag(Some(v))),
                principal: text(server_principal).or_else(|| text(database_principal)),
                database: text(database),
                object: match (cell(row, schema), cell(row, object)) {
                    (Some(s), Some(o)) => Some(format!("{s}.{o}")),
                    (None, Some(o)) => Some(o.to_string()),
                    _ => None,
                },
                statement: text(statement),
                client_ip: text(ip),
                application: text(application),
                duration_ms: text(duration),
                rows_returned: text(returned),
                rows_affected: text(affected),
            }
        })
        .collect();
    Ok((records, rows.rows.len() <= limit))
}

/// What the common action IDs stand for.
/// <https://learn.microsoft.com/en-us/sql/relational-databases/security/auditing/sql-server-audit-action-groups-and-actions>
pub fn action_name(action_id: &str) -> Option<&'static str> {
    Some(match action_id.trim() {
        "BCM" => "BATCH COMPLETED",
        "BST" => "BATCH STARTED",
        "SL" => "SELECT",
        "IN" => "INSERT",
        "UP" => "UPDATE",
        "DL" => "DELETE",
        "EX" => "EXECUTE",
        "DBAS" => "DATABASE AUTHENTICATION SUCCEEDED",
        "DBAF" => "DATABASE AUTHENTICATION FAILED",
        _ => return None,
    })
}

/// Whether auditing is on for an item, and what it records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditSettings {
    pub enabled: bool,
    /// 0 keeps the logs without end.
    pub retention_days: Option<u32>,
    pub groups: Vec<String>,
    /// Events it leaves out were never recorded.
    pub predicate: Option<String>,
}

pub fn parse_audit_settings(body: &str) -> Result<AuditSettings, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("audit settings are not JSON: {e}")))?;
    let state = json_str(&v, "state").unwrap_or_default();
    let enabled = match state.to_ascii_lowercase().as_str() {
        "enabled" => true,
        "disabled" => false,
        _ => {
            return Err(ApiError::InvalidResponse(
                "audit settings carry no known state".into(),
            ));
        }
    };
    Ok(AuditSettings {
        enabled,
        retention_days: v
            .get("retentionDays")
            .and_then(Value::as_u64)
            .and_then(|d| u32::try_from(d).ok()),
        groups: v
            .get("auditActionsAndGroups")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|g| g.as_str().map(str::to_string))
            .collect(),
        predicate: crate::rest::non_empty(json_str(&v, "predicateExpression")),
    })
}

/// The path part that names an item's kind in the audit settings address.
/// A lakehouse or mirrored database is addressed by its SQL endpoint.
fn settings_collection(item_type: &ItemType) -> Option<&'static str> {
    match item_type {
        ItemType::Warehouse => Some("warehouses"),
        ItemType::SqlEndpoint | ItemType::Lakehouse | ItemType::MirroredDatabase => {
            Some("sqlEndpoints")
        }
        ItemType::SqlDatabase => Some("sqlDatabases"),
        _ => None,
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// The audit settings of the item whose logs `audited_id` names (the
    /// SQL endpoint's own ID for a lakehouse).
    pub async fn audit_settings(
        &self,
        workspace_id: &str,
        audited_id: &str,
        item_type: &ItemType,
    ) -> Result<AuditSettings, CallFailure> {
        let Some(collection) = settings_collection(item_type) else {
            return Err(CallFailure::local(
                ApiError::Unsupported {
                    error_code: "NoSqlAudit".into(),
                    message: format!("{} has no SQL audit log", item_type.api_name()),
                },
                "",
            ));
        };
        let url = format!(
            "{}/workspaces/{}/{collection}/{}/settings/sqlAudit",
            self.base(),
            encode_path_segment(workspace_id),
            encode_path_segment(audited_id)
        );
        let reply = self.get_explained(&url).await?;
        parse_audit_settings(&reply.body).map_err(|e| CallFailure::local(e, &url))
    }
}

#[cfg(test)]
mod tests {
    use super::super::sql_grants::row_set;
    use super::*;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    const WS: &str = "4f1c2a7e-9b3d-4e6a-8c21-5d7f0b9a3e14";
    const ITEM: &str = "1a2b3c4d-0004-4a1b-8c2d-3e4f5a6b7c04";

    fn query() -> AuditQuery {
        AuditQuery {
            workspace_id: WS.into(),
            item_id: ITEM.into(),
            from: DateTime::UNIX_EPOCH,
            to: DateTime::UNIX_EPOCH + Duration::hours(1),
            principal: String::new(),
            object: String::new(),
            statement: String::new(),
            denied_only: false,
            limit: 100,
        }
    }

    #[test]
    fn the_statement_is_bounded_and_names_one_folder() {
        let sql = query().sql().unwrap();
        assert!(sql.starts_with("SELECT TOP (101) "));
        assert!(sql.contains(&format!(
            "sys.fn_get_audit_file_v2('https://onelake.blob.fabric.microsoft.com/{WS}/{ITEM}/Audit/sqldbauditlogs/', DEFAULT, DEFAULT, '1970-01-01T00:00:00Z', '1970-01-01T01:00:00Z')"
        )));
        assert!(!sql.contains("WHERE"));
    }

    #[test]
    fn filters_cannot_leave_their_literal() {
        let mut q = query();
        q.principal = "o'neil_100%".into();
        q.statement = "'; DROP TABLE t --".into();
        q.denied_only = true;
        let sql = q.sql().unwrap();
        assert!(sql.contains(r"server_principal_name LIKE N'%o''neil\_100\%%' ESCAPE '\'"));
        assert!(sql.contains("statement LIKE N'%''; DROP TABLE t --%'"));
        assert!(sql.contains("AND succeeded = 0"));
        assert_eq!(sql.matches('\'').count() % 2, 0);
    }

    #[test]
    fn unsafe_ids_and_open_ranges_are_refused() {
        let check = |edit: fn(&mut AuditQuery)| {
            let mut q = query();
            edit(&mut q);
            q.sql().unwrap_err()
        };
        assert!(matches!(
            check(|q| q.item_id = "x', DEFAULT) --".into()),
            AuditQueryError::BadId(_)
        ));
        assert_eq!(check(|q| q.to = q.from), AuditQueryError::EmptyRange);
        assert_eq!(
            check(|q| q.to = q.from + Duration::days(32)),
            AuditQueryError::RangeTooLong
        );
        assert_eq!(check(|q| q.limit = 0), AuditQueryError::BadLimit);
        assert_eq!(
            check(|q| q.object = "x".repeat(201)),
            AuditQueryError::FilterTooLong
        );
    }

    #[test]
    fn records_say_when_more_exist_and_never_print_statements() {
        let columns = [
            "event_time",
            "sequence_number",
            "action_id",
            "succeeded",
            "server_principal_name",
            "database_principal_name",
            "database_name",
            "schema_name",
            "object_name",
            "statement",
            "client_ip",
            "application_name",
            "duration_milliseconds",
            "response_rows",
            "affected_rows",
        ];
        let row: &[&str] = &[
            "t",
            "1",
            "BCM",
            "0",
            "",
            "ann",
            "db",
            "dbo",
            "orders",
            "SELECT secret",
            "",
            "",
            "5",
            "1",
            "0",
        ];
        let (records, whole) = parse_records(&row_set(&columns, &[row, row]), 1).unwrap();
        assert!(!whole);
        assert_eq!(records[0].principal.as_deref(), Some("ann"));
        assert_eq!(records[0].allowed, Some(false));
        assert_eq!(records[0].object.as_deref(), Some("dbo.orders"));
        let printed = format!("{records:?}");
        assert!(!printed.contains("secret") && !printed.contains("ann"));
    }

    #[test]
    fn settings_come_from_the_kind_of_item() {
        let transport = FakeTransport::always(reply(
            200,
            r#"{"state":"Enabled","retentionDays":0,"auditActionsAndGroups":["BATCH_COMPLETED_GROUP"],"predicateExpression":""}"#,
        ));
        let client = FabricClient::new(&transport, &NoSleep, "t");
        let s = run(client.audit_settings(WS, ITEM, &ItemType::Lakehouse)).unwrap();
        assert!(s.enabled);
        assert_eq!(s.retention_days, Some(0));
        assert_eq!(s.predicate, None);
        assert!(transport.urls()[0].ends_with(&format!("/sqlEndpoints/{ITEM}/settings/sqlAudit")));
        assert!(run(client.audit_settings(WS, ITEM, &ItemType::Report)).is_err());
        assert!(parse_audit_settings(r#"{"retentionDays":3}"#).is_err());
    }
}
