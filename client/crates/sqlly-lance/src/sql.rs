use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use arrow_array::RecordBatch;
use datafusion::catalog::{
    CatalogProvider, CatalogProviderList, MemoryCatalogProvider, MemoryCatalogProviderList,
    MemorySchemaProvider,
};
use datafusion::datasource::MemTable;
use datafusion::execution::session_state::{SessionState, SessionStateBuilder};
use datafusion::prelude::{SessionConfig, SessionContext};
use datafusion::sql::parser::{DFParser, Statement as DFStatement};
use datafusion::sql::sqlparser::ast::{
    ObjectName, Query, Select, Statement, TableFactor, Visit, Visitor,
};
use futures::TryStreamExt;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use tokio_util::sync::CancellationToken;

use crate::adapter::LanceAdapter;
use crate::error::{LanceError, Result};
use crate::model::{
    CapabilityKind, MAX_SCAN_LIMIT, MAX_SQL_BYTES, MAX_SQL_TABLES, RunProvenance, SqlOperation,
    SqlProvenance, SqlRequest, SqlResult, SqlTable,
};
use crate::stream::{BatchStream, cancellable};

#[path = "sql_udf.rs"]
mod udf;

/// Extracts the non-CTE single-part table names referenced by a single SQL
/// statement, preserving first-seen spelling and deduplicating case-insensitively.
/// Returns an empty list for table-less queries such as `SELECT 1`.
pub fn referenced_tables(sql: &str) -> Result<Vec<String>> {
    if sql.trim().is_empty() {
        return Err(LanceError::invalid_input("sql", "SQL must not be empty"));
    }
    if sql.len() > MAX_SQL_BYTES {
        return Err(LanceError::invalid_input(
            "sql",
            format!("SQL exceeds the {MAX_SQL_BYTES}-byte limit"),
        ));
    }
    let mut statements = DFParser::parse_sql(sql).map_err(LanceError::datafusion("parse SQL"))?;
    if statements.len() != 1 {
        return Err(LanceError::unsafe_sql(
            "exactly one SQL statement is allowed",
        ));
    }
    let statement = statements
        .pop_front()
        .ok_or_else(|| LanceError::invalid_input("sql", "a SQL statement is required"))?;
    let ast = match &statement {
        DFStatement::Statement(stmt) => stmt.as_ref(),
        DFStatement::Explain(explain) => match explain.statement.as_ref() {
            DFStatement::Statement(stmt) => stmt.as_ref(),
            _ => return Ok(Vec::new()),
        },
        _ => return Ok(Vec::new()),
    };
    let mut collector = TableReferenceCollector {
        ctes: HashSet::new(),
        seen: HashSet::new(),
        tables: Vec::new(),
    };
    let _ = ast.visit(&mut collector);
    Ok(collector.tables)
}

struct TableReferenceCollector {
    ctes: HashSet<String>,
    seen: HashSet<String>,
    tables: Vec<String>,
}

impl Visitor for TableReferenceCollector {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.ctes.insert(normalized_identifier(&cte.alias.name));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        if let TableFactor::Table {
            name, args: None, ..
        } = factor
            && let [part] = name.0.as_slice()
            && let Some(ident) = part.as_ident()
            && !self.ctes.contains(&normalized_identifier(ident))
        {
            let lower = ident.value.to_lowercase();
            if self.seen.insert(lower) {
                self.tables.push(ident.value.clone());
            }
        }
        ControlFlow::Continue(())
    }
}

pub(crate) fn validate(request: &SqlRequest) -> Result<SqlOperation> {
    if request.sql.trim().is_empty() {
        return Err(LanceError::invalid_input("sql", "SQL must not be empty"));
    }
    if request.sql.len() > MAX_SQL_BYTES {
        return Err(LanceError::invalid_input(
            "sql",
            format!("SQL exceeds the {MAX_SQL_BYTES}-byte limit"),
        ));
    }
    if request.tables.len() > MAX_SQL_TABLES {
        return Err(LanceError::invalid_input(
            "tables",
            format!("no more than {MAX_SQL_TABLES} tables may be registered"),
        ));
    }

    let mut registered = HashSet::new();
    for table in &request.tables {
        validate_name("table", &table.table)?;
        let registration_name = table.registration_name();
        validate_name("alias", registration_name)?;
        if registration_name.contains('.') {
            return Err(LanceError::invalid_input(
                "alias",
                "a SQL registration name must be a single identifier",
            ));
        }
        if table.version == Some(0) {
            return Err(LanceError::invalid_input(
                "version",
                "dataset versions start at 1",
            ));
        }
        if !registered.insert(registration_name.to_lowercase()) {
            return Err(LanceError::invalid_input(
                "tables",
                format!("duplicate SQL registration name `{registration_name}`"),
            ));
        }
    }

    let mut statements =
        DFParser::parse_sql(&request.sql).map_err(LanceError::datafusion("parse SQL"))?;
    if statements.len() != 1 {
        return Err(LanceError::unsafe_sql(
            "exactly one SQL statement is allowed",
        ));
    }
    let statement = statements
        .pop_front()
        .ok_or_else(|| LanceError::invalid_input("sql", "a SQL statement is required"))?;
    let (operation, statement) = match &statement {
        DFStatement::Statement(statement) => {
            let operation = match statement.as_ref() {
                Statement::Query(_) => SqlOperation::Query,
                Statement::Explain {
                    analyze: false,
                    query_plan: false,
                    estimate: false,
                    options: None,
                    statement: inner,
                    ..
                } if matches!(inner.as_ref(), Statement::Query(_)) => SqlOperation::Explain,
                Statement::Explain { analyze: true, .. } => {
                    return Err(LanceError::unsafe_sql("EXPLAIN ANALYZE is not allowed"));
                }
                Statement::Explain { .. } => {
                    return Err(LanceError::unsafe_sql(
                        "only EXPLAIN of one SELECT query without utility options is allowed",
                    ));
                }
                _ => {
                    return Err(LanceError::unsafe_sql(
                        "only SELECT queries and EXPLAIN are allowed",
                    ));
                }
            };
            (operation, statement.as_ref())
        }
        DFStatement::Explain(explain) => {
            if explain.options.analyze {
                return Err(LanceError::unsafe_sql("EXPLAIN ANALYZE is not allowed"));
            }
            if explain.options.analyze_level.is_some()
                || explain.options.analyze_categories.is_some()
            {
                return Err(LanceError::unsafe_sql(
                    "EXPLAIN ANALYZE options are not allowed",
                ));
            }
            match explain.statement.as_ref() {
                DFStatement::Statement(statement)
                    if matches!(statement.as_ref(), Statement::Query(_)) =>
                {
                    (SqlOperation::Explain, statement.as_ref())
                }
                _ => {
                    return Err(LanceError::unsafe_sql(
                        "only EXPLAIN of one SELECT query is allowed",
                    ));
                }
            }
        }
        _ => {
            return Err(LanceError::unsafe_sql(
                "only SELECT queries and EXPLAIN are allowed",
            ));
        }
    };

    let mut validator = SqlValidator {
        registered,
        ctes: HashSet::new(),
    };
    if let ControlFlow::Break(error) = statement.visit(&mut validator) {
        return Err(*error);
    }
    Ok(operation)
}

fn validate_name(parameter: &'static str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(LanceError::invalid_input(
            parameter,
            "names must not be empty",
        ));
    }
    if name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(LanceError::invalid_input(
            parameter,
            "path separators and traversal segments are not allowed",
        ));
    }
    Ok(())
}

struct SqlValidator {
    registered: HashSet<String>,
    ctes: HashSet<String>,
}

impl SqlValidator {
    fn relation_allowed(&self, relation: &ObjectName) -> bool {
        let [part] = relation.0.as_slice() else {
            return false;
        };
        let Some(identifier) = part.as_ident() else {
            return false;
        };
        self.registered.contains(&identifier.value.to_lowercase())
            || self.ctes.contains(&normalized_identifier(identifier))
    }
}

/// Applies DataFusion's identifier normalization: unquoted identifiers fold to lowercase while
/// quoted identifiers keep their exact spelling. CTE definitions and references must use the same
/// rule, or a quoted CTE such as `"Recent"` would never match its own reference.
fn normalized_identifier(identifier: &datafusion::sql::sqlparser::ast::Ident) -> String {
    if identifier.quote_style.is_some() {
        identifier.value.clone()
    } else {
        identifier.value.to_lowercase()
    }
}

impl Visitor for SqlValidator {
    type Break = Box<LanceError>;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Self::Break> {
        match statement {
            Statement::Query(_) => ControlFlow::Continue(()),
            Statement::Explain {
                analyze: false,
                query_plan: false,
                estimate: false,
                options: None,
                ..
            } => ControlFlow::Continue(()),
            _ => ControlFlow::Break(Box::new(LanceError::unsafe_sql(
                "DDL, DML, EXPLAIN ANALYZE, and utility statements are not allowed",
            ))),
        }
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if !query.locks.is_empty()
            || query.for_clause.is_some()
            || query.settings.is_some()
            || query.format_clause.is_some()
            || !query.pipe_operators.is_empty()
        {
            return ControlFlow::Break(Box::new(LanceError::unsafe_sql(
                "locking, output, settings, and pipe query clauses are not allowed",
            )));
        }
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.ctes.insert(normalized_identifier(&cte.alias.name));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<Self::Break> {
        if select.into.is_some() || !select.lateral_views.is_empty() {
            return ControlFlow::Break(Box::new(LanceError::unsafe_sql(
                "SELECT INTO and lateral views are not allowed",
            )));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        match factor {
            TableFactor::Table {
                args: None,
                with_hints,
                version: None,
                with_ordinality: false,
                partitions,
                json_path: None,
                sample: None,
                index_hints,
                ..
            } if with_hints.is_empty() && partitions.is_empty() && index_hints.is_empty() => {
                ControlFlow::Continue(())
            }
            TableFactor::Derived {
                lateral: false,
                sample: None,
                ..
            }
            | TableFactor::NestedJoin { .. } => ControlFlow::Continue(()),
            _ => ControlFlow::Break(Box::new(LanceError::unsafe_sql(
                "table functions, external tables, and relation modifiers are not allowed",
            ))),
        }
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        if self.relation_allowed(relation) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(Box::new(LanceError::unsafe_sql(format!(
                "relation `{relation}` is not a registered table or CTE"
            ))))
        }
    }
}

pub(crate) fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

static SCOPED_STATE_TEMPLATE: OnceLock<SessionState> = OnceLock::new();

pub(crate) fn scoped_context() -> SessionContext {
    let template = SCOPED_STATE_TEMPLATE.get_or_init(|| {
        SessionStateBuilder::new_with_default_features()
            .with_table_function_list(Vec::new())
            .with_file_formats(Vec::new())
            .with_config(SessionConfig::new().with_information_schema(false))
            .build()
    });
    let catalogs = Arc::new(MemoryCatalogProviderList::new());
    let default_catalog = Arc::new(MemoryCatalogProvider::new());
    let _ = default_catalog.register_schema("public", Arc::new(MemorySchemaProvider::new()));
    catalogs.register_catalog("datafusion".to_owned(), default_catalog);
    let state = SessionStateBuilder::new_from_existing(template.clone())
        .with_catalog_list(catalogs)
        .build();
    let ctx = SessionContext::new_with_state(state);
    udf::register_vector_udfs(&ctx);
    ctx
}

impl LanceAdapter {
    /// Executes a scoped DataFusion SQL query joining Lance tables against
    /// caller-provided in-memory Arrow `RecordBatch` tables (e.g. results from
    /// PostgreSQL/SQLite) and/or local Parquet files in the same `SessionContext`.
    ///
    /// Vector similarity UDFs (`cosine_distance`, `cosine_similarity`,
    /// `l2_distance`, `dot_product`, `hamming_distance`) are automatically
    /// registered.
    pub async fn query_sql_with_external_tables(
        &self,
        sql: &str,
        limit: usize,
        external_tables: Vec<(String, Vec<RecordBatch>)>,
        parquet_tables: Vec<(String, PathBuf)>,
        cancellation: &CancellationToken,
    ) -> Result<SqlResult> {
        if limit == 0 || limit > MAX_SCAN_LIMIT {
            return Err(LanceError::invalid_input(
                "limit",
                format!("SQL limit must be in 1..={MAX_SCAN_LIMIT}"),
            ));
        }
        self.capabilities
            .require_read(CapabilityKind::SqlSelect, "run SQL")?;

        let mut external_names = HashSet::new();
        let mut all_sql_tables = Vec::new();
        for (name, batches) in &external_tables {
            validate_name("external_tables", name)?;
            if name.contains('.') {
                return Err(LanceError::invalid_input(
                    "external_tables",
                    "external table registration name must be a single identifier",
                ));
            }
            if batches.is_empty() {
                return Err(LanceError::invalid_input(
                    "external_tables",
                    format!("external table `{name}` must contain at least one RecordBatch"),
                ));
            }
            if !external_names.insert(name.to_lowercase()) {
                return Err(LanceError::invalid_input(
                    "external_tables",
                    format!("duplicate external table name `{name}`"),
                ));
            }
            all_sql_tables.push(SqlTable::new(name.clone()));
        }
        for (name, _) in &parquet_tables {
            validate_name("parquet_tables", name)?;
            if name.contains('.') {
                return Err(LanceError::invalid_input(
                    "parquet_tables",
                    "parquet table registration name must be a single identifier",
                ));
            }
            if !external_names.insert(name.to_lowercase()) {
                return Err(LanceError::invalid_input(
                    "parquet_tables",
                    format!("duplicate table registration name `{name}`"),
                ));
            }
            all_sql_tables.push(SqlTable::new(name.clone()));
        }

        let referenced = referenced_tables(sql)?;
        let mut lance_tables = Vec::new();
        for name in referenced {
            if !external_names.contains(&name.to_lowercase()) {
                lance_tables.push(SqlTable::new(name.clone()));
                all_sql_tables.push(SqlTable::new(name));
            }
        }

        let validation_request = SqlRequest::new(sql.to_owned(), all_sql_tables);
        let operation = validate(&validation_request)?;
        if operation == SqlOperation::Explain {
            self.capabilities
                .require_read(CapabilityKind::Explain, "explain SQL")?;
        }

        let lance_request = SqlRequest::new(sql.to_owned(), lance_tables);
        let scoped = self.sql_context(&lance_request, cancellation).await?;
        let resolved_tables = scoped.tables;
        let context = scoped.context;

        for (name, batches) in external_tables {
            let schema = batches[0].schema();
            let provider = MemTable::try_new(schema, vec![batches]).map_err(
                LanceError::datafusion("register external RecordBatch table"),
            )?;
            context
                .register_table(&name, Arc::new(provider))
                .map_err(LanceError::datafusion("register external table"))?;
        }

        for (name, path) in parquet_tables {
            let batches = cancellable(
                async move {
                    tokio::task::spawn_blocking(move || read_parquet_batches(&path))
                        .await
                        .map_err(|e| {
                            LanceError::invalid_input(
                                "parquet_tables",
                                format!("parquet reader task failed: {e}"),
                            )
                        })?
                },
                cancellation,
            )
            .await?;
            let (schema, batch_vec) = batches;
            let provider = MemTable::try_new(schema, vec![batch_vec])
                .map_err(LanceError::datafusion("register parquet table"))?;
            context
                .register_table(&name, Arc::new(provider))
                .map_err(LanceError::datafusion("register parquet table"))?;
        }

        let dataframe = cancellable(
            async {
                let df = context
                    .sql(sql)
                    .await
                    .map_err(LanceError::datafusion("plan SQL"))?;
                if operation == SqlOperation::Query {
                    df.limit(0, Some(limit))
                        .map_err(LanceError::datafusion("limit SQL"))
                } else {
                    Ok(df)
                }
            },
            cancellation,
        )
        .await?;
        let stream = cancellable(
            async {
                dataframe
                    .execute_stream()
                    .await
                    .map_err(LanceError::datafusion("execute SQL"))
            },
            cancellation,
        )
        .await?;
        let schema = stream.schema();
        let stream = stream.map_err(LanceError::datafusion("read SQL batch"));
        Ok(SqlResult {
            schema,
            provenance: SqlProvenance {
                run: RunProvenance {
                    backend: self.backend(),
                    sdk: self.capabilities.sdk.clone(),
                    tables: resolved_tables,
                },
                operation,
            },
            stream: BatchStream::cancellable(stream, cancellation.clone()),
        })
    }
}

fn read_parquet_batches(
    path: &std::path::Path,
) -> Result<(arrow_schema::SchemaRef, Vec<RecordBatch>)> {
    let file = std::fs::File::open(path).map_err(|source| LanceError::InvalidInput {
        parameter: "parquet_tables",
        reason: format!("failed to open parquet file `{}`: {source}", path.display()),
    })?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
        LanceError::invalid_input(
            "parquet_tables",
            format!(
                "failed to read parquet metadata for `{}`: {e}",
                path.display()
            ),
        )
    })?;
    let schema = builder.schema().clone();
    let reader = builder.build().map_err(|e| {
        LanceError::invalid_input(
            "parquet_tables",
            format!(
                "failed to build parquet reader for `{}`: {e}",
                path.display()
            ),
        )
    })?;
    let mut batches = Vec::new();
    for batch in reader {
        batches.push(batch.map_err(LanceError::arrow("read parquet batch"))?);
    }
    Ok((schema, batches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SqlTable;

    fn request(sql: &str) -> SqlRequest {
        SqlRequest::new(sql, vec![SqlTable::new("items")])
    }

    #[test]
    fn accepts_scoped_read_queries() {
        for sql in [
            "SELECT id FROM items WHERE id > 1",
            "WITH selected AS (SELECT id FROM items) SELECT count(*) FROM selected",
            "SELECT a.id, row_number() OVER (ORDER BY a.id) FROM items a JOIN items b ON a.id = b.id",
            "EXPLAIN SELECT id FROM items",
            "SELECT 1",
        ] {
            assert!(validate(&request(sql)).is_ok(), "should accept: {sql}");
        }
    }

    #[test]
    fn quoted_cte_names_match_their_references() {
        for sql in [
            r#"WITH "Recent" AS (SELECT id FROM items) SELECT * FROM "Recent""#,
            r#"WITH "recent" AS (SELECT id FROM items) SELECT * FROM recent"#,
            "WITH Recent AS (SELECT id FROM items) SELECT * FROM RECENT",
            r#"WITH Recent AS (SELECT id FROM items) SELECT * FROM "recent""#,
        ] {
            assert!(validate(&request(sql)).is_ok(), "should accept: {sql}");
        }
        for sql in [
            r#"WITH "Recent" AS (SELECT id FROM items) SELECT * FROM recent"#,
            r#"WITH Recent AS (SELECT id FROM items) SELECT * FROM "Recent""#,
        ] {
            assert!(validate(&request(sql)).is_err(), "should reject: {sql}");
        }
    }

    #[test]
    fn rejects_unsafe_or_unregistered_sql() {
        for sql in [
            "SELECT * FROM items; SELECT * FROM items",
            "DELETE FROM items",
            "CREATE EXTERNAL TABLE x STORED AS CSV LOCATION '/tmp/x.csv'",
            "EXPLAIN ANALYZE SELECT * FROM items",
            "SELECT * FROM read_parquet('/tmp/secrets.parquet')",
            "SELECT * FROM other_table",
            "SELECT * FROM datafusion.public.items",
            "SELECT * INTO copied FROM items",
            "SELECT * FROM items FOR UPDATE",
        ] {
            assert!(validate(&request(sql)).is_err(), "should reject: {sql}");
        }
    }

    #[tokio::test]
    async fn cached_scoped_contexts_do_not_share_registered_tables() {
        let ctx_a = scoped_context();
        let ctx_b = scoped_context();
        let batch = arrow_array::RecordBatch::new_empty(Arc::new(arrow_schema::Schema::new(vec![
            arrow_schema::Field::new("id", arrow_schema::DataType::Int32, false),
        ])));
        ctx_a.register_batch("ephemeral_only_a", batch).unwrap();
        assert!(ctx_a.table_exist("ephemeral_only_a").unwrap());
        assert!(!ctx_b.table_exist("ephemeral_only_a").unwrap());
    }

    fn build_f32_embedding_batch() -> RecordBatch {
        use arrow_array::{FixedSizeListArray, Float32Array, Int64Array, StringArray};
        use arrow_schema::{DataType, Field, Schema};

        let ids = Int64Array::from(vec![1, 2, 3, 4]);
        let titles = StringArray::from(vec!["x-axis", "y-axis", "neg-x", "zero"]);
        let values = Float32Array::from(vec![
            1.0, 0.0, 0.0, // id 1: identical to [1,0,0]
            0.0, 1.0, 0.0, // id 2: orthogonal
            -1.0, 0.0, 0.0, // id 3: opposite
            0.0, 0.0, 0.0, // id 4: zero norm
        ]);
        let field = Arc::new(Field::new("item", DataType::Float32, true));
        let embeddings = FixedSizeListArray::try_new(field.clone(), 3, Arc::new(values), None)
            .expect("fixed size list");
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("title", DataType::Utf8, false),
            Field::new("embedding", DataType::FixedSizeList(field, 3), false),
        ]));
        RecordBatch::try_new(
            schema,
            vec![Arc::new(ids), Arc::new(titles), Arc::new(embeddings)],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn vector_udfs_support_make_array_json_strings_and_zero_norm() {
        use arrow_array::cast::AsArray;
        use arrow_array::types::{Float64Type, Int64Type};

        let ctx = scoped_context();
        ctx.register_batch("docs", build_f32_embedding_batch())
            .unwrap();

        // 1. JSON string literal with ORDER BY cosine_distance
        let batches = ctx
            .sql(
                "SELECT id, \
                        cosine_distance(embedding, '[1.0, 0.0, 0.0]') AS cos_dist, \
                        cosine_similarity(embedding, '[1.0, 0.0, 0.0]') AS cos_sim, \
                        l2_distance(embedding, make_array(1.0, 0.0, 0.0)) AS l2_dist, \
                        dot_product(embedding, make_array(2.0, 3.0, 0.0)) AS dot_val \
                 FROM docs \
                 ORDER BY id",
            )
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();

        let batch = &batches[0];
        let ids = batch.column(0).as_primitive::<Int64Type>();
        let cos_dist = batch.column(1).as_primitive::<Float64Type>();
        let cos_sim = batch.column(2).as_primitive::<Float64Type>();
        let l2_dist = batch.column(3).as_primitive::<Float64Type>();
        let dot_val = batch.column(4).as_primitive::<Float64Type>();

        assert_eq!(ids.values(), &[1, 2, 3, 4]);

        // id 1: [1, 0, 0] vs [1, 0, 0]
        assert!((cos_dist.value(0) - 0.0).abs() < 1e-6);
        assert!((cos_sim.value(0) - 1.0).abs() < 1e-6);
        assert!((l2_dist.value(0) - 0.0).abs() < 1e-6);
        assert!((dot_val.value(0) - 2.0).abs() < 1e-6);

        // id 2: [0, 1, 0] vs [1, 0, 0]
        assert!((cos_dist.value(1) - 1.0).abs() < 1e-6);
        assert!((cos_sim.value(1) - 0.0).abs() < 1e-6);
        assert!((l2_dist.value(1) - 2.0_f64.sqrt()).abs() < 1e-6);
        assert!((dot_val.value(1) - 3.0).abs() < 1e-6);

        // id 3: [-1, 0, 0] vs [1, 0, 0]
        assert!((cos_dist.value(2) - 2.0).abs() < 1e-6);
        assert!((cos_sim.value(2) - (-1.0)).abs() < 1e-6);
        assert!((l2_dist.value(2) - 2.0).abs() < 1e-6);
        assert!((dot_val.value(2) - (-2.0)).abs() < 1e-6);

        // id 4: [0, 0, 0] zero-norm — must never produce NaN
        assert!(!cos_dist.value(3).is_nan());
        assert!(!cos_sim.value(3).is_nan());
        assert!((cos_dist.value(3) - 1.0).abs() < 1e-6);
        assert!((cos_sim.value(3) - 0.0).abs() < 1e-6);
        assert!((l2_dist.value(3) - 1.0).abs() < 1e-6);
        assert!((dot_val.value(3) - 0.0).abs() < 1e-6);

        // 2. Scalar-to-scalar evaluation without a table
        let scalar_batches = ctx
            .sql(
                "SELECT cosine_distance('[1, 0]', '[0, 1]') AS d, \
                        cosine_similarity('[1, 0]', '[1, 0]') AS s, \
                        l2_distance('[0, 0]', '[3, 4]') AS l2, \
                        dot_product('[2, 3]', '[4, 5]') AS dp",
            )
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let sb = &scalar_batches[0];
        assert!((sb.column(0).as_primitive::<Float64Type>().value(0) - 1.0).abs() < 1e-9);
        assert!((sb.column(1).as_primitive::<Float64Type>().value(0) - 1.0).abs() < 1e-9);
        assert!((sb.column(2).as_primitive::<Float64Type>().value(0) - 5.0).abs() < 1e-9);
        assert!((sb.column(3).as_primitive::<Float64Type>().value(0) - 23.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn vector_udfs_handle_list_columns_nulls_and_errors() {
        use arrow_array::Array;
        use arrow_array::builder::{Float64Builder, ListBuilder};
        use arrow_array::cast::AsArray;
        use arrow_array::types::Float64Type;
        use arrow_schema::{Field, Schema};

        let mut list_builder = ListBuilder::new(Float64Builder::new());
        list_builder.values().append_slice(&[3.0, 4.0]);
        list_builder.append(true);
        list_builder.append(false); // NULL vector row
        let list_arr = list_builder.finish();

        let schema = Arc::new(Schema::new(vec![Field::new(
            "vec",
            list_arr.data_type().clone(),
            true,
        )]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(list_arr)]).unwrap();

        let ctx = scoped_context();
        ctx.register_batch("vecs", batch).unwrap();

        let out = ctx
            .sql("SELECT l2_distance(vec, '[0.0, 0.0]') AS norm FROM vecs")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let norms = out[0].column(0).as_primitive::<Float64Type>();
        assert!((norms.value(0) - 5.0).abs() < 1e-9);
        assert!(norms.is_null(1));

        // Dimension mismatch errors cleanly
        let mismatch = ctx
            .sql("SELECT cosine_distance(vec, '[1.0, 2.0, 3.0]') FROM vecs")
            .await
            .unwrap()
            .collect()
            .await;
        assert!(mismatch.is_err());

        // Invalid JSON vector string errors cleanly
        let bad_json = ctx
            .sql("SELECT cosine_distance(vec, 'not-a-vector') FROM vecs")
            .await
            .unwrap()
            .collect()
            .await;
        assert!(bad_json.is_err());
    }

    #[tokio::test]
    async fn cross_engine_join_lancedb_parquet_and_sqlite_record_batch() {
        use arrow_array::cast::AsArray;
        use arrow_array::types::{Float64Type, Int32Type, Int64Type};
        use arrow_array::{BooleanArray, Int32Array, Int64Array, StringArray};
        use arrow_schema::{DataType, Field, Schema};
        use futures::StreamExt;
        use parquet::arrow::ArrowWriter;

        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();

        // 1. Create a real embedded LanceDB table with vector embeddings
        let lancedb_conn = lancedb::connect(db_dir.to_str().unwrap())
            .execute()
            .await
            .unwrap();
        let docs_batch = build_f32_embedding_batch();
        lancedb_conn
            .create_table("docs", docs_batch)
            .execute()
            .await
            .unwrap();

        // 2. Write a real Parquet file to disk
        let parquet_path = dir.path().join("categories.parquet");
        let parquet_schema = Arc::new(Schema::new(vec![
            Field::new("doc_id", DataType::Int64, false),
            Field::new("category", DataType::Utf8, false),
            Field::new("priority", DataType::Int32, false),
        ]));
        let parquet_batch = RecordBatch::try_new(
            parquet_schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(StringArray::from(vec!["ml", "db", "ops", "misc"])),
                Arc::new(Int32Array::from(vec![10, 20, 30, 40])),
            ],
        )
        .unwrap();
        {
            let file = std::fs::File::create(&parquet_path).unwrap();
            let mut writer = ArrowWriter::try_new(file, parquet_schema, None).unwrap();
            writer.write(&parquet_batch).unwrap();
            writer.close().unwrap();
        }

        // 3. Populate a real SQLite database and materialize a RecordBatch from it
        let sqlite_conn = rusqlite::Connection::open_in_memory().unwrap();
        sqlite_conn
            .execute_batch(
                "CREATE TABLE owners (doc_id INTEGER NOT NULL, owner TEXT NOT NULL, published INTEGER NOT NULL);
                 INSERT INTO owners VALUES (1, 'alice', 1), (2, 'bob', 1), (3, 'carol', 0), (4, 'dave', 1);",
            )
            .unwrap();
        let mut stmt = sqlite_conn
            .prepare("SELECT doc_id, owner, published FROM owners ORDER BY doc_id")
            .unwrap();
        let mut doc_ids = Vec::new();
        let mut owners = Vec::new();
        let mut published = Vec::new();
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                ))
            })
            .unwrap();
        for row in rows {
            let (id, owner, is_pub) = row.unwrap();
            doc_ids.push(id);
            owners.push(owner);
            published.push(is_pub);
        }
        let sqlite_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("doc_id", DataType::Int64, false),
                Field::new("owner", DataType::Utf8, false),
                Field::new("published", DataType::Boolean, false),
            ])),
            vec![
                Arc::new(Int64Array::from(doc_ids)),
                Arc::new(StringArray::from(owners)),
                Arc::new(BooleanArray::from(published)),
            ],
        )
        .unwrap();

        // 4. Open LanceAdapter and run a 3-way cross-engine join with vector distance ordering
        let token = CancellationToken::new();
        let adapter = LanceAdapter::open(&db_dir).await.unwrap();
        let mut result = adapter
            .query_sql_with_external_tables(
                "SELECT d.id, d.title, c.category, c.priority, o.owner, \
                        cosine_distance(d.embedding, '[1.0, 0.0, 0.0]') AS dist, \
                        cosine_similarity(d.embedding, '[1.0, 0.0, 0.0]') AS sim \
                 FROM docs d \
                 JOIN categories c ON d.id = c.doc_id \
                 JOIN owners o ON d.id = o.doc_id \
                 WHERE o.published = true \
                 ORDER BY dist ASC, d.id ASC \
                 LIMIT 2",
                100,
                vec![("owners".to_owned(), vec![sqlite_batch])],
                vec![("categories".to_owned(), parquet_path)],
                &token,
            )
            .await
            .unwrap();

        let mut collected = Vec::new();
        while let Some(batch) = result.stream.next().await {
            collected.push(batch.unwrap());
        }
        let total_rows: usize = collected.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(total_rows, 2);

        let batch = &collected[0];
        let out_ids = batch.column(0).as_primitive::<Int64Type>();
        let out_cats = batch.column(2).as_string::<i32>();
        let out_prios = batch.column(3).as_primitive::<Int32Type>();
        let out_owners = batch.column(4).as_string::<i32>();
        let out_dists = batch.column(5).as_primitive::<Float64Type>();
        let out_sims = batch.column(6).as_primitive::<Float64Type>();

        // Closest published doc is id=1 (dist=0.0), next is id=2 (dist=1.0)
        assert_eq!(out_ids.value(0), 1);
        assert_eq!(out_cats.value(0), "ml");
        assert_eq!(out_prios.value(0), 10);
        assert_eq!(out_owners.value(0), "alice");
        assert!((out_dists.value(0) - 0.0).abs() < 1e-6);
        assert!((out_sims.value(0) - 1.0).abs() < 1e-6);

        assert_eq!(out_ids.value(1), 2);
        assert_eq!(out_cats.value(1), "db");
        assert_eq!(out_prios.value(1), 20);
        assert_eq!(out_owners.value(1), "bob");
        assert!((out_dists.value(1) - 1.0).abs() < 1e-6);
        assert!((out_sims.value(1) - 0.0).abs() < 1e-6);
    }
}
