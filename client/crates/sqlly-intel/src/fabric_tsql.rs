//! Microsoft Fabric SQL surfaces for the editor: what a connection talks to
//! ([`surface`]), the T-SQL checks ([`lint`]), read-only enforcement
//! ([`statements`]), AI functions ([`ai`]), completion ([`complete`]) and the
//! `queryinsights.*` / DMV catalog.

mod ai;
mod complete;
mod lint;
mod statements;
mod surface;

pub use ai::{ExternalAiCall, external_ai_calls, fabric_functions, may_call_external_ai};
pub use complete::{
    FabricCompletionSite, fabric_hover_at, fabric_signature_help, refine_completions,
};
pub use lint::{FabricLintInput, FabricRule, lint_fabric, lint_fabric_tsql};
pub use statements::{RefusedWrite, first_refused_write};
pub use surface::{
    FabricContext, FabricSurface, SURFACE_PROBE_SQL, SurfaceProbe, may_be_fabric_database,
    resolve_surface, surface_for_host,
};

use std::sync::OnceLock;

use sqlly_core::ObjectKind;

use crate::intellisense::{CompletionCatalog, CompletionObject};

// ---------------------------------------------------------------------------
// Built-in `queryinsights.*` and Fabric Warehouse DMV catalog
// ---------------------------------------------------------------------------

fn view_object(schema: &str, name: &str, columns: &[&str]) -> CompletionObject {
    CompletionObject {
        database: None,
        schema: Some(schema.to_string()),
        name: name.to_string(),
        kind: ObjectKind::View,
        columns: columns.iter().map(|c| (*c).to_string()).collect(),
        parameters: Vec::new(),
        foreign_keys: Vec::new(),
    }
}

/// The documented `queryinsights` views of a Fabric warehouse or SQL
/// analytics endpoint.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/query-insights>
fn query_insights_views() -> Vec<CompletionObject> {
    vec![
        view_object(
            "queryinsights",
            "exec_requests_history",
            &[
                "distributed_statement_id",
                "database_name",
                "submit_time",
                "start_time",
                "end_time",
                "is_distributed",
                "statement_type",
                "total_elapsed_time_ms",
                "login_name",
                "row_count",
                "status",
                "session_id",
                "connection_id",
                "program_name",
                "batch_id",
                "root_batch_id",
                "query_hash",
                "label",
                "result_cache_hit",
                "sql_pool_name",
                "allocated_cpu_time_ms",
                "data_scanned_remote_storage_mb",
                "data_scanned_memory_mb",
                "data_scanned_disk_mb",
                "command",
                "error_code",
                "is_accelerated",
                "is_using_external_api",
            ],
        ),
        view_object(
            "queryinsights",
            "exec_sessions_history",
            &[
                "session_id",
                "connection_id",
                "session_start_time",
                "session_end_time",
                "program_name",
                "login_name",
                "status",
                "context_info",
                "total_query_elapsed_time_ms",
                "last_request_start_time",
                "last_request_end_time",
                "is_user_process",
                "prev_error",
                "group_id",
                "database_id",
                "authenticating_database_id",
                "open_transaction_count",
                "text_size",
                "language",
                "date_format",
                "date_first",
                "quoted_identifier",
                "arithabort",
                "ansi_null_dflt_on",
                "ansi_defaults",
                "ansi_warnings",
                "ansi_padding",
                "ansi_nulls",
                "concat_null_yields_null",
                "transaction_isolation_level",
                "lock_timeout",
                "deadlock_priority",
                "original_security_id",
                "database_name",
            ],
        ),
        view_object(
            "queryinsights",
            "frequently_run_queries",
            &[
                "last_run_start_time",
                "last_run_command",
                "number_of_runs",
                "avg_total_elapsed_time_ms",
                "last_run_total_elapsed_time_ms",
                "last_dist_statement_id",
                "last_run_session_id",
                "min_run_total_elapsed_time_ms",
                "max_run_total_elapsed_time_ms",
                "number_of_successful_runs",
                "number_of_failed_runs",
                "number_of_cancelled_runs",
                "number_of_accelerated_runs",
                "query_hash",
            ],
        ),
        view_object(
            "queryinsights",
            "long_running_queries",
            &[
                "last_run_start_time",
                "last_run_command",
                "median_total_elapsed_time_ms",
                "number_of_runs",
                "number_of_accelerated_runs",
                "last_run_total_elapsed_time_ms",
                "last_dist_statement_id",
                "last_run_session_id",
                "query_hash",
            ],
        ),
        view_object(
            "queryinsights",
            "sql_pool_insights",
            &[
                "sql_pool_name",
                "timestamp",
                "max_resource_percentage",
                "is_optimized_for_reads",
                "current_workspace_capacity",
                "is_pool_under_pressure",
                "vnodes_used",
                "max_vnodes_available",
                "includes_cache_vnodes",
            ],
        ),
        view_object(
            "queryinsights",
            "external_api_call_stats",
            &[
                "distributed_statement_id",
                "database_name",
                "function_name",
                "function_type",
                "execution_mode",
                "call_count",
                "batch_call_count",
                "row_call_count",
                "call_retry_count",
                "external_service_wait_time_ms",
                "data_sent_bytes",
                "data_received_bytes",
                "rows_total",
                "rows_succeeded",
                "rows_failed",
                "rows_throttled",
                "rows_content_filtered",
                "rows_text_too_long",
                "rows_service_error",
            ],
        ),
    ]
}

/// The dynamic management views Fabric supports. SQL Server has them too.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/monitor-using-dmv>
fn activity_dmvs() -> Vec<CompletionObject> {
    vec![
        view_object(
            "sys",
            "dm_exec_requests",
            &[
                "session_id",
                "request_id",
                "start_time",
                "status",
                "command",
                "sql_handle",
                "statement_start_offset",
                "statement_end_offset",
                "database_id",
                "user_id",
                "connection_id",
                "blocking_session_id",
                "wait_type",
                "wait_time",
                "last_wait_type",
                "wait_resource",
                "cpu_time",
                "total_elapsed_time",
                "reads",
                "writes",
                "logical_reads",
                "row_count",
                "dist_statement_id",
            ],
        ),
        view_object(
            "sys",
            "dm_exec_sessions",
            &[
                "session_id",
                "login_time",
                "host_name",
                "program_name",
                "login_name",
                "status",
                "cpu_time",
                "memory_usage",
                "total_scheduled_time",
                "total_elapsed_time",
                "last_request_start_time",
                "last_request_end_time",
                "reads",
                "writes",
                "logical_reads",
                "database_id",
            ],
        ),
        view_object(
            "sys",
            "dm_exec_connections",
            &[
                "session_id",
                "most_recent_session_id",
                "connect_time",
                "net_transport",
                "protocol_type",
                "encrypt_option",
                "auth_scheme",
                "client_net_address",
                "client_tcp_port",
                "local_net_address",
                "local_tcp_port",
                "connection_id",
                "most_recent_sql_handle",
            ],
        ),
        view_object(
            "sys",
            "dm_tran_locks",
            &[
                "resource_type",
                "resource_subtype",
                "resource_database_id",
                "resource_description",
                "resource_associated_entity_id",
                "resource_lock_partition",
                "request_mode",
                "request_type",
                "request_status",
                "request_reference_count",
                "request_lifetime",
                "request_session_id",
                "request_exec_context_id",
                "request_request_id",
                "request_owner_type",
                "request_owner_id",
                "request_owner_guid",
                "request_owner_lockspace_id",
                "lock_owner_address",
            ],
        ),
    ]
}

/// Every view this module knows, Fabric-only ones first.
pub fn fabric_query_insights_tables() -> Vec<CompletionObject> {
    let mut tables = query_insights_views();
    tables.extend(activity_dmvs());
    tables
}

/// The DMVs offered on every SQL Server connection. `queryinsights` is not
/// among them: only Fabric has it, see
/// [`extend_catalog_with_fabric_query_insights`].
pub(crate) fn activity_dmv_builtin_objects() -> &'static [CompletionObject] {
    static BUILTINS: OnceLock<Vec<CompletionObject>> = OnceLock::new();
    BUILTINS.get_or_init(activity_dmvs)
}

/// Adds the `queryinsights` schema and views to a Fabric connection's
/// catalog, keeping entries the server already listed.
pub fn extend_catalog_with_fabric_query_insights(catalog: &mut CompletionCatalog) {
    const SCHEMA: &str = "queryinsights";
    if !catalog
        .schemas
        .iter()
        .any(|s| s.eq_ignore_ascii_case(SCHEMA))
    {
        catalog.schemas.push(SCHEMA.to_string());
    }
    let listed: std::collections::HashSet<String> = catalog
        .objects
        .iter()
        .filter(|o| {
            o.schema
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(SCHEMA))
        })
        .map(|o| o.name.to_ascii_lowercase())
        .collect();
    catalog.objects.extend(
        query_insights_views()
            .into_iter()
            .filter(|view| !listed.contains(&view.name)),
    );
}

// ---------------------------------------------------------------------------
// Fabric Warehouse & SQL Analytics Endpoint T-SQL linter
// ---------------------------------------------------------------------------

/// Target Fabric SQL surface being linted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FabricSqlMode {
    /// Fabric Data Warehouse (read/write T-SQL with Warehouse limitations).
    Warehouse,
    /// Lakehouse SQL analytics endpoint (read-only for tables/DML).
    SqlAnalyticsEndpoint,
    /// Read-only, point-in-time view of a warehouse.
    WarehouseSnapshot,
    /// SQL database in Fabric, without warehouse limits.
    SqlDatabase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FabricTsqlSeverity {
    Error,
    Warning,
}

/// One diagnostic emitted by [`lint_fabric`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabricTsqlDiagnostic {
    pub rule: FabricRule,
    /// What the rule is about: a type, a statement, a name. May be empty.
    pub subject: String,
    pub code: &'static str,
    pub severity: FabricTsqlSeverity,
    pub message: String,
    pub suggestion: Option<String>,
    /// Inclusive UTF-8 byte offset in the source SQL.
    pub start: usize,
    /// Exclusive UTF-8 byte offset in the source SQL.
    pub end: usize,
    /// 1-based line number of `start`.
    pub line: usize,
    /// 1-based character column of `start`.
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokKind {
    Word,
    Ident,
    Dot,
    LParen,
    RParen,
    Comma,
    Semicolon,
    Other,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
    upper: String,
}

impl Tok {
    fn is_word(&self, kw: &str) -> bool {
        self.kind == TokKind::Word && self.upper == kw
    }

    fn is_ident_like(&self) -> bool {
        matches!(self.kind, TokKind::Word | TokKind::Ident)
    }
}

/// Lightweight T-SQL scanner that skips string literals (`'...'`, `N'...'`),
/// line comments (`-- ...`), and nested block comments (`/* ... */`) while
/// preserving exact byte offsets.
fn tokenize(sql: &str) -> Vec<Tok> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap_or('\0');
        // T-SQL also takes a no-break space and its kind as whitespace.
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        // Line comment: --
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment: /* ... */ (supports T-SQL nesting)
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                i = len;
            }
            continue;
        }
        // National string literal: N'...' / n'...'
        if (b == b'N' || b == b'n') && i + 1 < len && bytes[i + 1] == b'\'' {
            i += 2;
            while i < len {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Single-quoted string literal: '...'
        if b == b'\'' {
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Bracketed identifier: [...]
        if b == b'[' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b']' {
                    i += 1;
                    if i < len && bytes[i] == b']' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            let inner = sql[start..i]
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_uppercase();
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
                upper: inner,
            });
            continue;
        }
        // Double-quoted identifier: "..."
        if b == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    i += 1;
                    if i < len && bytes[i] == b'"' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            let inner = sql[start..i]
                .trim_start_matches('"')
                .trim_end_matches('"')
                .to_ascii_uppercase();
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
                upper: inner,
            });
            continue;
        }
        // Word / identifier / @variable / #temp
        if ch.is_alphabetic() || matches!(b, b'_' | b'@' | b'#') {
            let start = i;
            i += sql[start..]
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$')))
                .unwrap_or(len - start);
            out.push(Tok {
                kind: TokKind::Word,
                start,
                end: i,
                upper: sql[start..i].to_ascii_uppercase(),
            });
            continue;
        }
        // Punctuation
        let start = i;
        let kind = match b {
            b'.' => TokKind::Dot,
            b'(' => TokKind::LParen,
            b')' => TokKind::RParen,
            b',' => TokKind::Comma,
            b';' => TokKind::Semicolon,
            _ => TokKind::Other,
        };
        // Advance one UTF-8 character safely
        i += ch.len_utf8();
        out.push(Tok {
            kind,
            start,
            end: i,
            upper: String::new(),
        });
    }

    out
}

fn line_starts(sql: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in sql.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn offset_to_line_col(sql: &str, starts: &[usize], offset: usize) -> (usize, usize) {
    let offset = offset.min(sql.len());
    let line_idx = match starts.binary_search(&offset) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let line_start = starts[line_idx];
    let col = sql[line_start..offset].chars().count() + 1;
    (line_idx + 1, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intellisense::complete;

    #[test]
    fn query_insights_catalog_lists_the_documented_views() {
        let tables = fabric_query_insights_tables();
        let columns = |name: &str| {
            tables
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
                .columns
                .clone()
        };
        assert!(columns("exec_requests_history").contains(&"is_using_external_api".to_string()));
        assert!(columns("exec_sessions_history").contains(&"session_start_time".to_string()));
        assert!(
            columns("frequently_run_queries").contains(&"number_of_cancelled_runs".to_string())
        );
        assert!(columns("sql_pool_insights").contains(&"is_pool_under_pressure".to_string()));
        assert!(columns("external_api_call_stats").contains(&"rows_throttled".to_string()));
        assert!(columns("dm_tran_locks").contains(&"request_session_id".to_string()));
        // Never documented.
        assert!(!tables.iter().any(|t| t.name == "exec_connections_history"));
    }

    #[test]
    fn queryinsights_completes_on_fabric_catalogs_only() {
        let plain = CompletionCatalog::default();
        let mut fabric = CompletionCatalog::default();
        extend_catalog_with_fabric_query_insights(&mut fabric);
        extend_catalog_with_fabric_query_insights(&mut fabric);
        assert_eq!(fabric.objects.len(), 6, "extending twice adds nothing");

        let has = |sql: &str, cursor: usize, catalog: &CompletionCatalog, wanted: &str| {
            complete(sql, cursor, catalog)
                .iter()
                .any(|i| i.label.contains(wanted))
        };
        let views = "SELECT * FROM queryinsights.";
        assert!(has(views, views.len(), &fabric, "long_running_queries"));
        assert!(!has(views, views.len(), &plain, "long_running_queries"));

        let columns = "SELECT e. FROM queryinsights.exec_requests_history e";
        assert!(has(columns, "SELECT e.".len(), &fabric, "result_cache_hit"));

        let schema = "SELECT * FROM queryins";
        assert!(has(schema, schema.len(), &fabric, "queryinsights"));
        assert!(!has(schema, schema.len(), &plain, "queryinsights"));

        let dmvs = "SELECT * FROM sys.";
        assert!(has(dmvs, dmvs.len(), &plain, "dm_exec_requests"));
    }
}
