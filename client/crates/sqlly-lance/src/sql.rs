use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};

use datafusion::catalog::{
    CatalogProvider, CatalogProviderList, MemoryCatalogProvider, MemoryCatalogProviderList,
    MemorySchemaProvider,
};
use datafusion::execution::session_state::{SessionState, SessionStateBuilder};
use datafusion::prelude::{SessionConfig, SessionContext};
use datafusion::sql::parser::{DFParser, Statement as DFStatement};
use datafusion::sql::sqlparser::ast::{
    ObjectName, Query, Select, Statement, TableFactor, Visit, Visitor,
};

use crate::error::{LanceError, Result};
use crate::model::{MAX_SQL_BYTES, MAX_SQL_TABLES, SqlOperation, SqlRequest};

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
    SessionContext::new_with_state(state)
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
}
