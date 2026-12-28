//! Lance / LanceDB tools for agents. Vector and full-text searches never pass
//! through the SQL query path, so everything here opens the connection with
//! [`McpHost::session`] and returns rows through [`McpHost::protect_rows`]:
//! that is what applies production access, table rules and masking to them.

use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use sqlly_lance::search_modes::{FullTextSearchRequest, HybridSearchRequest};
use sqlly_lance::{
    CancellationToken, DistanceMetric, ExplainMode, ExplainRequest, ExplainTarget, FusionStrategy,
    LanceAdapter, RecordBatch, SearchMode, SearchRequest, SqlRequest, SqlTable,
    batches_to_json_rows, referenced_tables,
};

use super::host::{McpHost, Session};
use super::pii::{PiiPolicy, is_sensitive_column, mask_value};
use super::policy::MAX_CELL_CHARS_HARD_CAP;
use super::rate_limit::RateClass;
use super::rules::{MASKED, column_is_masked};
use super::windowing::clamp_limit;
use crate::masking::columns_for_ai_by_name;

/// Rows one search or query may return, whatever the policy allows.
const MAX_LANCE_ROWS: usize = 100;

/// An open Lance connection and the rules that apply to it.
struct LanceRead {
    session: Session,
    adapter: LanceAdapter,
    cancel: CancellationToken,
}

/// The read a table search amounts to, for the tenant-filter check.
fn as_select(table: &str, filter: Option<&str>) -> String {
    let from = format!("SELECT * FROM \"{}\"", table.replace('"', "\"\""));
    match filter.filter(|filter| !filter.trim().is_empty()) {
        Some(filter) => format!("{from} WHERE {filter}"),
        None => from,
    }
}

fn to_text(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| error.to_string())
}

async fn collect_rows<E: ToString>(
    mut stream: impl Stream<Item = Result<RecordBatch, E>> + Unpin,
) -> Result<Vec<Value>, String> {
    let mut batches = Vec::new();
    while let Some(batch) = stream.next().await {
        batches.push(batch.map_err(|error| error.to_string())?);
    }
    batches_to_json_rows(&batches).map_err(|error| error.to_string())
}

/// Masks `value` in place and says whether anything was hidden. Embeddings and
/// distances are not scanned for number patterns: a long float can look like a
/// phone number.
fn protect_value(
    value: &mut Value,
    column: &str,
    hidden: &dyn Fn(&str) -> bool,
    pii: &PiiPolicy,
) -> bool {
    if value.is_null() {
        return false;
    }
    if hidden(column) {
        *value = MASKED.into();
        return true;
    }
    let sensitive = pii.enabled && is_sensitive_column(column, pii);
    match value {
        Value::Object(fields) => {
            if sensitive {
                *value = MASKED.into();
                return true;
            }
            let mut masked = false;
            for (name, field) in fields {
                masked |= protect_value(field, name, hidden, pii);
            }
            masked
        }
        Value::Array(items) if !sensitive => {
            if items.iter().all(Value::is_number) {
                return false;
            }
            let mut masked = false;
            for item in items {
                masked |= protect_value(item, column, hidden, pii);
            }
            masked
        }
        Value::String(text) => {
            let (out, masked) = mask_value(text, Some(column), pii);
            *text = out;
            masked
        }
        Value::Number(number) if !sensitive && !number.is_f64() => {
            let (out, masked) = mask_value(&number.to_string(), Some(column), pii);
            if masked {
                *value = out.into();
            }
            masked
        }
        _ if sensitive => {
            *value = MASKED.into();
            true
        }
        _ => false,
    }
}

/// Hides anything shaped like personal data in text that has no column.
fn protect_text(value: &mut Value, pii: &PiiPolicy) {
    match value {
        Value::String(text) => *text = mask_value(text, None, pii).0,
        Value::Array(items) => items.iter_mut().for_each(|item| protect_text(item, pii)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| protect_text(field, pii)),
        _ => {}
    }
}

/// Shortens a cell to the policy's limit; long embeddings become text.
fn shorten(value: &mut Value, max_chars: usize) -> bool {
    let text = match value {
        Value::String(text) => std::mem::take(text),
        Value::Array(_) | Value::Object(_) => value.to_string(),
        _ => return false,
    };
    if text.chars().count() <= max_chars {
        if value.is_string() {
            *value = text.into();
        }
        return false;
    }
    let mut short: String = text.chars().take(max_chars).collect();
    short.push('…');
    *value = short.into();
    true
}

fn parse_metric(metric: Option<&str>) -> Result<DistanceMetric, String> {
    match metric.map(str::to_ascii_lowercase).as_deref() {
        None | Some("l2" | "euclidean") => Ok(DistanceMetric::L2),
        Some("cosine") => Ok(DistanceMetric::Cosine),
        Some("dot" | "dot_product") => Ok(DistanceMetric::Dot),
        Some("hamming") => Ok(DistanceMetric::Hamming),
        Some(other) => Err(format!(
            "unknown metric '{other}'; expected l2, cosine, dot, or hamming"
        )),
    }
}

impl LanceRead {
    async fn vector_column(
        &self,
        table: &str,
        version: Option<u64>,
        explicit: Option<String>,
    ) -> Result<String, String> {
        if let Some(column) = explicit.filter(|column| !column.trim().is_empty()) {
            return Ok(column);
        }
        let schema = self
            .adapter
            .schema(table, version, &self.cancel)
            .await
            .map_err(|error| error.to_string())?;
        match schema.vector_candidates.as_slice() {
            [only] => Ok(only.path.clone()),
            [] => Err(format!("table '{table}' has no vector columns")),
            many => {
                let names: Vec<_> = many.iter().map(|column| column.path.as_str()).collect();
                Err(format!(
                    "table '{table}' has multiple vector columns ({}); name one",
                    names.join(", ")
                ))
            }
        }
    }

    async fn text_column(
        &self,
        table: &str,
        version: Option<u64>,
        explicit: Option<String>,
    ) -> Result<String, String> {
        if let Some(column) = explicit.filter(|column| !column.trim().is_empty()) {
            return Ok(column);
        }
        let indexes = self
            .adapter
            .indexes(table, version, &self.cancel)
            .await
            .map_err(|error| error.to_string())?;
        let columns: Vec<String> = indexes
            .indices
            .into_iter()
            .filter(|index| {
                let kind = index.index_type.to_ascii_lowercase();
                kind.contains("fts") || kind.contains("inverted")
            })
            .flat_map(|index| index.columns)
            .collect();
        match columns.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(format!("table '{table}' has no full-text index")),
            many => Err(format!(
                "table '{table}' has multiple full-text columns ({}); name one",
                many.join(", ")
            )),
        }
    }
}

impl McpHost {
    /// Opens a Lance connection for reading `tables`, or says why an agent may
    /// not. `sql` is the read about to happen.
    async fn open_lance(
        &self,
        connection: &str,
        tables: &[String],
        sql: &str,
    ) -> Result<LanceRead, String> {
        // Lance has one database, `main`.
        let mut session = self.session(connection, Some("main"))?;
        if !session.profile.database_type.is_lance() {
            return Err(format!(
                "connection '{}' is a {:?} connection, not a Lance / LanceDB connection",
                session.profile.name, session.profile.database_type
            ));
        }
        if super::broker::needs_app(&session.profile) {
            return Err(
                "this connection is opened by the SQLLY app, which can only run SQL for you; use run_readonly_query"
                    .into(),
            );
        }
        for table in tables {
            Self::check_table_allowed(&session.tables, table)?;
        }
        self.run_guard(&session.profile, sql).await?;
        session.profile.enforce_read_only = true;
        let cancel = CancellationToken::new();
        let client =
            sqlly_engines::lance::open_client_cancellable(&session.profile, cancel.clone())
                .await
                .map_err(|error| error.to_string())?;
        Ok(LanceRead {
            session,
            adapter: client.adapter().clone(),
            cancel,
        })
    }

    async fn open_lance_table(
        &self,
        connection: &str,
        table: &str,
        filter: Option<&str>,
    ) -> Result<LanceRead, String> {
        self.open_lance(connection, &[table.to_owned()], &as_select(table, filter))
            .await
    }

    fn lance_limit(&self, requested: usize) -> usize {
        clamp_limit(Some(requested), self.policy().max_rows.min(MAX_LANCE_ROWS))
    }

    /// Applies masking and the cell limit to rows about to be returned, and
    /// names the masked columns.
    async fn protect_rows(
        &self,
        session: &Session,
        tables: &[String],
        sql: Option<&str>,
        rows: &mut [Value],
    ) -> Vec<String> {
        let mut columns: Vec<String> = Vec::new();
        for row in rows.iter().filter_map(Value::as_object) {
            for name in row.keys() {
                if !columns.contains(name) {
                    columns.push(name.clone());
                }
            }
        }
        // A renamed column is found through the statement that renamed it.
        let renamed = match sql {
            Some(sql) => {
                let own = &session.profile.masking;
                let traced = columns_for_ai_by_name(
                    session.profile.database_type,
                    &session.masking,
                    own,
                    sql,
                    &columns,
                );
                self.hide_traced(session, traced).await
            }
            None => vec![false; columns.len()],
        };
        let hidden = |name: &str| {
            tables
                .iter()
                .any(|table| column_is_masked(&session.masking, &session.profile, table, name))
        };
        let max_chars = self.policy().cell_char_limit.min(MAX_CELL_CHARS_HARD_CAP);
        let mut masked = Vec::new();
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            for (name, value) in row {
                let index = columns.iter().position(|column| column == name);
                let was_masked = if !value.is_null() && index.is_some_and(|index| renamed[index]) {
                    *value = MASKED.into();
                    true
                } else {
                    protect_value(value, name, &hidden, &session.pii)
                };
                if was_masked && !masked.contains(name) {
                    masked.push(name.clone());
                }
                shorten(value, max_chars);
            }
        }
        masked
    }

    pub async fn lance_table_overview(
        &self,
        connection: &str,
        table: &str,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self.open_lance_table(connection, table, None).await?;
            let overview = read
                .adapter
                .describe_table(table, version, &read.cancel)
                .await
                .map_err(|error| error.to_string())?;
            let text = to_text(&json!({
                "table": overview.table,
                "resolved_version": overview.resolved_version,
                "rows": format!("{:?}", overview.rows),
                "data_size": format!("{:?}", overview.data_size),
                "storage_location": overview.storage_location,
                "last_updated": overview.last_updated.map(|t| t.to_rfc3339()),
                "format_version": overview.format_version,
                "fragment_count": overview.fragment_count,
                "index_count": overview.index_count,
                "columns": overview.schema.arrow_schema.fields().iter().map(|f| json!({
                    "name": f.name(),
                    "type": f.data_type().to_string(),
                    "nullable": f.is_nullable(),
                })).collect::<Vec<_>>(),
                "vector_columns": overview.schema.vector_candidates.iter().map(|v| json!({
                    "path": v.path,
                    "dimensions": v.dimensions,
                    "element_type": v.element_type.to_string(),
                })).collect::<Vec<_>>(),
                "storage_summary": overview.storage_summary,
            }))?;
            Ok((text, None))
        });
        self.audited(
            "lance_table_overview",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    pub async fn lance_list_indexes(
        &self,
        connection: &str,
        table: &str,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self.open_lance_table(connection, table, None).await?;
            let report = read
                .adapter
                .indexes(table, version, &read.cancel)
                .await
                .map_err(|error| error.to_string())?;
            Ok((to_text(&report)?, None))
        });
        self.audited(
            "lance_list_indexes",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    pub async fn lance_list_versions(
        &self,
        connection: &str,
        table: &str,
        limit: usize,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self.open_lance_table(connection, table, None).await?;
            let mut versions = read
                .adapter
                .versions(table, &read.cancel)
                .await
                .map_err(|error| error.to_string())?
                .versions;
            let refs = read.adapter.list_refs(table, &read.cancel).await.ok();
            versions.sort_by_key(|v| std::cmp::Reverse(v.version));
            versions.truncate(limit.clamp(1, 200));
            let text = to_text(&json!({ "table": table, "versions": versions, "refs": refs }))?;
            Ok((text, None))
        });
        self.audited(
            "lance_list_versions",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn lance_vector_search(
        &self,
        connection: &str,
        table: &str,
        vector: Vec<f32>,
        column: Option<String>,
        limit: usize,
        metric: Option<String>,
        filter: Option<String>,
        prefilter: bool,
        exact: bool,
        nprobes: Option<u32>,
        refine_factor: Option<u32>,
        ef: Option<u32>,
        fast_search: bool,
        distance_range: Option<(Option<f32>, Option<f32>)>,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self
                .open_lance_table(connection, table, filter.as_deref())
                .await?;
            let column = read.vector_column(table, version, column).await?;
            let mut req = SearchRequest::new(table, column, vector);
            req.k = self.lance_limit(limit);
            req.metric = parse_metric(metric.as_deref())?;
            req.filter = filter;
            req.prefilter = prefilter;
            req.mode = search_mode(exact);
            req.nprobes = nprobes;
            req.refine_factor = refine_factor;
            req.ef = ef;
            req.fast_search = fast_search;
            req.distance_range = distance_range;
            req.version = version;
            let result = read
                .adapter
                .search(req, read.cancel.clone())
                .await
                .map_err(|error| error.to_string())?;
            let mut rows = collect_rows(result.stream).await?;
            let masked = self
                .protect_rows(&read.session, &[table.to_owned()], None, &mut rows)
                .await;
            let text = to_text(&json!({
                "table": table,
                "resolved_version": result.provenance.run.tables.first().map(|t| t.version),
                "row_count": rows.len(),
                "masked_columns": masked,
                "rows": rows,
            }))?;
            Ok((text, Some(rows.len())))
        });
        self.audited(
            "lance_vector_search",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn lance_fts_search(
        &self,
        connection: &str,
        table: &str,
        query: String,
        column: Option<String>,
        limit: usize,
        filter: Option<String>,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self
                .open_lance_table(connection, table, filter.as_deref())
                .await?;
            let column = read.text_column(table, version, column).await?;
            let mut req = FullTextSearchRequest::new(table, column, query);
            req.k = self.lance_limit(limit);
            req.filter = filter;
            req.version = version;
            let result = read
                .adapter
                .search_full_text(req, read.cancel.clone())
                .await
                .map_err(|error| error.to_string())?;
            let mut rows = collect_rows(result.stream).await?;
            let masked = self
                .protect_rows(&read.session, &[table.to_owned()], None, &mut rows)
                .await;
            let text = to_text(&json!({
                "table": table,
                "resolved_version": result.provenance.run.tables.first().map(|t| t.version),
                "row_count": rows.len(),
                "masked_columns": masked,
                "rows": rows,
            }))?;
            Ok((text, Some(rows.len())))
        });
        self.audited(
            "lance_fts_search",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn lance_explain_search(
        &self,
        connection: &str,
        table: &str,
        vector: Vec<f32>,
        column: Option<String>,
        limit: usize,
        metric: Option<String>,
        filter: Option<String>,
        prefilter: bool,
        exact: bool,
        nprobes: Option<u32>,
        refine_factor: Option<u32>,
        ef: Option<u32>,
        analyze: bool,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self
                .open_lance_table(connection, table, filter.as_deref())
                .await?;
            let column = read.vector_column(table, version, column).await?;
            let mut req = SearchRequest::new(table, column, vector);
            req.k = self.lance_limit(limit);
            req.metric = parse_metric(metric.as_deref())?;
            req.filter = filter;
            req.prefilter = prefilter;
            req.mode = search_mode(exact);
            req.nprobes = nprobes;
            req.refine_factor = refine_factor;
            req.ef = ef;
            req.version = version;
            let request = ExplainRequest {
                target: ExplainTarget::Search(req),
                mode: if analyze {
                    ExplainMode::Analyze
                } else {
                    ExplainMode::Plan
                },
                verbose: false,
            };
            let plan = read
                .adapter
                .explain(request, &read.cancel)
                .await
                .map_err(|error| error.to_string())?;
            Ok((to_text(&plan)?, None))
        });
        self.audited(
            "lance_explain_search",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn lance_hybrid_search(
        &self,
        connection: &str,
        table: &str,
        vector: Vec<f32>,
        query: String,
        vector_column: Option<String>,
        text_column: Option<String>,
        limit: usize,
        metric: Option<String>,
        rrf_k: Option<u32>,
        vector_weight: Option<f32>,
        filter: Option<String>,
        prefilter: bool,
        exact: bool,
        nprobes: Option<u32>,
        refine_factor: Option<u32>,
        ef: Option<u32>,
        fast_search: bool,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self
                .open_lance_table(connection, table, filter.as_deref())
                .await?;
            let vector_column = read.vector_column(table, version, vector_column).await?;
            let text_column = read.text_column(table, version, text_column).await?;
            let mut search = SearchRequest::new(table, vector_column, vector);
            search.k = self.lance_limit(limit);
            search.metric = parse_metric(metric.as_deref())?;
            search.filter = filter;
            search.prefilter = prefilter;
            search.mode = search_mode(exact);
            search.nprobes = nprobes;
            search.refine_factor = refine_factor;
            search.ef = ef;
            search.fast_search = fast_search;
            search.version = version;
            let mut req = HybridSearchRequest::new(search, text_column, query);
            if let Some(weight) = vector_weight {
                if !weight.is_finite() || !(0.0..=1.0).contains(&weight) {
                    return Err("vector_weight must be a finite float in 0.0..=1.0".to_owned());
                }
                req.fusion = Some(FusionStrategy::Linear {
                    vector_weight: weight,
                });
            } else if let Some(k) = rrf_k {
                if k == 0 {
                    return Err("rrf_k must be greater than zero".to_owned());
                }
                req.rrf.rank_constant = k;
                req.fusion = Some(FusionStrategy::Rrf { k: k as f32 });
            }
            let result = read
                .adapter
                .search_hybrid(req, read.cancel.clone())
                .await
                .map_err(|error| error.to_string())?;
            let mut rows = collect_rows(result.stream).await?;
            let masked = self
                .protect_rows(&read.session, &[table.to_owned()], None, &mut rows)
                .await;
            let text = to_text(&json!({
                "table": table,
                "resolved_version": result.provenance.run.tables.first().map(|t| t.version),
                "fusion": result.provenance.fusion.strategy,
                "row_count": rows.len(),
                "masked_columns": masked,
                "rows": rows,
            }))?;
            Ok((text, Some(rows.len())))
        });
        self.audited(
            "lance_hybrid_search",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn lance_diagnose_miss(
        &self,
        connection: &str,
        table: &str,
        vector: Vec<f32>,
        id_column: String,
        expected_id: String,
        vector_column: Option<String>,
        text_column: Option<String>,
        limit: usize,
        metric: Option<String>,
        filter: Option<String>,
        prefilter: bool,
        exact: bool,
        nprobes: Option<u32>,
        refine_factor: Option<u32>,
        ef: Option<u32>,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let read = self
                .open_lance_table(connection, table, filter.as_deref())
                .await?;
            let session = &read.session;
            // The report repeats record ids throughout, so a masked id column
            // cannot be used at all.
            if column_is_masked(&session.masking, &session.profile, table, &id_column)
                || (session.pii.enabled && is_sensitive_column(&id_column, &session.pii))
            {
                return Err(format!(
                    "refused: column `{id_column}` is masked, so it cannot identify records here"
                ));
            }
            let input = LanceDiagnoseMissInput {
                connection_label: connection.to_owned(),
                table: table.to_owned(),
                vector,
                vector_column,
                id_column,
                expected_id,
                text_column,
                limit: limit.clamp(1, MAX_LANCE_ROWS),
                metric: parse_metric(metric.as_deref())?,
                filter,
                prefilter,
                exact,
                nprobes,
                refine_factor,
                ef,
                version,
            };
            let mut diagnosis =
                diagnose_lance_miss(&read.adapter, input, read.cancel.clone()).await?;
            diagnosis.returned_hits.truncate(self.policy().max_rows);
            let rows = diagnosis.returned_hits.len();
            let mut report = serde_json::to_value(&diagnosis).map_err(|error| error.to_string())?;
            protect_text(&mut report, &session.pii);
            Ok((to_text(&report)?, Some(rows)))
        });
        self.audited(
            "lance_diagnose_miss",
            Some(connection),
            Some(table),
            None,
            work,
        )
        .await
    }

    pub async fn lance_sql(
        &self,
        connection: &str,
        sql: &str,
        limit: Option<usize>,
        version: Option<u64>,
    ) -> Result<String, String> {
        let work = Box::pin(async {
            self.check_rate_limit(RateClass::Query)?;
            let limit = clamp_limit(limit, self.policy().max_rows.min(MAX_LANCE_ROWS));
            let names = referenced_tables(sql).map_err(|error| error.to_string())?;
            let read = self.open_lance(connection, &names, sql).await?;
            Self::check_sql_tables_allowed(&read.session.tables, sql)?;
            let notes = self.tenant_notes(&read.session.profile, sql).await?;
            let tables = names
                .iter()
                .map(|name| SqlTable {
                    table: name.clone(),
                    alias: None,
                    version,
                })
                .collect();
            let result = read
                .adapter
                .execute_sql(SqlRequest::new(sql.to_owned(), tables), read.cancel.clone())
                .await
                .map_err(|error| error.to_string())?;
            let columns: Vec<String> = result
                .schema
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect();
            let mut rows = Vec::new();
            let mut truncated = false;
            let mut stream = result.stream;
            while let Some(batch) = stream.next().await {
                let batch = batch.map_err(|error| error.to_string())?;
                rows.extend(batches_to_json_rows(&[batch]).map_err(|error| error.to_string())?);
                if rows.len() > limit {
                    rows.truncate(limit);
                    truncated = true;
                    read.cancel.cancel();
                    break;
                }
            }
            let masked = self
                .protect_rows(&read.session, &names, Some(sql), &mut rows)
                .await;
            let text = to_text(&json!({
                "tables": result.provenance.run.tables,
                "columns": columns,
                "row_count": rows.len(),
                "truncated": truncated,
                "masked_columns": masked,
                "notes": notes,
                "rows": rows,
            }))?;
            Ok((text, Some(rows.len())))
        });
        self.audited("lance_sql", Some(connection), None, Some(sql), work)
            .await
    }
}

fn search_mode(exact: bool) -> SearchMode {
    if exact {
        SearchMode::Exact
    } else {
        SearchMode::Approximate
    }
}

#[derive(Debug, Clone)]
pub struct LanceDiagnoseMissInput {
    pub connection_label: String,
    pub table: String,
    pub vector: Vec<f32>,
    pub vector_column: Option<String>,
    pub id_column: String,
    pub expected_id: String,
    pub text_column: Option<String>,
    pub limit: usize,
    pub metric: sqlly_lance::DistanceMetric,
    pub filter: Option<String>,
    pub prefilter: bool,
    pub exact: bool,
    pub nprobes: Option<u32>,
    pub refine_factor: Option<u32>,
    pub ef: Option<u32>,
    pub version: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LanceDiagnoseHit {
    pub rank: usize,
    pub id: String,
    pub distance: Option<f64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LanceDiagnoseMissResult {
    pub table: String,
    pub resolved_version: u64,
    pub expected_id: String,
    pub id_column: String,
    pub vector_column: String,
    pub verdict: String,
    pub suspected_blockers: Vec<String>,
    pub returned_hits: Vec<LanceDiagnoseHit>,
    pub target_record: serde_json::Value,
    pub tree: sqlly_retrieval::detective::EvidenceTree,
    pub checks: Vec<sqlly_retrieval::DiagnosticEvidence>,
    pub counterfactual_queries: Vec<sqlly_retrieval::detective::CounterfactualQuery>,
}

pub async fn diagnose_lance_miss(
    adapter: &sqlly_lance::LanceAdapter,
    input: LanceDiagnoseMissInput,
    cancel: sqlly_lance::CancellationToken,
) -> Result<LanceDiagnoseMissResult, String> {
    use sqlly_retrieval::detective::{
        CHECK_TARGET_EXISTS, CHECK_TARGET_TEXT, CHECK_TARGET_VECTOR, DetectiveCase, DetectiveTarget,
    };
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId,
        EngineProvenance, ExecutionMode, FilterSpec, FilterStage, Modality, ModelId, ModelRef,
        QueryId, RecordId, ResolvedDataset, RunId, RunProvenance, SearchHit, SearchIntent,
        SearchOutcome, SearchRun, VectorMetric, VectorNormalization,
    };

    if input.expected_id.trim().is_empty() {
        return Err("expected_id must not be empty".to_owned());
    }
    if input.id_column.trim().is_empty() {
        return Err("id_column must not be empty".to_owned());
    }
    if input.vector.is_empty() {
        return Err("vector must not be empty".to_owned());
    }
    if input.vector.iter().any(|v| !v.is_finite()) {
        return Err("vector values must all be finite floats".to_owned());
    }

    let schema = adapter
        .schema(&input.table, input.version, &cancel)
        .await
        .map_err(|error| error.to_string())?;
    let resolved_version = schema.resolved_version;
    let vector_column = match input.vector_column.filter(|c| !c.trim().is_empty()) {
        Some(col) => col,
        None => match schema.vector_candidates.as_slice() {
            [only] => only.path.clone(),
            [] => return Err(format!("table '{}' has no vector columns", input.table)),
            many => {
                let names = many
                    .iter()
                    .map(|v| v.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "table '{}' has multiple vector columns ({names}); pass vector_column",
                    input.table
                ));
            }
        },
    };

    let top_k = input.limit.clamp(1, 100);
    let mut search_req = sqlly_lance::SearchRequest::new(
        input.table.clone(),
        vector_column.clone(),
        input.vector.clone(),
    );
    search_req.k = top_k;
    search_req.metric = input.metric;
    search_req.filter = input.filter.clone();
    search_req.prefilter = input.prefilter;
    search_req.mode = if input.exact {
        sqlly_lance::SearchMode::Exact
    } else {
        sqlly_lance::SearchMode::Approximate
    };
    search_req.nprobes = input.nprobes;
    search_req.refine_factor = input.refine_factor;
    search_req.ef = input.ef;
    search_req.version = Some(resolved_version);

    let search_res = adapter
        .search(search_req, cancel.clone())
        .await
        .map_err(|error| error.to_string())?;
    let mut batches = Vec::new();
    let mut stream = search_res.stream;
    while let Some(batch) = futures::StreamExt::next(&mut stream).await {
        batches.push(batch.map_err(|error| error.to_string())?);
    }
    let rows = sqlly_lance::batches_to_json_rows(&batches).map_err(|error| error.to_string())?;

    let mut returned_hits = Vec::with_capacity(rows.len());
    let mut search_hits = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let id_str = match row.get(&input.id_column) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(serde_json::Value::Bool(b)) => b.to_string(),
            Some(serde_json::Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let distance = row.get("_distance").and_then(|v| v.as_f64());
        returned_hits.push(LanceDiagnoseHit {
            rank: idx + 1,
            id: id_str.clone(),
            distance,
        });
        if !id_str.is_empty() {
            search_hits.push(SearchHit::new(RecordId::from(id_str), distance));
        }
    }

    let dataset_id = DatasetId::from(format!("{}:{}", input.connection_label, input.table));
    let dataset_ref = DatasetRef::new(
        dataset_id.clone(),
        sqlly_retrieval::ConnectionId(input.connection_label.clone()),
        input.table.clone(),
        DatasetSelector::Version(resolved_version),
    );
    let model = ModelRef::new(
        ModelId::from("raw-query-vector"),
        "lance-diagnose",
        "raw-vector",
        "v1",
        Modality::Text,
        input.vector.len(),
        VectorNormalization::None,
        EmbeddingSpaceId::from("raw-vector-space"),
    );
    let vector_metric = match input.metric {
        sqlly_lance::DistanceMetric::L2 => VectorMetric::Euclidean,
        sqlly_lance::DistanceMetric::Cosine => VectorMetric::Cosine,
        sqlly_lance::DistanceMetric::Dot => VectorMetric::DotProduct,
        sqlly_lance::DistanceMetric::Hamming => VectorMetric::Hamming,
    };
    let mut intent = SearchIntent::raw_vector(
        dataset_ref,
        model.clone(),
        vector_column.clone(),
        vector_metric,
        input.vector.iter().map(|&v| f64::from(v)).collect(),
        top_k,
    );
    let execution_mode = if input.exact {
        ExecutionMode::Exact
    } else {
        ExecutionMode::Approximate
    };
    intent.execution = execution_mode;
    if let Some(expr) = input.filter.filter(|f| !f.trim().is_empty()) {
        intent.filters.push(FilterSpec {
            expression: expr,
            stage: if input.prefilter {
                FilterStage::PreFilter
            } else {
                FilterStage::PostFilter
            },
        });
    }
    if let Some(n) = input.nprobes {
        intent
            .index_params
            .insert("nprobes".to_owned(), serde_json::json!(n));
    }
    if let Some(r) = input.refine_factor {
        intent
            .index_params
            .insert("refine_factor".to_owned(), serde_json::json!(r));
    }
    if let Some(e) = input.ef {
        intent
            .index_params
            .insert("ef".to_owned(), serde_json::json!(e));
    }

    let resolved = ResolvedDataset::new(dataset_id, resolved_version).with_corpus(
        vector_column.clone(),
        CorpusEmbeddingRef::new(model, "lance-corpus"),
    );
    let actual_execution = match search_res.provenance.execution {
        sqlly_lance::SearchExecution::Exact => ExecutionMode::Exact,
        _ => execution_mode,
    };
    let provenance = RunProvenance::Engine(EngineProvenance::new(
        "lance",
        search_res.provenance.run.sdk.lance.clone(),
        "sqlly-lance",
        env!("CARGO_PKG_VERSION"),
        actual_execution,
    ));
    let run = SearchRun::new(
        RunId::from("diagnose-miss"),
        QueryId::from("diagnose-miss-query"),
        intent,
        resolved,
        provenance,
        None,
        SearchOutcome::succeeded(search_hits),
        Vec::new(),
    )
    .map_err(|error| error.to_string())?;

    let mut target = DetectiveTarget::new(
        RecordId::from(input.expected_id.clone()),
        input.id_column.clone(),
    );
    if let Some(text_col) = input.text_column.filter(|c| !c.trim().is_empty()) {
        target = target.with_text_column(text_col);
    }
    let case = DetectiveCase::new(run, target).map_err(|error| error.to_string())?;
    let report = crate::retrieval_lab::detective::diagnose_lance(adapter, case, cancel)
        .await
        .map_err(|error| error.to_string())?;

    let tree = report.tree();
    let suspected_blockers: Vec<String> = tree
        .blockers()
        .into_iter()
        .map(|b| b.check_id.as_str().to_owned())
        .collect();
    let found_in_original = returned_hits.iter().any(|h| h.id == input.expected_id);
    let verdict = if found_in_original {
        "found_in_top_k".to_owned()
    } else if !suspected_blockers.is_empty() {
        format!("missed: {}", suspected_blockers.join(", "))
    } else {
        "missed: inconclusive".to_owned()
    };

    let target_record = serde_json::json!({
        "exists": report.evidence_for(CHECK_TARGET_EXISTS).and_then(|e| e.actual.clone()),
        "vector": report.evidence_for(CHECK_TARGET_VECTOR).and_then(|e| e.actual.clone()),
        "text": report.evidence_for(CHECK_TARGET_TEXT).and_then(|e| e.actual.clone()),
    });

    Ok(LanceDiagnoseMissResult {
        table: input.table,
        resolved_version,
        expected_id: input.expected_id,
        id_column: input.id_column,
        vector_column,
        verdict,
        suspected_blockers,
        returned_hits,
        target_record,
        tree,
        checks: report.evidence().to_vec(),
        counterfactual_queries: report.counterfactual_queries().to_vec(),
    })
}
