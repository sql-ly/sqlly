//! Microsoft Fabric Warehouse & SQL Analytics Endpoint T-SQL linter and
//! built-in `queryinsights.*` / DMV IntelliSense catalog.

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

/// Returns the built-in Fabric Warehouse `queryinsights.*` views and key
/// `sys.dm_exec_*` DMVs with their documented columns for IntelliSense.
pub fn fabric_query_insights_tables() -> Vec<CompletionObject> {
    vec![
        view_object(
            "queryinsights",
            "exec_requests_history",
            &[
                "distributed_statement_id",
                "submit_time",
                "start_time",
                "end_time",
                "total_elapsed_time_ms",
                "login_name",
                "row_count",
                "status",
                "session_id",
                "connection_id",
                "program_name",
                "batch_id",
                "command",
                "result_cache_hit",
                "allocated_cpu_time_ms",
                "data_scanned_remote_storage_mb",
                "data_scanned_memory_mb",
                "data_scanned_disk_mb",
                "label",
                "query_hash",
            ],
        ),
        view_object(
            "queryinsights",
            "frequently_run_queries",
            &[
                "query_hash",
                "number_of_runs",
                "min_run_total_elapsed_time_ms",
                "max_run_total_elapsed_time_ms",
                "avg_run_total_elapsed_time_ms",
                "number_of_successful_runs",
                "number_of_failed_runs",
                "number_of_canceled_runs",
                "last_run_start_time",
                "last_run_command",
                "last_dist_statement_id",
            ],
        ),
        view_object(
            "queryinsights",
            "long_running_queries",
            &[
                "query_hash",
                "median_total_elapsed_time_ms",
                "last_run_total_elapsed_time_ms",
                "last_run_start_time",
                "last_dist_statement_id",
                "last_run_session_id",
                "last_run_command",
                "number_of_runs",
            ],
        ),
        view_object(
            "queryinsights",
            "exec_sessions_history",
            &[
                "session_id",
                "login_name",
                "program_name",
                "start_time",
                "end_time",
                "status",
            ],
        ),
        view_object(
            "queryinsights",
            "exec_connections_history",
            &[
                "connection_id",
                "session_id",
                "connect_time",
                "disconnect_time",
                "client_net_address",
            ],
        ),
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
    ]
}

/// Cached singleton slice of [`fabric_query_insights_tables`] for zero-cost
/// IntelliSense fallback lookups.
pub(crate) fn fabric_query_insights_builtin_objects() -> &'static [CompletionObject] {
    static BUILTINS: OnceLock<Vec<CompletionObject>> = OnceLock::new();
    BUILTINS.get_or_init(fabric_query_insights_tables)
}

/// Merges `queryinsights` schema and built-in views into a [`CompletionCatalog`]
/// without duplicating entries already present from live metadata.
pub fn extend_catalog_with_fabric_query_insights(catalog: &mut CompletionCatalog) {
    for schema in ["queryinsights", "sys"] {
        if !catalog
            .schemas
            .iter()
            .any(|s| s.eq_ignore_ascii_case(schema))
        {
            catalog.schemas.push(schema.to_string());
        }
    }
    for obj in fabric_query_insights_builtin_objects() {
        let exists = catalog.objects.iter().any(|existing| {
            existing.name.eq_ignore_ascii_case(&obj.name)
                && existing
                    .schema
                    .as_deref()
                    .zip(obj.schema.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        });
        if !exists {
            catalog.objects.push(obj.clone());
        }
    }
}

// ---------------------------------------------------------------------------
// Fabric Warehouse & SQL Analytics Endpoint T-SQL linter
// ---------------------------------------------------------------------------

/// Target Fabric SQL surface being linted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FabricSqlMode {
    /// Fabric Data Warehouse (read/write T-SQL with Warehouse limitations).
    Warehouse,
    /// Lakehouse SQL Analytics Endpoint (read-only for tables/DML).
    SqlAnalyticsEndpoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FabricTsqlSeverity {
    Error,
    Warning,
}

/// One diagnostic emitted by [`lint_fabric_tsql`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabricTsqlDiagnostic {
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
        if b.is_ascii_alphabetic() || matches!(b, b'_' | b'@' | b'#') {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'_' | b'@' | b'#' | b'$'))
            {
                i += 1;
            }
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
        let ch_len = sql[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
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

/// Checks if a multipart object name starting at `idx` has 3 parts (`a.b.c`)
/// or 4 parts (`a.b.c.d`), returning the span `(start, end)` of the full name.
fn three_part_name_span(tokens: &[Tok], idx: usize) -> Option<(usize, usize)> {
    // Expect: ident . ident . ident
    let t0 = tokens.get(idx)?;
    if !t0.is_ident_like() {
        return None;
    }
    let d1 = tokens.get(idx + 1)?;
    if d1.kind != TokKind::Dot {
        return None;
    }
    // Support `db..table` (omitted schema) as well as `db.schema.table`
    let t2 = tokens.get(idx + 2)?;
    if t2.kind == TokKind::Dot {
        let t3 = tokens.get(idx + 3)?;
        if t3.is_ident_like() {
            return Some((t0.start, t3.end));
        }
        return None;
    }
    if !t2.is_ident_like() {
        return None;
    }
    let d2 = tokens.get(idx + 3)?;
    if d2.kind != TokKind::Dot {
        return None;
    }
    let t4 = tokens.get(idx + 4)?;
    if !t4.is_ident_like() {
        return None;
    }
    Some((t0.start, t4.end))
}

fn is_statement_boundary(tokens: &[Tok], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = &tokens[idx - 1];
    prev.kind == TokKind::Semicolon
        || prev.is_word("GO")
        || prev.is_word("BEGIN")
        || prev.is_word("THEN")
        || prev.is_word("ELSE")
        || prev.is_word("AS")
}

fn check_unsupported_type(tok: &Tok) -> Option<(FabricTsqlSeverity, &'static str, &'static str)> {
    if tok.kind != TokKind::Word {
        return None;
    }
    match tok.upper.as_str() {
        "TEXT" => Some((
            FabricTsqlSeverity::Error,
            "Data type TEXT is not supported in Fabric Warehouse.",
            "Use VARCHAR(n) or VARCHAR(MAX).",
        )),
        "NTEXT" => Some((
            FabricTsqlSeverity::Error,
            "Data type NTEXT is not supported in Fabric Warehouse.",
            "Use VARCHAR(n) (UTF-8) instead.",
        )),
        "IMAGE" => Some((
            FabricTsqlSeverity::Error,
            "Data type IMAGE is not supported in Fabric Warehouse.",
            "Use VARBINARY(n) or VARBINARY(MAX).",
        )),
        "XML" => Some((
            FabricTsqlSeverity::Error,
            "Data type XML is not supported in Fabric Warehouse.",
            "Store XML payloads as VARCHAR(MAX).",
        )),
        "SQL_VARIANT" => Some((
            FabricTsqlSeverity::Error,
            "Data type SQL_VARIANT is not supported in Fabric Warehouse.",
            "Use an explicit strongly typed column or VARCHAR.",
        )),
        "GEOGRAPHY" => Some((
            FabricTsqlSeverity::Error,
            "Data type GEOGRAPHY is not supported in Fabric Warehouse.",
            "Store spatial data as WKT/GeoJSON in VARCHAR(MAX) or WKB in VARBINARY.",
        )),
        "GEOMETRY" => Some((
            FabricTsqlSeverity::Error,
            "Data type GEOMETRY is not supported in Fabric Warehouse.",
            "Store spatial data as WKT in VARCHAR(MAX) or WKB in VARBINARY.",
        )),
        "HIERARCHYID" => Some((
            FabricTsqlSeverity::Error,
            "Data type HIERARCHYID is not supported in Fabric Warehouse.",
            "Store hierarchy paths as VARCHAR or parent-child key columns.",
        )),
        "ROWVERSION" | "TIMESTAMP" => Some((
            FabricTsqlSeverity::Error,
            "Data type ROWVERSION/TIMESTAMP is not supported in Fabric Warehouse.",
            "Use DATETIME2(6) for timestamps or BIGINT for version counters.",
        )),
        "TINYINT" => Some((
            FabricTsqlSeverity::Error,
            "Data type TINYINT is not supported in Fabric Warehouse.",
            "Use SMALLINT or INT instead.",
        )),
        "MONEY" | "SMALLMONEY" => Some((
            FabricTsqlSeverity::Warning,
            "Data type MONEY/SMALLMONEY has limited support in Fabric Warehouse.",
            "Prefer DECIMAL(19, 4) or DECIMAL(10, 4) for currency values.",
        )),
        _ => None,
    }
}

/// Lints a T-SQL script for Microsoft Fabric Warehouse and Lakehouse SQL
/// Analytics Endpoint incompatibilities.
pub fn lint_fabric_tsql(sql: &str, mode: FabricSqlMode) -> Vec<FabricTsqlDiagnostic> {
    let tokens = tokenize(sql);
    let starts = line_starts(sql);
    let mut diags = Vec::new();

    let mut push_diag = |code: &'static str,
                         severity: FabricTsqlSeverity,
                         message: String,
                         suggestion: Option<String>,
                         start: usize,
                         end: usize| {
        let (line, column) = offset_to_line_col(sql, &starts, start);
        diags.push(FabricTsqlDiagnostic {
            code,
            severity,
            message,
            suggestion,
            start,
            end,
            line,
            column,
        });
    };

    let len = tokens.len();
    let mut i = 0;
    while i < len {
        let tok = &tokens[i];

        // --- FAB001: CREATE [OR ALTER] TRIGGER / ALTER TRIGGER ---
        if tok.is_word("CREATE") {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| t.is_word("OR"))
                && tokens.get(j + 1).is_some_and(|t| t.is_word("ALTER"))
            {
                j += 2;
            }
            if let Some(trig) = tokens.get(j)
                && trig.is_word("TRIGGER")
            {
                push_diag(
                    "FAB001",
                    FabricTsqlSeverity::Error,
                    "Triggers are not supported in Fabric Warehouse.".to_string(),
                    Some("Move trigger logic into ETL pipelines, stored procedures, or Data Factory activities.".to_string()),
                    tok.start,
                    trig.end,
                );
            }
        } else if tok.is_word("ALTER")
            && let Some(trig) = tokens.get(i + 1)
            && trig.is_word("TRIGGER")
        {
            push_diag(
                "FAB001",
                FabricTsqlSeverity::Error,
                "Triggers are not supported in Fabric Warehouse.".to_string(),
                Some(
                    "Remove ALTER TRIGGER; triggers are unsupported in Fabric Warehouse."
                        .to_string(),
                ),
                tok.start,
                trig.end,
            );
        }

        // --- FAB002: IDENTITY(...) ---
        if tok.is_word("IDENTITY")
            && let Some(lp) = tokens.get(i + 1)
            && lp.kind == TokKind::LParen
            && (i == 0 || tokens[i - 1].kind != TokKind::Dot)
        {
            push_diag(
                "FAB002",
                FabricTsqlSeverity::Error,
                "IDENTITY columns are not supported in Fabric Warehouse.".to_string(),
                Some("Generate surrogate keys with ROW_NUMBER() OVER (...) or a BIGINT key sequence in your load query.".to_string()),
                tok.start,
                lp.end,
            );
        }

        // --- FAB003: Enforced PRIMARY KEY / FOREIGN KEY / UNIQUE ---
        if (tok.is_word("PRIMARY") && tokens.get(i + 1).is_some_and(|t| t.is_word("KEY")))
            || (tok.is_word("FOREIGN") && tokens.get(i + 1).is_some_and(|t| t.is_word("KEY")))
            || (tok.is_word("UNIQUE")
                && !(i > 0 && tokens[i - 1].is_word("CREATE"))
                && !tokens.get(i + 1).is_some_and(|t| {
                    t.is_word("INDEX") || t.is_word("CLUSTERED") || t.is_word("NONCLUSTERED")
                }))
        {
            let is_two_word = tok.is_word("PRIMARY") || tok.is_word("FOREIGN");
            let end_offset = if is_two_word {
                tokens[i + 1].end
            } else {
                tok.end
            };
            let scan_start = if is_two_word { i + 2 } else { i + 1 };

            // Scan forward within the constraint clause for `NOT ENFORCED`.
            let mut paren_depth = 0usize;
            let mut has_not_enforced = false;
            let mut k = scan_start;
            while k < len {
                let tk = &tokens[k];
                if tk.kind == TokKind::LParen {
                    paren_depth += 1;
                } else if tk.kind == TokKind::RParen {
                    if paren_depth == 0 {
                        break;
                    }
                    paren_depth -= 1;
                } else if paren_depth == 0 {
                    if tk.kind == TokKind::Comma
                        || tk.kind == TokKind::Semicolon
                        || tk.is_word("CONSTRAINT")
                        || tk.is_word("PRIMARY")
                        || tk.is_word("FOREIGN")
                        || tk.is_word("CHECK")
                        || tk.is_word("DEFAULT")
                        || tk.is_word("GO")
                    {
                        break;
                    }
                    if tk.is_word("NOT") && tokens.get(k + 1).is_some_and(|n| n.is_word("ENFORCED"))
                    {
                        has_not_enforced = true;
                        break;
                    }
                }
                k += 1;
            }

            if !has_not_enforced {
                let label = if tok.is_word("PRIMARY") {
                    "PRIMARY KEY"
                } else if tok.is_word("FOREIGN") {
                    "FOREIGN KEY"
                } else {
                    "UNIQUE"
                };
                let suggestion = if tok.is_word("FOREIGN") {
                    "Add NOT ENFORCED to the FOREIGN KEY constraint.".to_string()
                } else {
                    format!("Add NONCLUSTERED NOT ENFORCED to the {label} constraint.")
                };
                push_diag(
                    "FAB003",
                    FabricTsqlSeverity::Error,
                    format!(
                        "{label} constraints in Fabric Warehouse must be declared NOT ENFORCED."
                    ),
                    Some(suggestion),
                    tok.start,
                    end_offset,
                );
            }
        }

        // --- FAB004: Cross-database writes (3-part target name) ---
        if tok.is_word("INSERT") {
            let mut target_idx = i + 1;
            if tokens.get(target_idx).is_some_and(|t| t.is_word("TOP")) {
                target_idx += 1;
                if tokens
                    .get(target_idx)
                    .is_some_and(|t| t.kind == TokKind::LParen)
                {
                    target_idx = skip_parens(&tokens, target_idx);
                } else {
                    target_idx += 1;
                }
                if tokens.get(target_idx).is_some_and(|t| t.is_word("PERCENT")) {
                    target_idx += 1;
                }
            }
            if tokens.get(target_idx).is_some_and(|t| t.is_word("INTO")) {
                target_idx += 1;
            }
            if let Some((s, e)) = three_part_name_span(&tokens, target_idx) {
                push_diag(
                    "FAB004",
                    FabricTsqlSeverity::Error,
                    "Cross-database INSERT is not supported in Fabric Warehouse (only cross-database reads are allowed).".to_string(),
                    Some("Connect to the target Warehouse or use a two-part schema.table target in the current database.".to_string()),
                    s,
                    e,
                );
            }
        } else if tok.is_word("UPDATE") && is_statement_boundary(&tokens, i) {
            let mut target_idx = i + 1;
            if tokens.get(target_idx).is_some_and(|t| t.is_word("TOP")) {
                target_idx += 1;
                if tokens
                    .get(target_idx)
                    .is_some_and(|t| t.kind == TokKind::LParen)
                {
                    target_idx = skip_parens(&tokens, target_idx);
                } else {
                    target_idx += 1;
                }
                if tokens.get(target_idx).is_some_and(|t| t.is_word("PERCENT")) {
                    target_idx += 1;
                }
            }
            if let Some((s, e)) = three_part_name_span(&tokens, target_idx) {
                push_diag(
                    "FAB004",
                    FabricTsqlSeverity::Error,
                    "Cross-database UPDATE is not supported in Fabric Warehouse (only cross-database reads are allowed).".to_string(),
                    Some("Run the UPDATE against the target Warehouse directly.".to_string()),
                    s,
                    e,
                );
            }
        } else if tok.is_word("DELETE") && is_statement_boundary(&tokens, i) {
            let mut target_idx = i + 1;
            if tokens.get(target_idx).is_some_and(|t| t.is_word("TOP")) {
                target_idx += 1;
                if tokens
                    .get(target_idx)
                    .is_some_and(|t| t.kind == TokKind::LParen)
                {
                    target_idx = skip_parens(&tokens, target_idx);
                } else {
                    target_idx += 1;
                }
                if tokens.get(target_idx).is_some_and(|t| t.is_word("PERCENT")) {
                    target_idx += 1;
                }
            }
            if tokens.get(target_idx).is_some_and(|t| t.is_word("FROM")) {
                target_idx += 1;
            }
            if let Some((s, e)) = three_part_name_span(&tokens, target_idx) {
                push_diag(
                    "FAB004",
                    FabricTsqlSeverity::Error,
                    "Cross-database DELETE is not supported in Fabric Warehouse (only cross-database reads are allowed).".to_string(),
                    Some("Run the DELETE against the target Warehouse directly.".to_string()),
                    s,
                    e,
                );
            }
        } else if tok.is_word("INTO")
            && (i == 0 || !tokens[i - 1].is_word("INSERT") && !tokens[i - 1].is_word("MERGE"))
            && let Some((s, e)) = three_part_name_span(&tokens, i + 1)
        {
            push_diag(
                "FAB004",
                FabricTsqlSeverity::Error,
                "Cross-database SELECT ... INTO is not supported in Fabric Warehouse (only cross-database reads are allowed).".to_string(),
                Some("Write to a two-part schema.table target in the active Warehouse.".to_string()),
                s,
                e,
            );
        }

        // --- FAB005: MERGE statement caveats ---
        if tok.is_word("MERGE") && is_statement_boundary(&tokens, i) {
            push_diag(
                "FAB005",
                FabricTsqlSeverity::Warning,
                "MERGE has limited / preview restrictions in Fabric Warehouse (e.g. OUTPUT clause, complex actions, or concurrency limits).".to_string(),
                Some("Verify target Fabric Warehouse MERGE support or split into explicit UPDATE + INSERT statements.".to_string()),
                tok.start,
                tok.end,
            );
        }

        // --- FAB007: CREATE [UNIQUE] [CLUSTERED | NONCLUSTERED] INDEX ---
        if tok.is_word("CREATE") {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| t.is_word("UNIQUE")) {
                j += 1;
            }
            if tokens
                .get(j)
                .is_some_and(|t| t.is_word("CLUSTERED") || t.is_word("NONCLUSTERED"))
            {
                j += 1;
            }
            if let Some(idx_tok) = tokens.get(j)
                && idx_tok.is_word("INDEX")
            {
                push_diag(
                    "FAB007",
                    FabricTsqlSeverity::Error,
                    "Explicit B-tree indexes (CLUSTERED / NONCLUSTERED INDEX) are not supported in Fabric Warehouse.".to_string(),
                    Some("Remove CREATE INDEX; Fabric Warehouse manages Delta/Parquet storage layout automatically.".to_string()),
                    tok.start,
                    idx_tok.end,
                );
            }
        }

        // --- FAB008: Read-only Lakehouse SQL Analytics Endpoint ---
        if mode == FabricSqlMode::SqlAnalyticsEndpoint && is_statement_boundary(&tokens, i) {
            if tok.is_word("INSERT")
                || tok.is_word("UPDATE")
                || tok.is_word("DELETE")
                || tok.is_word("MERGE")
            {
                push_diag(
                    "FAB008",
                    FabricTsqlSeverity::Error,
                    format!(
                        "{} is not allowed on a Lakehouse SQL Analytics Endpoint (tables are read-only).",
                        tok.upper
                    ),
                    Some(
                        "Run writes through Spark/Notebooks, Dataflows, or a Fabric Warehouse."
                            .to_string(),
                    ),
                    tok.start,
                    tok.end,
                );
            } else if tok.is_word("TRUNCATE")
                && tokens.get(i + 1).is_some_and(|t| t.is_word("TABLE"))
            {
                push_diag(
                    "FAB008",
                    FabricTsqlSeverity::Error,
                    "TRUNCATE TABLE is not allowed on a Lakehouse SQL Analytics Endpoint (tables are read-only).".to_string(),
                    Some("Modify Lakehouse Delta tables via Spark or a Fabric Warehouse.".to_string()),
                    tok.start,
                    tokens[i + 1].end,
                );
            } else if (tok.is_word("CREATE") || tok.is_word("DROP") || tok.is_word("ALTER"))
                && tokens.get(i + 1).is_some_and(|t| t.is_word("TABLE"))
            {
                push_diag(
                    "FAB008",
                    FabricTsqlSeverity::Error,
                    format!(
                        "{} TABLE is not allowed on a Lakehouse SQL Analytics Endpoint (tables are read-only).",
                        tok.upper
                    ),
                    Some("Use a Fabric Warehouse for T-SQL table DDL, or create Delta tables in the Lakehouse via Spark.".to_string()),
                    tok.start,
                    tokens[i + 1].end,
                );
            }
        }

        // --- FAB006: Unsupported data types in DDL / CAST / CONVERT / DECLARE ---
        // 1) CREATE TABLE <name> ( <col> <type> ... )
        if tok.is_word("CREATE") && tokens.get(i + 1).is_some_and(|t| t.is_word("TABLE")) {
            let mut j = i + 2;
            // Skip multipart table name until '(' or ';'
            while j < len
                && tokens[j].kind != TokKind::LParen
                && tokens[j].kind != TokKind::Semicolon
            {
                j += 1;
            }
            if j < len && tokens[j].kind == TokKind::LParen {
                scan_column_list_types(&tokens, j, &mut |t, sev, msg, sug| {
                    push_diag(
                        "FAB006",
                        sev,
                        msg.to_string(),
                        Some(sug.to_string()),
                        t.start,
                        t.end,
                    );
                });
            }
        }
        // 2) ALTER TABLE ... ALTER COLUMN <col> <type> | ADD <col> <type>
        if tok.is_word("ALTER") && tokens.get(i + 1).is_some_and(|t| t.is_word("COLUMN")) {
            if let Some(type_tok) = tokens.get(i + 3)
                && let Some((sev, msg, sug)) = check_unsupported_type(type_tok)
            {
                push_diag(
                    "FAB006",
                    sev,
                    msg.to_string(),
                    Some(sug.to_string()),
                    type_tok.start,
                    type_tok.end,
                );
            }
        } else if tok.is_word("ADD")
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.is_ident_like() && !t.is_word("CONSTRAINT"))
            && let Some(type_tok) = tokens.get(i + 2)
            && let Some((sev, msg, sug)) = check_unsupported_type(type_tok)
        {
            push_diag(
                "FAB006",
                sev,
                msg.to_string(),
                Some(sug.to_string()),
                type_tok.start,
                type_tok.end,
            );
        }
        // 3) CAST(... AS <type>) / TRY_CAST(... AS <type>)
        if (tok.is_word("CAST") || tok.is_word("TRY_CAST"))
            && tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen)
        {
            let mut depth = 1usize;
            let mut j = i + 2;
            while j < len && depth > 0 {
                match tokens[j].kind {
                    TokKind::LParen => depth += 1,
                    TokKind::RParen => depth -= 1,
                    _ if depth == 1 && tokens[j].is_word("AS") => {
                        if let Some(type_tok) = tokens.get(j + 1)
                            && let Some((sev, msg, sug)) = check_unsupported_type(type_tok)
                        {
                            push_diag(
                                "FAB006",
                                sev,
                                msg.to_string(),
                                Some(sug.to_string()),
                                type_tok.start,
                                type_tok.end,
                            );
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        // 4) CONVERT(<type>, ...) / TRY_CONVERT(<type>, ...)
        if (tok.is_word("CONVERT") || tok.is_word("TRY_CONVERT"))
            && tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen)
            && let Some(type_tok) = tokens.get(i + 2)
            && let Some((sev, msg, sug)) = check_unsupported_type(type_tok)
        {
            push_diag(
                "FAB006",
                sev,
                msg.to_string(),
                Some(sug.to_string()),
                type_tok.start,
                type_tok.end,
            );
        }
        // 5) DECLARE @var <type>
        if tok.kind == TokKind::Word
            && tok.upper.starts_with('@')
            && !tok.upper.starts_with("@@")
            && let Some(type_tok) = tokens.get(i + 1)
            && let Some((sev, msg, sug)) = check_unsupported_type(type_tok)
        {
            push_diag(
                "FAB006",
                sev,
                msg.to_string(),
                Some(sug.to_string()),
                type_tok.start,
                type_tok.end,
            );
        }

        i += 1;
    }

    diags
}

fn skip_parens(tokens: &[Tok], lparen_idx: usize) -> usize {
    let mut depth = 0usize;
    let mut j = lparen_idx;
    while j < tokens.len() {
        match tokens[j].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    j
}

fn scan_column_list_types<F>(tokens: &[Tok], lparen_idx: usize, on_unsupported: &mut F)
where
    F: FnMut(&Tok, FabricTsqlSeverity, &'static str, &'static str),
{
    let mut depth = 1usize;
    let mut j = lparen_idx + 1;
    let mut at_item_start = true;
    while j < tokens.len() && depth > 0 {
        let tk = &tokens[j];
        match tk.kind {
            TokKind::LParen => {
                depth += 1;
                at_item_start = false;
            }
            TokKind::RParen => {
                depth -= 1;
                at_item_start = false;
            }
            TokKind::Comma if depth == 1 => {
                at_item_start = true;
            }
            _ if depth == 1 && at_item_start => {
                at_item_start = false;
                let is_table_constraint = tk.is_word("CONSTRAINT")
                    || tk.is_word("PRIMARY")
                    || tk.is_word("FOREIGN")
                    || tk.is_word("UNIQUE")
                    || tk.is_word("CHECK")
                    || tk.is_word("INDEX");
                if !is_table_constraint
                    && tk.is_ident_like()
                    && let Some(type_tok) = tokens.get(j + 1)
                    && let Some((sev, msg, sug)) = check_unsupported_type(type_tok)
                {
                    on_unsupported(type_tok, sev, msg, sug);
                }
            }
            _ => {}
        }
        j += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intellisense::complete;

    #[test]
    fn query_insights_catalog_has_all_documented_views_and_dmvs() {
        let tables = fabric_query_insights_tables();
        let names: Vec<String> = tables
            .iter()
            .map(|t| format!("{}.{}", t.schema.as_deref().unwrap_or(""), t.name))
            .collect();
        for expected in [
            "queryinsights.exec_requests_history",
            "queryinsights.frequently_run_queries",
            "queryinsights.long_running_queries",
            "queryinsights.exec_sessions_history",
            "queryinsights.exec_connections_history",
            "sys.dm_exec_requests",
            "sys.dm_exec_sessions",
            "sys.dm_exec_connections",
        ] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
        let history = tables
            .iter()
            .find(|t| t.name == "exec_requests_history")
            .unwrap();
        assert_eq!(history.columns.len(), 20);
        assert!(
            history
                .columns
                .contains(&"distributed_statement_id".to_string())
        );
        assert!(
            history
                .columns
                .contains(&"data_scanned_remote_storage_mb".to_string())
        );
    }

    #[test]
    fn intellisense_completes_queryinsights_tables_and_aliased_columns() {
        let empty_catalog = CompletionCatalog::default();

        // 1. Schema dot completes queryinsights.* views
        let sql1 = "SELECT * FROM queryinsights.";
        let items1 = complete(sql1, sql1.len(), &empty_catalog);
        let labels1: Vec<&str> = items1.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels1.iter().any(|l| l.contains("exec_requests_history")),
            "expected exec_requests_history in {labels1:?}"
        );
        assert!(
            labels1.iter().any(|l| l.contains("long_running_queries")),
            "expected long_running_queries in {labels1:?}"
        );

        // 2. Alias dot completes columns of queryinsights.exec_requests_history
        let sql2 = "SELECT e. FROM queryinsights.exec_requests_history e";
        let cursor2 = "SELECT e.".len();
        let items2 = complete(sql2, cursor2, &empty_catalog);
        let labels2: Vec<&str> = items2.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels2.iter().any(|l| l.contains("total_elapsed_time_ms")),
            "expected total_elapsed_time_ms in {labels2:?}"
        );
        assert!(
            labels2.iter().any(|l| l.contains("result_cache_hit")),
            "expected result_cache_hit in {labels2:?}"
        );

        // 3. Schema prefix completes queryinsights
        let sql3 = "SELECT * FROM queryins";
        let items3 = complete(sql3, sql3.len(), &empty_catalog);
        assert!(
            items3.iter().any(|i| i.label == "queryinsights"),
            "expected queryinsights schema completion"
        );
    }

    #[test]
    fn lint_fab001_triggers() {
        let sql = "CREATE TRIGGER dbo.tr_orders ON dbo.orders AFTER INSERT AS BEGIN SELECT 1; END;";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "FAB001" && d.severity == FabricTsqlSeverity::Error)
        );
        assert_eq!(diags[0].line, 1);
        assert_eq!(diags[0].column, 1);
    }

    #[test]
    fn lint_fab002_identity_columns() {
        let sql = "CREATE TABLE dbo.t (\n    id INT IDENTITY(1, 1) NOT NULL\n);";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        let d = diags.iter().find(|d| d.code == "FAB002").unwrap();
        assert_eq!(d.severity, FabricTsqlSeverity::Error);
        assert_eq!(d.line, 2);
        assert_eq!(d.column, 12);
    }

    #[test]
    fn lint_fab003_enforced_vs_not_enforced_constraints() {
        let bad = "CREATE TABLE dbo.t (id INT NOT NULL PRIMARY KEY, code VARCHAR(10) UNIQUE);";
        let diags_bad = lint_fabric_tsql(bad, FabricSqlMode::Warehouse);
        assert_eq!(diags_bad.iter().filter(|d| d.code == "FAB003").count(), 2);

        let good = "CREATE TABLE dbo.t (\n\
                    id INT NOT NULL,\n\
                    CONSTRAINT PK_t PRIMARY KEY NONCLUSTERED (id) NOT ENFORCED\n\
                    );";
        let diags_good = lint_fabric_tsql(good, FabricSqlMode::Warehouse);
        assert!(
            !diags_good.iter().any(|d| d.code == "FAB003"),
            "unexpected FAB003: {diags_good:?}"
        );
    }

    #[test]
    fn lint_fab004_cross_database_writes_only() {
        let sql = "\
INSERT INTO other_wh.dbo.orders (id) VALUES (1);
UPDATE other_wh.dbo.orders SET id = 2;
DELETE FROM other_wh.dbo.orders WHERE id = 2;
SELECT * INTO other_wh.dbo.copy_orders FROM dbo.orders;
SELECT * FROM other_wh.dbo.orders;
INSERT INTO dbo.orders (id) VALUES (1);
";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        let fab004: Vec<_> = diags.iter().filter(|d| d.code == "FAB004").collect();
        assert_eq!(
            fab004.len(),
            4,
            "expected 4 cross-db write diagnostics: {fab004:?}"
        );
    }

    #[test]
    fn lint_fab005_merge_warning() {
        let sql = "MERGE INTO dbo.target AS t USING dbo.src AS s ON t.id = s.id WHEN MATCHED THEN UPDATE SET t.v = s.v;";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "FAB005" && d.severity == FabricTsqlSeverity::Warning)
        );
    }

    #[test]
    fn lint_fab006_unsupported_data_types_and_no_false_positives() {
        let sql = "\
CREATE TABLE dbo.t (
    id INT,
    payload XML,
    raw_doc TEXT,
    price MONEY,
    flag TINYINT
);
SELECT xml, text, money, timestamp FROM dbo.logs;
";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        let fab006: Vec<_> = diags.iter().filter(|d| d.code == "FAB006").collect();
        assert_eq!(fab006.len(), 4, "got {fab006:?}");
        assert_eq!(
            fab006
                .iter()
                .filter(|d| d.severity == FabricTsqlSeverity::Error)
                .count(),
            3
        );
        assert_eq!(
            fab006
                .iter()
                .filter(|d| d.severity == FabricTsqlSeverity::Warning)
                .count(),
            1
        );
    }

    #[test]
    fn lint_fab007_explicit_indexes() {
        let sql = "CREATE NONCLUSTERED INDEX IX_orders ON dbo.orders (order_date);";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "FAB007" && d.severity == FabricTsqlSeverity::Error)
        );
    }

    #[test]
    fn lint_fab008_sql_analytics_endpoint_read_only() {
        let sql = "\
INSERT INTO dbo.orders VALUES (1);
CREATE TABLE dbo.staging (id INT);
SELECT * FROM dbo.orders;
";
        let wh_diags = lint_fabric_tsql(sql, FabricSqlMode::Warehouse);
        assert!(!wh_diags.iter().any(|d| d.code == "FAB008"));

        let ep_diags = lint_fabric_tsql(sql, FabricSqlMode::SqlAnalyticsEndpoint);
        let fab008: Vec<_> = ep_diags.iter().filter(|d| d.code == "FAB008").collect();
        assert_eq!(fab008.len(), 2, "got {fab008:?}");
    }

    #[test]
    fn lint_ignores_strings_and_comments() {
        let sql = "\
-- CREATE TRIGGER dbo.nope ON dbo.t AFTER INSERT AS SELECT 1;
/* CREATE TABLE dbo.x (id INT IDENTITY(1,1), payload XML); */
SELECT 'CREATE NONCLUSTERED INDEX IX_x ON dbo.t(a); INSERT INTO db.dbo.t VALUES (1);' AS txt;
";
        let diags = lint_fabric_tsql(sql, FabricSqlMode::SqlAnalyticsEndpoint);
        assert!(
            diags.is_empty(),
            "expected no diagnostics inside comments/strings: {diags:?}"
        );
    }
}
