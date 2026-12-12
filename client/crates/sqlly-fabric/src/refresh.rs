//! Refresh a SQL analytics endpoint's metadata: Fabric Studio's one write.
//!
//! `POST /workspaces/{ws}/sqlEndpoints/{id}/refreshMetadata` asks Fabric to
//! sync the endpoint's tables with the lakehouse's Delta tables now instead
//! of waiting for the background sync. It changes no data and no Delta
//! table; tables are never dropped or recreated here (`recreateTables` is
//! not sent). It needs `Item.ReadWrite.All` and at least the Contributor
//! role on the workspace. It runs only when the user clicks, and the reply
//! may be a long-running operation, which is waited on with Retry-After.

use chrono::{DateTime, Utc};

use crate::rest::{
    ApiError, FabricClient, FabricTransport, Method, Sleeper, encode_path_segment, json_str,
    non_empty, parse_utc,
};

/// The most tables one request may name. A longer list is sent as several
/// requests ([`request_bodies`]); it never widens to the whole endpoint.
pub const MAX_TABLES_PER_REQUEST: usize = 25;

/// How one table's sync went, as Fabric reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Success,
    Failure,
    NotRun,
    /// A value Fabric added after this was written, kept as sent.
    Other(String),
}

impl SyncStatus {
    fn from_api(s: &str) -> Self {
        match s {
            "Success" => Self::Success,
            "Failure" => Self::Failure,
            "NotRun" => Self::NotRun,
            other => Self::Other(other.to_string()),
        }
    }
}

/// One table in the refresh result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSyncStatus {
    /// `schema.table` on schema-enabled lakehouses, else the table name.
    pub table: String,
    pub status: SyncStatus,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    /// Set even when this sync failed: the last one that worked.
    pub last_successful_sync: Option<DateTime<Utc>>,
    /// Fabric's error message for a failed table.
    pub error: Option<String>,
}

/// What a finished refresh reports. `tables` is `None` when Fabric said the
/// operation succeeded but returned no per-table result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshOutcome {
    pub tables: Option<Vec<TableSyncStatus>>,
}

impl RefreshOutcome {
    /// `(succeeded, failed, not run)` counts; `None` without a table list.
    pub fn counts(&self) -> Option<(usize, usize, usize)> {
        let tables = self.tables.as_ref()?;
        let n = |f: fn(&SyncStatus) -> bool| tables.iter().filter(|t| f(&t.status)).count();
        Some((
            n(|s| *s == SyncStatus::Success),
            n(|s| *s == SyncStatus::Failure),
            n(|s| !matches!(s, SyncStatus::Success | SyncStatus::Failure)),
        ))
    }
}

/// A table to refresh: schema and table name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshTable {
    pub schema: String,
    pub name: String,
}

/// One request body naming exactly `tables`. Only an empty list means
/// "every table". Fabric takes at most [`MAX_TABLES_PER_REQUEST`] names in a
/// request, so build bodies with [`request_bodies`].
pub fn request_body(tables: &[RefreshTable]) -> String {
    if tables.is_empty() {
        return "{}".to_string();
    }
    let mut by_schema: Vec<(&str, Vec<&str>)> = Vec::new();
    for t in tables {
        match by_schema.iter_mut().find(|(s, _)| *s == t.schema) {
            Some((_, names)) => names.push(&t.name),
            None => by_schema.push((&t.schema, vec![&t.name])),
        }
    }
    let tables: Vec<serde_json::Value> = by_schema
        .into_iter()
        .map(|(schema, names)| serde_json::json!({ "schema": schema, "tableNames": names }))
        .collect();
    serde_json::json!({ "tables": tables }).to_string()
}

/// The request bodies that refresh `tables`: one refreshing every table when
/// the list is empty, else one per [`MAX_TABLES_PER_REQUEST`] tables, in
/// order. Asking for 26 tables refreshes those 26, not the whole endpoint.
pub fn request_bodies(tables: &[RefreshTable]) -> Vec<String> {
    if tables.is_empty() {
        return vec![request_body(tables)];
    }
    tables
        .chunks(MAX_TABLES_PER_REQUEST)
        .map(request_body)
        .collect()
}

/// Parses `{"value":[TableSyncStatus…]}`.
pub fn parse_table_sync_statuses(body: &str) -> Result<Vec<TableSyncStatus>, ApiError> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("refresh result is not JSON: {e}")))?;
    let values = root
        .get("value")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ApiError::InvalidResponse("refresh result has no `value` array".into()))?;
    Ok(values
        .iter()
        .map(|v| TableSyncStatus {
            table: json_str(v, "tableName").unwrap_or_default(),
            status: SyncStatus::from_api(&json_str(v, "status").unwrap_or_default()),
            start: parse_utc(v, "startDateTime"),
            end: parse_utc(v, "endDateTime"),
            last_successful_sync: parse_utc(v, "lastSuccessfulSyncDateTime"),
            error: v
                .get("error")
                .and_then(|e| non_empty(json_str(e, "message")).or(json_str(e, "errorCode"))),
        })
        .collect())
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Refreshes `endpoint_id`'s metadata in `workspace_id`, for `tables`
    /// (all tables when empty), and waits for the result. More than
    /// [`MAX_TABLES_PER_REQUEST`] tables are refreshed in several requests,
    /// one after the other, and their results joined; a request that fails
    /// ends the refresh with its error. A refresh is a write, so a throttled
    /// request is reported, not sent again.
    pub async fn refresh_sql_endpoint_metadata(
        &self,
        workspace_id: &str,
        endpoint_id: &str,
        tables: &[RefreshTable],
    ) -> Result<RefreshOutcome, ApiError> {
        let url = format!(
            "{}/workspaces/{}/sqlEndpoints/{}/refreshMetadata",
            self.base(),
            encode_path_segment(workspace_id),
            encode_path_segment(endpoint_id),
        );
        let mut synced: Option<Vec<TableSyncStatus>> = None;
        for request in request_bodies(tables) {
            let reply = self.send_with(Method::Post, &url, Some(request)).await?;
            let body = self.finish_operation(reply, true).await?;
            if let Some(body) = body.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
                synced
                    .get_or_insert_with(Vec::new)
                    .extend(parse_table_sync_statuses(body)?);
            }
        }
        Ok(RefreshOutcome { tables: synced })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::FABRIC_API_BASE;
    use crate::test_support::{FakeTransport, NoSleep, reply_h as reply, run};

    const RESULT: &str = r#"{"value":[
        {"tableName":"dbo.orders","startDateTime":"2026-12-10T08:00:00Z","endDateTime":"2026-12-10T08:00:04Z","status":"Success","lastSuccessfulSyncDateTime":"2026-12-10T08:00:04Z"},
        {"tableName":"dbo.events","startDateTime":"2026-12-10T08:00:00Z","endDateTime":"2026-12-10T08:00:05Z","status":"Failure","lastSuccessfulSyncDateTime":"2026-12-09T22:10:00Z","error":{"errorCode":"DeltaTableNotFound","message":"The Delta table was not found."}},
        {"tableName":"dbo.raw","status":"NotRun"},
        {"tableName":"dbo.new","status":"Queued"}
    ]}"#;

    #[test]
    fn body_names_tables_by_schema_or_refreshes_all() {
        let t = |s: &str, n: &str| RefreshTable {
            schema: s.into(),
            name: n.into(),
        };
        assert_eq!(request_body(&[]), "{}");
        let body: serde_json::Value = serde_json::from_str(&request_body(&[
            t("dbo", "a"),
            t("sales", "b"),
            t("dbo", "c"),
        ]))
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({"tables":[
                {"schema":"dbo","tableNames":["a","c"]},
                {"schema":"sales","tableNames":["b"]}
            ]})
        );
        assert_eq!(request_bodies(&[]), ["{}"]);
        assert!(!request_body(&[t("dbo", "a")]).contains("recreateTables"));
    }

    fn named(n: usize) -> Vec<RefreshTable> {
        (0..n)
            .map(|i| RefreshTable {
                schema: "dbo".into(),
                name: format!("t{i}"),
            })
            .collect()
    }

    fn names_in(body: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["tables"]
            .as_array()
            .expect("a body that names its tables")
            .iter()
            .flat_map(|t| t["tableNames"].as_array().unwrap().clone())
            .map(|n| n.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn more_tables_than_one_request_takes_never_becomes_a_full_refresh() {
        let many = named(MAX_TABLES_PER_REQUEST + 1);
        let bodies = request_bodies(&many);
        assert_eq!(bodies.len(), 2);
        assert!(bodies.iter().all(|b| b != "{}"));
        assert_eq!(names_in(&bodies[0]).len(), MAX_TABLES_PER_REQUEST);
        assert_eq!(names_in(&bodies[1]), ["t25"]);
        // Exactly the limit is still one request.
        assert_eq!(request_bodies(&named(MAX_TABLES_PER_REQUEST)).len(), 1);
        // A single body names what it is given rather than widening.
        assert_eq!(names_in(&request_body(&many)).len(), many.len());
    }

    #[test]
    fn a_long_table_list_is_refreshed_in_several_requests_and_the_results_joined() {
        let one = r#"{"value":[{"tableName":"dbo.a","status":"Success"}]}"#;
        let two = r#"{"value":[{"tableName":"dbo.b","status":"Failure"}]}"#;
        let t = FakeTransport::new(vec![reply(200, &[], one), reply(200, &[], two)]);
        let client = FabricClient::new(&t, &NoSleep, "token");
        let many = named(MAX_TABLES_PER_REQUEST + 1);
        let out = run(client.refresh_sql_endpoint_metadata("ws", "ep", &many)).unwrap();
        assert_eq!(out.counts(), Some((1, 1, 0)));
        let sent = t.requests();
        assert_eq!(sent.len(), 2);
        let asked: Vec<String> = sent
            .iter()
            .flat_map(|r| names_in(r.body.as_deref().unwrap()))
            .collect();
        let wanted: Vec<String> = many.iter().map(|t| t.name.clone()).collect();
        assert_eq!(asked, wanted);
    }

    #[test]
    fn a_throttled_refresh_is_reported_and_not_sent_again() {
        let t = FakeTransport::always(reply(429, &[("Retry-After", "5")], ""));
        let client = FabricClient::new(&t, &NoSleep, "token");
        assert!(matches!(
            run(client.refresh_sql_endpoint_metadata("ws", "ep", &[])),
            Err(ApiError::Throttled { .. })
        ));
        assert_eq!(t.requests().len(), 1, "a write is never retried");
    }

    #[test]
    fn a_throttled_status_poll_does_not_fail_a_running_refresh() {
        let op = format!("{FABRIC_API_BASE}/operations/op-3");
        let t = FakeTransport::new(vec![
            reply(202, &[("Location", op.as_str())], ""),
            reply(429, &[("Retry-After", "5")], ""),
            reply(200, &[], r#"{"status":"Succeeded"}"#),
            reply(200, &[], RESULT),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "token");
        let out = run(client.refresh_sql_endpoint_metadata("ws", "ep", &[])).unwrap();
        assert_eq!(out.counts(), Some((1, 1, 2)));
        let posts = t
            .requests()
            .iter()
            .filter(|r| r.method == Method::Post)
            .count();
        assert_eq!(posts, 1);
    }

    #[test]
    fn result_keeps_every_status_and_the_error_message() {
        let tables = parse_table_sync_statuses(RESULT).unwrap();
        assert_eq!(tables.len(), 4);
        assert_eq!(tables[0].status, SyncStatus::Success);
        assert_eq!(tables[1].status, SyncStatus::Failure);
        assert_eq!(
            tables[1].error.as_deref(),
            Some("The Delta table was not found.")
        );
        assert!(tables[1].last_successful_sync.is_some());
        assert_eq!(tables[2].status, SyncStatus::NotRun);
        assert_eq!(tables[2].start, None);
        assert_eq!(tables[3].status, SyncStatus::Other("Queued".into()));
        let outcome = RefreshOutcome {
            tables: Some(tables),
        };
        assert_eq!(outcome.counts(), Some((1, 1, 2)));
        assert_eq!(RefreshOutcome { tables: None }.counts(), None);
    }

    #[test]
    fn immediate_answer_is_parsed() {
        let t = FakeTransport::new(vec![reply(200, &[], RESULT)]);
        let client = FabricClient::new(&t, &NoSleep, "token");
        let out = run(client.refresh_sql_endpoint_metadata("ws", "ep", &[])).unwrap();
        assert_eq!(out.tables.unwrap().len(), 4);
        let sent = t.requests();
        assert_eq!(sent[0].method, Method::Post);
        assert_eq!(
            sent[0].url,
            format!("{FABRIC_API_BASE}/workspaces/ws/sqlEndpoints/ep/refreshMetadata")
        );
        assert_eq!(sent[0].body.as_deref(), Some("{}"));
    }

    #[test]
    fn long_running_refresh_waits_then_reads_the_result() {
        let op = format!("{FABRIC_API_BASE}/operations/op-1");
        let t = FakeTransport::new(vec![
            reply(
                202,
                &[
                    ("Location", op.as_str()),
                    ("x-ms-operation-id", "op-1"),
                    ("Retry-After", "5"),
                ],
                "",
            ),
            reply(200, &[("Retry-After", "5")], r#"{"status":"Running"}"#),
            reply(200, &[], r#"{"status":"Succeeded"}"#),
            reply(200, &[], RESULT),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "token");
        let out = run(client.refresh_sql_endpoint_metadata("ws", "ep", &[])).unwrap();
        assert_eq!(out.counts(), Some((1, 1, 2)));
        let urls = t.urls();
        assert_eq!(urls[3], format!("{op}/result"));
    }

    #[test]
    fn failed_operation_and_lock_conflict_are_errors() {
        let op = format!("{FABRIC_API_BASE}/operations/op-2");
        let t = FakeTransport::new(vec![
            reply(202, &[("Location", op.as_str())], ""),
            reply(
                200,
                &[],
                r#"{"status":"Failed","error":{"message":"Sync failed."}}"#,
            ),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "token");
        assert!(matches!(
            run(client.refresh_sql_endpoint_metadata("ws", "ep", &[])),
            Err(ApiError::OperationFailed { message }) if message == "Sync failed."
        ));
        let t = FakeTransport::new(vec![reply(
            409,
            &[],
            r#"{"errorCode":"LockConflict","message":"The SQL endpoint is busy."}"#,
        )]);
        let client = FabricClient::new(&t, &NoSleep, "token");
        assert!(run(client.refresh_sql_endpoint_metadata("ws", "ep", &[])).is_err());
    }
}
