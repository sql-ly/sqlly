//! Completion orchestration. `complete` decides which resolution path a
//! request takes — alias slot, dotted object path, or the general
//! keyword/object/column mix — and delegates to the focused submodules:
//!
//! - [`scan`]: lightweight SQL scanner (literals/comments skipped, paren
//!   depth tracked)
//! - [`context`]: clause-context detection + FROM/JOIN table-ref extraction
//! - [`dotted`]: `schema.table.column` dotted-path resolution
//! - [`query_local`]: aliases, in-query parameters, query-scoped columns
//! - [`filesystem`]: items from the filesystem object model
//! - [`text`]: cursor prefix / previous-word helpers

mod context;
mod ddl;
mod dotted;
mod filesystem;
mod query_local;
mod return_statement;
pub(crate) mod scan;
mod text;

#[cfg(test)]
mod testutil;

use sqlly_core::ObjectKind;
use std::fmt::Write;

use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use crate::intellisense::builtins::{BuiltinCatalog, builtins, builtins_for};
use crate::intellisense::catalog::SymbolSnapshot;
use crate::intellisense::score::{
    PreparedQuery, finalize_completion_items, push_match, push_scored, qualified_column_score,
    qualified_object_score, reset_push_cap_state,
};
use crate::intellisense::types::{
    CompletionCatalog, CompletionItem, CompletionKind, CompletionSource,
};

pub use context::{at_drop_table_name, join_awaiting_on, join_condition_without_on};
#[allow(unused_imports)]
pub(crate) use context::{
    detect_clause_context, detect_clause_context_for, looks_like_keyword, query_table_refs,
    query_table_refs_in_statement, query_table_refs_in_statement_for,
};
use ddl::ddl_items_in_statement_for_server;
pub use ddl::{DDL_KINDS, ddl_items, ddl_items_for_server};
use dotted::{DottedPrefix, add_dotted_items};
use filesystem::add_filesystem_items;
pub use query_local::query_aliases;
use query_local::{
    AliasContext, add_columns_from_query_tables, add_cte_source_items_for, add_join_key_items,
    add_query_local_items_for, add_script_table_drop_items, alias_context_for,
    has_matching_query_refs,
};
pub use return_statement::return_items;
use return_statement::return_items_in_statement;
pub use text::current_prefix;
use text::previous_word;

/// Bitmask of [`CompletionKind`]s allowed by policy, enabling pushdown into
/// [`complete_prepared`] so disallowed kinds (such as thousands of tables in
/// `WHERE` / `ORDER BY` / `GROUP BY` / `HAVING` / `ValueLiteral` / `Parameter`)
/// are never scored or materialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllowedKindsMask(u32);

impl AllowedKindsMask {
    pub const ALL: Self = Self(u32::MAX);

    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub fn insert(&mut self, kind: CompletionKind) {
        self.0 |= 1u32 << (kind as u32);
    }

    #[inline]
    pub const fn allows(self, kind: CompletionKind) -> bool {
        (self.0 & (1u32 << (kind as u32))) != 0
    }
}

/// Which path inside [`complete_prepared`] produced the items, so the services
/// pipeline avoids re-running dedicated slot detectors or re-replacing builtin
/// functions a second time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionSlotOutcome {
    General,
    AtAt,
    SetStatement,
    ReturnStatement,
    Ddl,
}

/// Result of [`complete_prepared`].
pub struct PreparedCompletion {
    pub items: Vec<CompletionItem>,
    pub outcome: CompletionSlotOutcome,
}

pub fn complete(sql: &str, cursor: usize, catalog: &CompletionCatalog) -> Vec<CompletionItem> {
    complete_for_server(sql, cursor, catalog, DatabaseType::SqlServer)
}

/// [`complete`] for the concrete server a connection talks to (selects
/// ClickHouse's catalog, DDL types/engines/codecs, table functions, and
/// scanner rules instead of MySQL's).
pub fn complete_for_server(
    sql: &str,
    cursor: usize,
    catalog: &CompletionCatalog,
    server: DatabaseType,
) -> Vec<CompletionItem> {
    complete_prepared_for_server(sql, cursor, catalog, server, AllowedKindsMask::ALL, None).items
}

/// Statement-scoped, dialect-aware, policy-pushdown completion entry point.
///
/// Computes (or reuses) `statement_region(sql, cursor, dialect)` ONCE so all
/// statement-local analyses operate on the active statement slice instead of
/// re-lexing and re-splitting the entire script 15–25× per keystroke, while
/// preserving script-wide features (temp tables, declared `@parameters`, and
/// `DROP TABLE` script tables).
pub fn complete_prepared(
    sql: &str,
    cursor: usize,
    catalog: &CompletionCatalog,
    dialect: Dialect,
    allowed_kinds: AllowedKindsMask,
    stmt_region: Option<std::ops::Range<usize>>,
) -> PreparedCompletion {
    complete_prepared_for_server(
        sql,
        cursor,
        catalog,
        dialect.default_database_type(),
        allowed_kinds,
        stmt_region,
    )
}

/// Server-typed [`complete_prepared`]: distinguishes servers that share a
/// parser [`Dialect`] family (such as `DatabaseType::ClickHouse` vs
/// `DatabaseType::MySql`).
pub fn complete_prepared_for_server(
    sql: &str,
    cursor: usize,
    catalog: &CompletionCatalog,
    server: DatabaseType,
    allowed_kinds: AllowedKindsMask,
    stmt_region: Option<std::ops::Range<usize>>,
) -> PreparedCompletion {
    let dialect = server.family();
    reset_push_cap_state();
    let cursor = cursor.min(sql.len());
    let region =
        stmt_region.unwrap_or_else(|| crate::intellisense::statement_region(sql, cursor, dialect));
    let stmt_start = region.start.min(sql.len());
    let stmt_end = region.end.min(sql.len()).max(stmt_start);
    let stmt_sql = &sql[stmt_start..stmt_end];
    let rel_cursor = cursor.saturating_sub(stmt_start).min(stmt_sql.len());

    // Preserve original case: the fuzzy ranker uses interior capitals
    // (camelCase chunks) to detect explicit camel intent (`SaOr`, `SSO`).
    // Lowercasing here would erase that signal.
    let prefix = current_prefix(stmt_sql, rel_cursor).to_string();
    if server == DatabaseType::Oracle
        && let Some(items) = oracle_optimizer_hint_items(stmt_sql, rel_cursor)
    {
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::General,
        };
    }
    if let Some(items) = at_at_items_for_server(server, stmt_sql, rel_cursor) {
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::AtAt,
        };
    }
    // After a session-settings head (`SET ▏`) only the settable names apply.
    if let Some(mut items) = crate::intellisense::set_statement_items(dialect, stmt_sql, rel_cursor)
    {
        if stmt_start > 0 {
            for item in &mut items {
                if let Some((s, e)) = &mut item.replace_span {
                    *s += stmt_start;
                    *e += stmt_start;
                }
            }
        }
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::SetStatement,
        };
    }
    // A DDL head (`ALTER TABLE ▏`, a column's type, a key's column list)
    // takes one specific thing per slot — never the query path's functions.
    if let Some(mut items) =
        ddl_items_in_statement_for_server(server, sql, cursor, stmt_sql, rel_cursor, catalog)
    {
        if stmt_start > 0 {
            for item in &mut items {
                if let Some((s, e)) = &mut item.replace_span {
                    *s += stmt_start;
                    *e += stmt_start;
                }
            }
        }
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::Ddl,
        };
    }
    // `RETURN ▏` hands back a variable or a parameter, never a clause.
    if let Some(items) = return_items_in_statement(dialect, sql, cursor, stmt_sql, rel_cursor) {
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::ReturnStatement,
        };
    }
    let previous = previous_word(stmt_sql, rel_cursor).to_ascii_uppercase();
    let ctx = clause_context_through_calls_for(stmt_sql, rel_cursor, server);
    let query_refs = query_table_refs_in_statement_for(stmt_sql, rel_cursor, sql, server);
    let strict_scope = ctx.is_column_expecting() && has_matching_query_refs(&query_refs, catalog);
    let mut items = Vec::new();

    // Right after a finished SELECT list with no FROM yet (`SELECT * f▏`)
    // only FROM / INTO can follow: offer those, then the tables and views with
    // inserts that write the FROM clause, and nothing else — above all no
    // columns. See feedback ifb_9f91.
    if !prefix.contains('.')
        && let Some(keywords) =
            crate::intellisense::after_select_list_keywords(stmt_sql, rel_cursor)
    {
        add_after_select_list_items(
            &mut items,
            sql,
            cursor,
            catalog,
            &prefix,
            &keywords,
            allowed_kinds,
        );
        finalize_completion_items(&mut items);
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::General,
        };
    }

    // Just after a complete WHERE / HAVING / ON test: only AND / OR and the
    // following clauses once a separator is typed, and nothing while the caret
    // still touches the test. See feedback ifb_6f67.
    // A bare `@` is the test's right-hand side being started with a variable,
    // not a finished test.
    if !prefix.contains('.')
        && prefix != "@"
        && let Some(keywords) =
            crate::modelengine::intellisense::after_predicate_keywords(stmt_sql, rel_cursor)
    {
        if allowed_kinds.allows(CompletionKind::Keyword) {
            for (rank, keyword) in keywords.iter().enumerate() {
                push_match(
                    &mut items,
                    keyword,
                    keyword,
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    100 - rank as i32,
                    &prefix,
                );
            }
        }
        finalize_completion_items(&mut items);
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::General,
        };
    }

    // Right after a FROM source (`FROM t⏎wh▏`): WHERE leads the clause
    // keywords, then the in-scope columns with inserts that write the WHERE
    // clause — no tables, views or routines. A word on the table's own line
    // with no alias yet is left to the alias slot below. See feedback ifb_92d9.
    if !prefix.contains('.')
        && let Some(clause) =
            crate::modelengine::intellisense::post_from_clause(stmt_sql, rel_cursor)
        && clause.offer_columns
    {
        add_post_from_items(
            &mut items, sql, cursor, stmt_sql, rel_cursor, catalog, &prefix, clause, server,
        );
        finalize_completion_items(&mut items);
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::General,
        };
    }

    // A table reference can be followed by an alias (`FROM Schema.Table a`).
    // While the alias name is being typed there is nothing to suggest, and once
    // it is complete the only sensible continuations are the clauses that may
    // follow a table reference (the JOIN family, then WHERE / GROUP BY /
    // ORDER BY). Handle that state before any other resolution so the alias
    // token is not mistaken for an object or column prefix.
    match alias_context_for(stmt_sql, rel_cursor, server) {
        AliasContext::Defining => {
            return PreparedCompletion {
                items,
                outcome: CompletionSlotOutcome::General,
            };
        }
        AliasContext::After => {
            if allowed_kinds.allows(CompletionKind::Keyword) {
                for (keyword, score) in POST_TABLE_KEYWORDS {
                    push_match(
                        &mut items,
                        keyword,
                        keyword,
                        CompletionKind::Keyword,
                        CompletionSource::Keyword,
                        *score,
                        &prefix,
                    );
                }
                if server == DatabaseType::ClickHouse {
                    for (keyword, score) in CLICKHOUSE_POST_TABLE_KEYWORDS {
                        push_match(
                            &mut items,
                            keyword,
                            keyword,
                            CompletionKind::Keyword,
                            CompletionSource::Keyword,
                            *score,
                            &prefix,
                        );
                    }
                }
                items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
            }
            return PreparedCompletion {
                items,
                outcome: CompletionSlotOutcome::General,
            };
        }
        AliasContext::None => {}
    }

    let allow_param = allowed_kinds.allows(CompletionKind::Parameter);
    let allow_column = allowed_kinds.allows(CompletionKind::Column);
    let allow_table = allowed_kinds.allows(CompletionKind::Table);
    let allow_keyword = allowed_kinds.allows(CompletionKind::Keyword);
    let allow_function = allowed_kinds.allows(CompletionKind::Function);
    let allow_database = allowed_kinds.allows(CompletionKind::Database);
    let allow_schema = allowed_kinds.allows(CompletionKind::Schema);
    let allow_snippet = allowed_kinds.allows(CompletionKind::Snippet);

    // Dotted, multi-part identifiers (`schema.`, `schema.table.`,
    // `db.schema.table.`, or the lateral `table.column` short form) have a
    // precise meaning: each dot narrows the search to a known parent. We
    // resolve them on a dedicated path and skip the generic keyword/snippet
    // noise that would otherwise drown the relevant suggestions. Parameter
    // member access (`@x.`) is not an object path, so it is excluded here.
    if let Some(dotted) = DottedPrefix::parse(&prefix) {
        let index = catalog.index();
        add_query_local_items_for(
            &mut items,
            sql,
            cursor,
            stmt_sql,
            rel_cursor,
            catalog,
            &prefix,
            allow_param,
            allow_column,
            server,
        );
        add_dotted_items(&mut items, catalog, &index, &dotted);
        if server == DatabaseType::Oracle {
            add_oracle_dotted_package_items(&mut items, &dotted);
        }
        finalize_completion_items(&mut items);
        return PreparedCompletion {
            items,
            outcome: CompletionSlotOutcome::General,
        };
    }

    add_query_local_items_for(
        &mut items,
        sql,
        cursor,
        stmt_sql,
        rel_cursor,
        catalog,
        &prefix,
        allow_param,
        allow_column,
        server,
    );
    // A statement's own CTEs are FROM / JOIN sources (feedback ifb_b360),
    // and after `DROP TABLE` the tables the script creates are what gets
    // dropped (feedback ifb_416b).
    if allow_table && ctx.is_table_expecting() {
        add_cte_source_items_for(&mut items, stmt_sql, rel_cursor, &prefix, server);
        if server == DatabaseType::Oracle {
            add_oracle_dictionary_view_items(&mut items, &prefix);
        }
    }
    if server == DatabaseType::Oracle {
        if allow_function {
            add_oracle_package_items(&mut items, &prefix);
        }
        if previous == "WHEN" && allow_keyword {
            add_oracle_exception_items(&mut items, &prefix);
        }
    }
    let drop_table = at_drop_table_name(stmt_sql, rel_cursor);
    if allow_table && drop_table {
        add_script_table_drop_items(&mut items, sql, cursor, &prefix);
    }
    if allow_column && ctx == context::ClauseContext::JoinOn {
        add_join_key_items(
            &mut items,
            stmt_sql,
            rel_cursor,
            &query_refs,
            catalog,
            &prefix,
        );
    }
    // Where a statement certainly starts — after a routine's `AS`, a
    // `BEGIN`, or with nothing before it — no clause is open: the columns
    // and expression words a clause would take, and the clause keywords
    // themselves (FROM, WHERE, JOIN, GROUP BY, ORDER BY), make no sense.
    let head = statement_head(sql, cursor, stmt_sql, rel_cursor, &prefix);
    let certain_start = head == StatementHead::Certain;
    if ctx.is_column_expecting() && !certain_start {
        if allow_column {
            add_columns_from_query_tables(&mut items, &query_refs, catalog, &prefix);
        }
        if allow_keyword {
            for keyword in EXPR_KEYWORDS {
                push_match(
                    &mut items,
                    keyword,
                    keyword,
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    12,
                    &prefix,
                );
            }
        }
    }

    if allow_keyword {
        for keyword in KEYWORDS {
            if certain_start && CLAUSE_KEYWORDS.contains(keyword) {
                continue;
            }
            push_match(
                &mut items,
                keyword,
                keyword,
                CompletionKind::Keyword,
                CompletionSource::Keyword,
                10,
                &prefix,
            );
        }
        // A statement can also open with a block, a transaction, a declaration,
        // a CTE or DDL; offered only where a statement starts, so clauses stay
        // uncluttered (DbGate #1223).
        if head != StatementHead::No {
            let routine_as =
                certain_start && head_follows_routine_as(stmt_sql, rel_cursor, &prefix);
            for keyword in STATEMENT_HEAD_KEYWORDS {
                // Right after a routine's `AS` the body's `BEGIN` leads.
                let score = if routine_as && *keyword == "BEGIN" {
                    20
                } else {
                    10
                };
                push_match(
                    &mut items,
                    keyword,
                    keyword,
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    score,
                    &prefix,
                );
            }
            let in_block = inside_open_block(stmt_sql, rel_cursor.saturating_sub(prefix.len()));
            if certain_start {
                // A statement of a routine body or a block: the assignments and
                // the exit a query never offers.
                let body_words: &[&str] = if in_block || routine_as {
                    &["SET", "RETURN"]
                } else {
                    &["SET"]
                };
                for keyword in body_words {
                    push_match(
                        &mut items,
                        keyword,
                        keyword,
                        CompletionKind::Keyword,
                        CompletionSource::Keyword,
                        10,
                        &prefix,
                    );
                }
            }
            // Inside a `BEGIN … END` block the statement that closes it.
            if in_block {
                push_match(
                    &mut items,
                    "END",
                    "END",
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    10,
                    &prefix,
                );
            }
        }
        // `INSERT ▏` continues with INTO (a fresh statement, see feedback
        // ifb_3798); the general keyword list does not carry it.
        if previous == "INSERT" {
            push_match(
                &mut items,
                "INTO",
                "INTO",
                CompletionKind::Keyword,
                CompletionSource::Keyword,
                100,
                &prefix,
            );
        }
        // An open `CASE` continues with its own keywords; without them `EN▏`
        // found only functions.
        if !prefix.is_empty() && inside_open_case(stmt_sql, rel_cursor.saturating_sub(prefix.len()))
        {
            for (rank, keyword) in ["END", "ELSE", "WHEN", "THEN"].into_iter().enumerate() {
                push_match(
                    &mut items,
                    keyword,
                    keyword,
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    100 - rank as i32,
                    &prefix,
                );
            }
        }
        if !certain_start && server == DatabaseType::ClickHouse {
            for keyword in [
                "PREWHERE",
                "ARRAY JOIN",
                "LEFT ARRAY JOIN",
                "SAMPLE",
                "SETTINGS",
                "FORMAT",
                "FINAL",
            ] {
                push_match(
                    &mut items,
                    keyword,
                    keyword,
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    10,
                    &prefix,
                );
            }
        }
    }
    if allow_function {
        add_builtin_function_items_for_server(&mut items, server, &prefix);
        retain_rowset_functions_in_table_slot_for_server(&mut items, server, stmt_sql, rel_cursor);
    }
    if allow_database {
        for database in &catalog.databases {
            push_match(
                &mut items,
                database,
                database,
                CompletionKind::Database,
                CompletionSource::LiveMetadata,
                25,
                &prefix,
            );
        }
    }
    if allow_schema {
        for schema in &catalog.schemas {
            push_match(
                &mut items,
                schema,
                schema,
                CompletionKind::Schema,
                CompletionSource::LiveMetadata,
                30,
                &prefix,
            );
        }
        if server == DatabaseType::SqlServer
            && !prefix.is_empty()
            && !catalog
                .schemas
                .iter()
                .any(|s| s.eq_ignore_ascii_case("queryinsights"))
        {
            push_match(
                &mut items,
                "queryinsights",
                "queryinsights",
                CompletionKind::Schema,
                CompletionSource::Builtin,
                30,
                &prefix,
            );
        }
    }

    let prefix_has_dot = prefix.contains('.');
    let emit_unscoped_columns = allow_column
        && (previous == "SELECT" || prefix_has_dot || ctx.is_column_expecting())
        && !strict_scope;
    let emit_object_params = allow_param && prefix.starts_with('@');
    let emit_any_object_kind = allow_table
        || allowed_kinds.allows(CompletionKind::Procedure)
        || allow_function
        || allowed_kinds.allows(CompletionKind::Type);

    if emit_any_object_kind || emit_unscoped_columns || emit_object_params {
        let index = catalog.index();
        let pq = PreparedQuery::new(&prefix);
        let searches_schema = pq.searches_schema();
        let base_object_score = if previous == "FROM"
            || previous.ends_with("JOIN")
            || ctx.is_table_expecting()
            || drop_table
            || matches!(
                previous.as_str(),
                "UPDATE" | "INTO" | "DELETE" | "MERGE" | "USING"
            ) {
            80
        } else {
            40
        };

        // Fast path for unscoped bare columns (`SELECT ` with no FROM and no
        // dot in prefix): score each unique column name ONCE instead of
        // scoring `"Id"` 5,000 times across all tables.
        if emit_unscoped_columns && !prefix_has_dot {
            for (column, col_mask) in index.unique_columns() {
                if !pq.matches_mask(*col_mask) {
                    continue;
                }
                if let Some(fs) = pq.score_qualified(column) {
                    push_scored(
                        &mut items,
                        column,
                        column,
                        CompletionKind::Column,
                        CompletionSource::LiveMetadata,
                        70 + fs,
                    );
                }
            }
        }

        if emit_any_object_kind || (emit_unscoped_columns && prefix_has_dot) || emit_object_params {
            let mut object_label_buf = String::new();
            let mut qualified_column_buf = String::new();
            let dotted_parts = (emit_unscoped_columns && prefix_has_dot)
                .then(|| prefix.rsplit_once('.').unwrap_or((&prefix, "")));
            for (obj_idx, object) in catalog.objects.iter().enumerate() {
                let kind = match object.kind {
                    ObjectKind::Table | ObjectKind::View => CompletionKind::Table,
                    ObjectKind::StoredProcedure => CompletionKind::Procedure,
                    ObjectKind::ScalarFunction
                    | ObjectKind::TableFunction
                    | ObjectKind::AggregateFunction => CompletionKind::Function,
                    ObjectKind::Type => CompletionKind::Type,
                    _ => continue,
                };
                if allowed_kinds.allows(kind) {
                    let mask = if searches_schema {
                        index.object_qualified_mask(obj_idx)
                    } else {
                        index.object_name_mask(obj_idx)
                    };
                    if pq.matches_mask(mask)
                        && let Some(fs) = pq.score_schema_name(
                            object.schema.as_deref(),
                            &object.name,
                            &mut object_label_buf,
                        )
                    {
                        let label = object
                            .schema
                            .as_ref()
                            .map(|_| object_label_buf.as_str())
                            .unwrap_or(object.name.as_str());
                        push_scored(
                            &mut items,
                            label,
                            label,
                            kind,
                            CompletionSource::LiveMetadata,
                            base_object_score + fs,
                        );
                    }
                }
                if let Some((parent_prefix, tail)) = dotted_parts {
                    for column in &object.columns {
                        if !tail.is_empty() {
                            let object_qualified = match object.schema.as_deref() {
                                Some(schema) => {
                                    object_label_buf.clear();
                                    let _ = write!(object_label_buf, "{schema}.{}", object.name);
                                    object_label_buf.as_str()
                                }
                                None => object.name.as_str(),
                            };
                            let tail_might_match = qualified_object_score(tail, column).is_some()
                                || qualified_object_score(parent_prefix, object_qualified)
                                    .is_some();
                            if !tail_might_match {
                                continue;
                            }
                        } else if pq
                            .score_schema_name(
                                object.schema.as_deref(),
                                &object.name,
                                &mut object_label_buf,
                            )
                            .is_none()
                        {
                            continue;
                        }
                        if let Some(fs) = qualified_column_score(
                            &prefix,
                            object.schema.as_deref(),
                            &object.name,
                            column,
                            &mut qualified_column_buf,
                        ) {
                            push_scored(
                                &mut items,
                                qualified_column_buf.as_str(),
                                column,
                                CompletionKind::Column,
                                CompletionSource::LiveMetadata,
                                70 + fs,
                            );
                        }
                    }
                }
                if emit_object_params {
                    for parameter in &object.parameters {
                        if let Some(fs) = pq.score_qualified(parameter) {
                            push_scored(
                                &mut items,
                                parameter,
                                parameter,
                                CompletionKind::Parameter,
                                CompletionSource::LiveMetadata,
                                72 + fs,
                            );
                        }
                    }
                }
            }
        }
    }
    add_filesystem_items(
        &mut items,
        catalog,
        &prefix,
        &previous,
        ctx,
        strict_scope,
        allowed_kinds,
    );
    if allow_column {
        add_required_group_by_items(&mut items, stmt_sql, rel_cursor, &prefix);
    }
    if allow_snippet {
        for (label, body) in &catalog.snippets {
            push_match(
                &mut items,
                label,
                body,
                CompletionKind::Snippet,
                CompletionSource::Snippet,
                20,
                &prefix,
            );
        }
    }

    finalize_completion_items(&mut items);
    PreparedCompletion {
        items,
        outcome: CompletionSlotOutcome::General,
    }
}

/// Score for the clause keywords that lead a clause position (after a finished
/// SELECT list, after a FROM source) — far above any object or column score,
/// so the keyword stays first through every later rank boost.
const AFTER_SELECT_LIST_KEYWORD_SCORE: i32 = 10_000;

fn add_after_select_list_items(
    items: &mut Vec<CompletionItem>,
    sql: &str,
    cursor: usize,
    catalog: &CompletionCatalog,
    prefix: &str,
    keywords: &[&'static str],
    allowed_kinds: AllowedKindsMask,
) {
    if allowed_kinds.allows(CompletionKind::Keyword) {
        for (rank, keyword) in keywords.iter().enumerate() {
            push_match(
                items,
                keyword,
                keyword,
                CompletionKind::Keyword,
                CompletionSource::Keyword,
                AFTER_SELECT_LIST_KEYWORD_SCORE - rank as i32,
                prefix,
            );
        }
    }
    if !allowed_kinds.allows(CompletionKind::Table) {
        return;
    }
    let replace_start = cursor.saturating_sub(prefix.len());
    let unit = crate::intellisense::infer_indent_unit(sql);
    let index = catalog.index();
    let pq = PreparedQuery::new(prefix);
    let searches_schema = pq.searches_schema();
    let mut label_buf = String::new();
    for (obj_idx, object) in catalog.objects.iter().enumerate() {
        if !matches!(object.kind, ObjectKind::Table | ObjectKind::View) {
            continue;
        }
        let mask = if searches_schema {
            index.object_qualified_mask(obj_idx)
        } else {
            index.object_name_mask(obj_idx)
        };
        if !pq.matches_mask(mask) {
            continue;
        }
        // The same matching as a FROM position, so the typed text filters
        // tables and schemas exactly as it would after `FROM `.
        let Some(fs) = pq.score_schema_name(object.schema.as_deref(), &object.name, &mut label_buf)
        else {
            continue;
        };
        let label = if object.schema.is_some() {
            label_buf.clone()
        } else {
            object.name.clone()
        };
        let insert_text =
            crate::intellisense::clause_insert_text(sql, replace_start, "FROM", &label, &unit);
        items.push(CompletionItem {
            label,
            insert_text,
            kind: CompletionKind::Table,
            source: CompletionSource::LiveMetadata,
            score: 80 + fs,
            detail: crate::intellisense::FROM_CLAUSE_DETAIL.to_string(),
            replace_span: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn add_post_from_items(
    items: &mut Vec<CompletionItem>,
    full_sql: &str,
    full_cursor: usize,
    stmt_sql: &str,
    rel_cursor: usize,
    catalog: &CompletionCatalog,
    prefix: &str,
    clause: crate::modelengine::intellisense::PostFromClause,
    server: DatabaseType,
) {
    for (keyword, score) in POST_TABLE_KEYWORDS {
        if *keyword == "ORDER BY" && !clause.order_by_allowed {
            continue;
        }
        let boost = match *keyword {
            "WHERE" => 2000,
            "GROUP BY" if clause.has_aggregate => 1000,
            _ => 0,
        };
        push_match(
            items,
            keyword,
            keyword,
            CompletionKind::Keyword,
            CompletionSource::Keyword,
            AFTER_SELECT_LIST_KEYWORD_SCORE + score + boost,
            prefix,
        );
    }
    if server == DatabaseType::ClickHouse {
        for (keyword, score) in CLICKHOUSE_POST_TABLE_KEYWORDS {
            let boost = if *keyword == "PREWHERE" { 1900 } else { 0 };
            push_match(
                items,
                keyword,
                keyword,
                CompletionKind::Keyword,
                CompletionSource::Keyword,
                AFTER_SELECT_LIST_KEYWORD_SCORE + score + boost,
                prefix,
            );
        }
    }
    // The typed word is blanked before reading the query's sources, or it
    // would parse as the table's alias. Blank only the active statement slice.
    let rel_replace_start = rel_cursor.saturating_sub(prefix.len());
    let blanked = format!(
        "{}{}{}",
        &stmt_sql[..rel_replace_start],
        " ".repeat(prefix.len()),
        &stmt_sql[rel_cursor..]
    );
    let replace_start = full_cursor.saturating_sub(prefix.len());
    let unit = crate::intellisense::infer_indent_unit(full_sql);
    let mut seen = std::collections::HashSet::new();
    for table_ref in query_table_refs_in_statement_for(&blanked, rel_cursor, full_sql, server) {
        let Some(object) = query_local::find_object(catalog, &table_ref.name) else {
            continue;
        };
        for column in &object.columns {
            // An aliased source's columns carry the alias, as they must once
            // the WHERE clause names them.
            let label = match &table_ref.alias {
                Some(alias) => format!("{alias}.{column}"),
                None => column.clone(),
            };
            if !seen.insert(label.to_ascii_lowercase()) {
                continue;
            }
            let Some(fs) = qualified_object_score(prefix, column)
                .or_else(|| qualified_object_score(prefix, &label))
            else {
                continue;
            };
            let insert_text = crate::intellisense::clause_insert_text(
                full_sql,
                replace_start,
                "WHERE",
                &label,
                &unit,
            );
            items.push(CompletionItem {
                label,
                insert_text,
                kind: CompletionKind::Column,
                source: CompletionSource::Inferred,
                score: 85 + fs,
                detail: crate::intellisense::WHERE_CLAUSE_DETAIL.to_string(),
                replace_span: None,
            });
        }
    }
}

/// Inside a GROUP BY list, the select-list columns it still needs lead the
/// list, marked required (feedback ifb_75bd). An existing item with the same
/// label is replaced so the column appears once.
fn add_required_group_by_items(
    items: &mut Vec<CompletionItem>,
    sql: &str,
    cursor: usize,
    prefix: &str,
) {
    for label in crate::intellisense::required_group_by_labels(sql, cursor, prefix) {
        items.retain(|item| !item.label.eq_ignore_ascii_case(&label));
        items.push(CompletionItem {
            insert_text: label.clone(),
            label,
            kind: CompletionKind::Column,
            source: CompletionSource::Inferred,
            score: crate::intellisense::clause_insert::REQUIRED_GROUP_BY_SCORE,
            detail: crate::intellisense::REQUIRED_GROUP_BY_DETAIL.to_string(),
            replace_span: None,
        });
    }
}

pub fn complete_from_snapshot(
    sql: &str,
    cursor: usize,
    snapshot: &SymbolSnapshot,
) -> Vec<CompletionItem> {
    complete(sql, cursor, &snapshot.catalog())
}

pub fn default_snippets() -> Vec<(String, String)> {
    vec![
        (
            "select-top".to_string(),
            "SELECT TOP 100 * FROM ".to_string(),
        ),
        (
            "cte".to_string(),
            "WITH cte AS (\n    SELECT \n)\nSELECT * FROM cte;".to_string(),
        ),
    ]
}

/// Clauses that may legally follow a completed `FROM`/`JOIN <object> <alias>`
/// table reference, paired with a base score. The JOIN family ranks ahead of
/// the filtering/grouping clauses so the most common continuation surfaces
/// first.
const POST_TABLE_KEYWORDS: &[(&str, i32)] = &[
    ("INNER JOIN", 60),
    ("LEFT JOIN", 59),
    ("RIGHT JOIN", 58),
    ("OUTER JOIN", 57),
    ("JOIN", 56),
    ("WHERE", 50),
    ("GROUP BY", 49),
    ("ORDER BY", 48),
];

const CLICKHOUSE_POST_TABLE_KEYWORDS: &[(&str, i32)] = &[
    ("ARRAY JOIN", 55),
    ("LEFT ARRAY JOIN", 54),
    ("FINAL", 53),
    ("PREWHERE", 51),
    ("SAMPLE", 47),
    ("LIMIT", 46),
    ("SETTINGS", 45),
    ("FORMAT", 44),
];

const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "GROUP BY",
    "ORDER BY",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE TABLE",
    "CREATE VIEW",
    "EXEC",
];

/// Statement heads beyond [`KEYWORDS`], offered only at a statement start.
const STATEMENT_HEAD_KEYWORDS: &[&str] = &[
    "BEGIN",
    "DECLARE",
    "WITH",
    "MERGE",
    "ALTER",
    "DROP",
    "TRUNCATE TABLE",
    "COMMIT",
    "ROLLBACK",
    "IF",
    "WHILE",
];

/// The members of [`KEYWORDS`] that continue a query rather than start a
/// statement.
const CLAUSE_KEYWORDS: &[&str] = &["FROM", "WHERE", "JOIN", "GROUP BY", "ORDER BY"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StatementHead {
    /// The caret is inside a statement.
    No,
    /// The caret opens a line after one that reads as finished — T-SQL needs
    /// no `;` between statements, but the line may also continue the query.
    Likely,
    /// A statement starts here and nothing else can: nothing precedes the
    /// caret in its statement, or it follows a block opener or a routine's
    /// `AS`.
    Certain,
}

/// Whether the caret starts a statement, and how surely.
fn statement_head(
    full_sql: &str,
    full_cursor: usize,
    stmt_sql: &str,
    rel_cursor: usize,
    prefix: &str,
) -> StatementHead {
    if prefix.contains('.') || prefix.starts_with('@') {
        return StatementHead::No;
    }
    let words = context::depth_words(stmt_sql, rel_cursor, true);
    let before = if prefix.is_empty() {
        &words[..]
    } else {
        &words[..words.len().saturating_sub(1)]
    };
    let Some(last) = before.last() else {
        // Inside a parenthesis nothing is certain: `IN (▏` takes a value.
        let (_, depth) = context::statement_tokens(stmt_sql, rel_cursor);
        return if depth == 0 {
            StatementHead::Certain
        } else {
            StatementHead::Likely
        };
    };
    if ["BEGIN", "ELSE", "TRY", "CATCH"]
        .iter()
        .any(|w| last.eq_ignore_ascii_case(w))
        || follows_routine_as(before)
    {
        return StatementHead::Certain;
    }
    let cursor = full_cursor.min(full_sql.len());
    let word_start = cursor - prefix.len().min(cursor);
    let line_start = full_sql[..word_start].rfind('\n').map_or(0, |i| i + 1);
    if !full_sql[line_start..word_start].trim().is_empty() || line_start == 0 {
        return StatementHead::No;
    }
    let previous_line = full_sql[..line_start].trim_end();
    let ends_open = previous_line.ends_with([',', '(', '=', '<', '>', '+', '-', '*', '/', '%']);
    let last_word = previous_line
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    let continues = [
        "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "ON", "JOIN", "BY", "SET", "INTO", "VALUES",
        "AS", "IN", "IS", "LIKE", "BETWEEN", "THEN", "WHEN", "CASE", "HAVING", "UNION", "ALL",
        "DISTINCT", "TOP", "IF", "WHILE", "EXEC", "EXECUTE", "DECLARE", "UPDATE", "DELETE",
        "INSERT", "TABLE", "WITH",
    ]
    .iter()
    .any(|w| last_word.eq_ignore_ascii_case(w));
    if !previous_line.is_empty() && !ends_open && !continues {
        StatementHead::Likely
    } else {
        StatementHead::No
    }
}

/// Whether `before` (the words of the statement so far) is the head of a
/// `CREATE` / `ALTER` procedure, function or trigger ending in the `AS`
/// that opens its body. `@p AS INT` and `EXECUTE AS OWNER` are parts of the
/// head, not the body opener.
fn follows_routine_as(before: &[String]) -> bool {
    let [first, .., previous, last] = before else {
        return false;
    };
    if !last.eq_ignore_ascii_case("AS")
        || !(first.eq_ignore_ascii_case("CREATE") || first.eq_ignore_ascii_case("ALTER"))
    {
        return false;
    }
    if previous.starts_with('@')
        || ["EXECUTE", "EXEC", "RETURNS"]
            .iter()
            .any(|w| previous.eq_ignore_ascii_case(w))
    {
        return false;
    }
    before.iter().take(8).any(|w| {
        ["PROCEDURE", "PROC", "FUNCTION", "TRIGGER"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k))
    })
}

/// Whether the caret follows the `AS` that opens a routine's body.
fn head_follows_routine_as(sql: &str, cursor: usize, prefix: &str) -> bool {
    let words = context::depth_words(sql, cursor, true);
    let before = if prefix.is_empty() {
        &words[..]
    } else {
        &words[..words.len().saturating_sub(1)]
    };
    follows_routine_as(before)
}

/// Whether a `CASE` in the statement before `end` is still waiting for its
/// `END`.
fn inside_open_case(sql: &str, end: usize) -> bool {
    let range = crate::intellisense::statement_range(sql, end, Dialect::SqlServer);
    let start = range.start.min(end);
    let mut open = 0i32;
    for token in scan::scan_tokens(&sql[start..end]) {
        if token.kind != scan::ScanTokenKind::Word {
            continue;
        }
        let word = token.text.as_str();
        if word.eq_ignore_ascii_case("CASE") {
            open += 1;
        } else if word.eq_ignore_ascii_case("END") {
            open = (open - 1).max(0);
        }
    }
    open > 0
}

/// The built-in functions that return rows, by engine-neutral name: the only
/// ones a FROM / JOIN source slot can hold.
const ROWSET_FUNCTIONS: &[&str] = &[
    "OPENJSON",
    "OPENROWSET",
    "OPENQUERY",
    "OPENXML",
    "OPENDATASOURCE",
    "STRING_SPLIT",
    "GENERATE_SERIES",
    "GENERATE_SUBSCRIPTS",
    "CHANGETABLE",
    "CONTAINSTABLE",
    "FREETEXTTABLE",
    "UNNEST",
    "JSON_TABLE",
    "JSON_EACH",
    "JSON_TREE",
    "JSON_EACH_TEXT",
    "JSONB_EACH",
    "JSONB_EACH_TEXT",
    "JSON_TO_RECORD",
    "JSONB_TO_RECORD",
    "JSON_TO_RECORDSET",
    "JSONB_TO_RECORDSET",
    "JSON_POPULATE_RECORDSET",
    "JSONB_POPULATE_RECORDSET",
    "JSON_ARRAY_ELEMENTS",
    "JSON_ARRAY_ELEMENTS_TEXT",
    "JSONB_ARRAY_ELEMENTS",
    "JSONB_ARRAY_ELEMENTS_TEXT",
    "JSON_OBJECT_KEYS",
    "JSONB_OBJECT_KEYS",
    "REGEXP_SPLIT_TO_TABLE",
    "REGEXP_MATCHES",
    "STRING_TO_TABLE",
    "XMLTABLE",
    "TABLE",
    "FLATTEN",
    "PRAGMA_TABLE_INFO",
];

/// In a FROM / JOIN source slot, drops the built-in functions that return a
/// single value: `FROM ab▏` has no use for `ABS`. Functions from the catalog
/// (the user's own table-valued ones) are kept.
pub fn retain_rowset_functions_in_table_slot(
    items: &mut Vec<CompletionItem>,
    sql: &str,
    cursor: usize,
) {
    if !clause_context_through_calls(sql, cursor).is_table_expecting() {
        return;
    }
    let ch_catalog = builtins_for(DatabaseType::ClickHouse);
    items.retain(|item| {
        !(item.kind == CompletionKind::Function && item.source == CompletionSource::Builtin)
            || ROWSET_FUNCTIONS
                .iter()
                .any(|name| item.label.eq_ignore_ascii_case(name))
            || ch_catalog
                .function(&item.label)
                .is_some_and(|f| f.category.eq_ignore_ascii_case("Table function"))
    });
}

/// [`retain_rowset_functions_in_table_slot`] for the concrete server a
/// connection talks to, retaining every built-in function categorized as a
/// `"Table function"` in `server`'s catalog alongside [`ROWSET_FUNCTIONS`].
pub fn retain_rowset_functions_in_table_slot_for_server(
    items: &mut Vec<CompletionItem>,
    server: DatabaseType,
    sql: &str,
    cursor: usize,
) {
    if !clause_context_through_calls_for(sql, cursor, server).is_table_expecting() {
        return;
    }
    let catalog = builtins_for(server);
    items.retain(|item| {
        !(item.kind == CompletionKind::Function && item.source == CompletionSource::Builtin)
            || ROWSET_FUNCTIONS
                .iter()
                .any(|name| item.label.eq_ignore_ascii_case(name))
            || catalog
                .function(&item.label)
                .is_some_and(|f| f.category.eq_ignore_ascii_case("Table function"))
    });
}

/// Whether a `BEGIN` before `end` is still waiting for its `END` (a routine
/// body, an `IF` block, a `TRY`). `CASE … END` pairs are counted out.
fn inside_open_block(sql: &str, end: usize) -> bool {
    let mut open = 0i32;
    let mut after_begin = false;
    for token in scan::scan_tokens(&sql[..end]) {
        if token.kind != scan::ScanTokenKind::Word {
            after_begin = false;
            continue;
        }
        let word = token.text.as_str();
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        // `BEGIN TRANSACTION` opens no block.
        if after_begin && (is("TRAN") || is("TRANSACTION") || is("DISTRIBUTED") || is("WORK")) {
            open -= 1;
        }
        after_begin = is("BEGIN");
        if after_begin || is("CASE") {
            open += 1;
        } else if is("END") {
            open = (open - 1).max(0);
        }
    }
    open > 0
}

/// Expression-level keywords offered inside column-expecting clauses
/// (WHERE, GROUP BY, HAVING, ORDER BY, JOIN ON, SELECT list).
const EXPR_KEYWORDS: &[&str] = &[
    "AND", "OR", "NOT", "IN", "LIKE", "BETWEEN", "IS", "NULL", "AS", "DESC", "ASC",
];

/// The clause the cursor is in, looking through function-call parentheses:
/// an argument of `COUNT(` in a SELECT list sits in the SELECT list, so its
/// columns are in scope. Clause detection alone only sees words at the
/// cursor's own paren depth, and inside a call there are none.
pub(crate) fn clause_context_through_calls(sql: &str, cursor: usize) -> context::ClauseContext {
    clause_context_through_calls_for(sql, cursor, DatabaseType::SqlServer)
}

pub(crate) fn clause_context_through_calls_for(
    sql: &str,
    cursor: usize,
    server: DatabaseType,
) -> context::ClauseContext {
    let mut at = cursor;
    // Nested calls (`ROUND(SUM(|`) peel one paren per step.
    for _ in 0..16 {
        let ctx = detect_clause_context_for(sql, at, server);
        if ctx != context::ClauseContext::Unknown {
            return ctx;
        }
        match crate::intellisense::signature::call_context_at_for(sql, at, server) {
            Some(call) if call.open_paren < at => at = call.open_paren,
            _ => return ctx,
        }
    }
    detect_clause_context_for(sql, at, server)
}

/// Once `@@` is typed, the completions are the dialect's own `@@` names —
/// SQL Server's system functions (`@@ROWCOUNT`), MySQL/MariaDB's system
/// variables (`@@sql_mode`) — matched on what follows the `@@` by the usual
/// fuzzy rules. `None` when the word at the cursor does not start with `@@`
/// (a single `@` is a user variable or parameter, never a system name); an
/// empty list when the dialect has no `@@` names at all.
pub fn at_at_items(dialect: Dialect, sql: &str, cursor: usize) -> Option<Vec<CompletionItem>> {
    at_at_items_in(builtins(dialect), sql, cursor)
}

/// [`at_at_items`] for the concrete server a connection talks to: ClickHouse
/// parses with the MySQL family, so only the server type can select its
/// vocabulary.
pub fn at_at_items_for_server(
    server: DatabaseType,
    sql: &str,
    cursor: usize,
) -> Option<Vec<CompletionItem>> {
    at_at_items_in(builtins_for(server), sql, cursor)
}

fn at_at_items_in(
    catalog: &BuiltinCatalog,
    sql: &str,
    cursor: usize,
) -> Option<Vec<CompletionItem>> {
    let prefix = current_prefix(sql, cursor);
    let typed = prefix.strip_prefix("@@")?;
    let mut items = Vec::new();
    for (name, doc) in catalog.at_at_names() {
        let Some(fs) = qualified_object_score(typed, &name[2..]) else {
            continue;
        };
        let is_function = catalog.function(name).is_some();
        let detail = doc.split(". ").next().unwrap_or(doc).trim_end_matches('.');
        items.push(CompletionItem {
            label: name.to_string(),
            insert_text: name.to_string(),
            kind: if is_function {
                CompletionKind::Function
            } else {
                CompletionKind::Parameter
            },
            source: CompletionSource::Builtin,
            score: 100 + fs,
            detail: detail.to_string(),
            replace_span: None,
        });
    }
    items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    Some(items)
}

/// The built-in functions of `dialect` that match `prefix`, as completions
/// whose detail is the function's first signature (`DATEADD(datepart,
/// number, date)`). [`complete`] offers SQL Server's; callers that know the
/// connection's dialect swap in its own with
/// [`replace_builtin_function_items`].
pub fn add_builtin_function_items(items: &mut Vec<CompletionItem>, dialect: Dialect, prefix: &str) {
    add_builtin_function_items_in(items, builtins(dialect), prefix);
}

/// [`add_builtin_function_items`] for the concrete server a connection talks
/// to: ClickHouse parses with the MySQL family, so only the server type can
/// select its vocabulary.
pub fn add_builtin_function_items_for_server(
    items: &mut Vec<CompletionItem>,
    server: DatabaseType,
    prefix: &str,
) {
    add_builtin_function_items_in(items, builtins_for(server), prefix);
}

fn add_builtin_function_items_in(
    items: &mut Vec<CompletionItem>,
    catalog: &BuiltinCatalog,
    prefix: &str,
) {
    // `@@` names are offered only once `@@` is typed (`at_at_items`).
    for function in catalog
        .functions()
        .iter()
        .filter(|f| !f.name.starts_with("@@"))
    {
        let before = items.len();
        push_match(
            items,
            &function.name,
            &function.name,
            CompletionKind::Function,
            CompletionSource::Builtin,
            15,
            prefix,
        );
        if items.len() > before
            && let Some(item) = items.last_mut()
            && item.label == function.name
        {
            item.detail = function.label(0).0;
        }
    }
}

/// Swap the built-in function completions [`complete`] produced (SQL
/// Server's) for `dialect`'s.
pub fn replace_builtin_function_items(
    items: &mut Vec<CompletionItem>,
    dialect: Dialect,
    prefix: &str,
) {
    if dialect == Dialect::SqlServer {
        return;
    }
    items.retain(|item| {
        !(item.kind == CompletionKind::Function && item.source == CompletionSource::Builtin)
    });
    add_builtin_function_items(items, dialect, prefix);
}

/// [`replace_builtin_function_items`] for the concrete server a connection
/// talks to. ClickHouse parses with the MySQL family, so only the server
/// type can select its vocabulary; every other server swaps in its family's
/// list.
pub fn replace_builtin_function_items_for_server(
    items: &mut Vec<CompletionItem>,
    server: DatabaseType,
    prefix: &str,
) {
    if server.family() == Dialect::SqlServer {
        return;
    }
    items.retain(|item| {
        !(item.kind == CompletionKind::Function && item.source == CompletionSource::Builtin)
    });
    add_builtin_function_items_for_server(items, server, prefix);
}

/// Score for a word the argument slot under the cursor accepts: above
/// columns and every other expression suggestion, since the slot takes
/// nothing else.
pub const SLOT_VALUE_SCORE: i32 = 400;

/// When the cursor is in an argument that takes fixed words (`DATEADD(|` →
/// `year`, `month`, `day`, …), those words as completions, matching the
/// prefix typed so far. Empty everywhere else.
pub fn slot_value_items(dialect: Dialect, sql: &str, cursor: usize) -> Vec<CompletionItem> {
    slot_value_items_in(builtins(dialect), sql, cursor)
}

/// [`slot_value_items`] for the concrete server a connection talks to:
/// ClickHouse parses with the MySQL family, so only the server type can
/// select its vocabulary.
pub fn slot_value_items_for_server(
    server: DatabaseType,
    sql: &str,
    cursor: usize,
) -> Vec<CompletionItem> {
    slot_value_items_in(builtins_for(server), sql, cursor)
}

fn slot_value_items_in(catalog: &BuiltinCatalog, sql: &str, cursor: usize) -> Vec<CompletionItem> {
    let server = if catalog.is_clickhouse {
        DatabaseType::ClickHouse
    } else {
        catalog.dialect.default_database_type()
    };
    let cursor = cursor.min(sql.len());
    let Some(ctx) = crate::intellisense::signature::call_context_at_for(sql, cursor, server) else {
        return Vec::new();
    };
    if ctx.callee.contains('.') {
        return Vec::new();
    }
    let Some(function) = catalog.resolve_function(&ctx.callee) else {
        return Vec::new();
    };
    let prefix = current_prefix(sql, cursor);
    let clean_prefix = prefix.trim_matches('\'');
    let prefix_start = cursor.saturating_sub(prefix.len());
    let has_open_quote =
        prefix_start > ctx.open_paren && sql.as_bytes().get(prefix_start - 1) == Some(&b'\'');
    let has_close_quote = sql.as_bytes().get(cursor) == Some(&b'\'');
    let mut items = Vec::new();
    for value in catalog.slot_values(&ctx.callee, ctx.active_parameter) {
        if let Some(fs) = qualified_object_score(clean_prefix, value) {
            let slot_param = catalog.slot_param(&ctx.callee, ctx.active_parameter, value);
            let param = slot_param.map(|p| p.name.as_str()).unwrap_or("argument");
            let quote_as_string = catalog.is_clickhouse
                && slot_param.is_some_and(|p| p.ty.eq_ignore_ascii_case("string"));
            let (insert_text, replace_span) = if quote_as_string {
                let span = has_open_quote.then(|| {
                    (
                        prefix_start - 1,
                        if has_close_quote { cursor + 1 } else { cursor },
                    )
                });
                (format!("'{value}'"), span)
            } else {
                (value.to_string(), None)
            };
            items.push(CompletionItem {
                label: value.to_string(),
                insert_text,
                kind: CompletionKind::Keyword,
                source: CompletionSource::Builtin,
                score: SLOT_VALUE_SCORE + fs,
                detail: format!("{param} for {}", function.name),
                replace_span,
            });
        }
    }
    items
}

/// Detect Oracle optimizer hint context inside `/*+ ...` comments and return
/// matching hint completions.
fn oracle_optimizer_hint_items(stmt_sql: &str, rel_cursor: usize) -> Option<Vec<CompletionItem>> {
    let before = &stmt_sql[..rel_cursor.min(stmt_sql.len())];
    let hint_open = before.rfind("/*+")?;
    if before[hint_open + 3..].contains("*/") {
        return None;
    }
    let inside = &before[hint_open + 3..];
    let prefix = inside
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    let hints = crate::intellisense::oracle_catalog::matching_optimizer_hints(prefix);
    let mut items = Vec::with_capacity(hints.len());
    for (idx, h) in hints.iter().enumerate() {
        items.push(CompletionItem {
            label: h.name.to_string(),
            insert_text: h.syntax.to_string(),
            kind: CompletionKind::Keyword,
            source: CompletionSource::Builtin,
            score: 120 - idx as i32,
            detail: h.summary.to_string(),
            replace_span: None,
        });
    }
    Some(items)
}

/// Emit built-in Oracle package members when completing `DBMS_OUTPUT.`, `UTL_FILE.`, etc.
fn add_oracle_dotted_package_items(items: &mut Vec<CompletionItem>, dotted: &DottedPrefix) {
    if dotted.path.len() != 1 {
        return;
    }
    let Some(pkg) = crate::intellisense::oracle_catalog::find_oracle_package(&dotted.path[0])
    else {
        return;
    };
    let partial_upper = dotted.partial.to_ascii_uppercase();
    for (idx, member) in pkg.members.iter().enumerate() {
        if !partial_upper.is_empty() && !member.name.starts_with(&partial_upper) {
            continue;
        }
        items.push(CompletionItem {
            label: member.name.to_string(),
            insert_text: member.name.to_string(),
            kind: CompletionKind::Function,
            source: CompletionSource::Builtin,
            score: 140 - idx as i32,
            detail: format!("{} — {}", member.signature, member.summary),
            replace_span: None,
        });
    }
}

/// Emit Oracle data dictionary & V$ views in FROM / JOIN table slots.
fn add_oracle_dictionary_view_items(items: &mut Vec<CompletionItem>, prefix: &str) {
    let views = crate::intellisense::oracle_catalog::matching_dictionary_views(prefix);
    for (idx, v) in views.iter().take(40).enumerate() {
        items.push(CompletionItem {
            label: v.name.to_string(),
            insert_text: v.name.to_string(),
            kind: CompletionKind::Table,
            source: CompletionSource::Builtin,
            score: 75 - (idx as i32).min(40),
            detail: format!("[{}] {}", v.category, v.summary),
            replace_span: None,
        });
    }
}

/// Emit built-in Oracle packages (`DBMS_*`, `UTL_*`, `APEX_*`) in expression/call slots.
fn add_oracle_package_items(items: &mut Vec<CompletionItem>, prefix: &str) {
    let p = prefix.trim().to_ascii_uppercase();
    for (idx, pkg) in crate::intellisense::oracle_catalog::ORACLE_PACKAGES
        .iter()
        .enumerate()
    {
        if !p.is_empty() && !pkg.name.starts_with(&p) {
            continue;
        }
        items.push(CompletionItem {
            label: pkg.name.to_string(),
            insert_text: pkg.name.to_string(),
            kind: CompletionKind::Function,
            source: CompletionSource::Builtin,
            score: 85 - (idx as i32).min(30),
            detail: pkg.summary.to_string(),
            replace_span: None,
        });
    }
}

/// Emit PL/SQL predefined exceptions right after `WHEN`.
fn add_oracle_exception_items(items: &mut Vec<CompletionItem>, prefix: &str) {
    let p = prefix.trim().to_ascii_uppercase();
    for (idx, ex) in crate::intellisense::oracle_catalog::PLSQL_PREDEFINED_EXCEPTIONS
        .iter()
        .enumerate()
    {
        if !p.is_empty() && !ex.name.starts_with(&p) {
            continue;
        }
        items.push(CompletionItem {
            label: ex.name.to_string(),
            insert_text: ex.name.to_string(),
            kind: CompletionKind::Keyword,
            source: CompletionSource::Builtin,
            score: 115 - idx as i32,
            detail: format!("{} — {}", ex.ora_code, ex.summary),
            replace_span: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::intellisense::catalog::{LiveMetadataSnapshot, SymbolSnapshot};
    #[cfg(not(target_arch = "wasm32"))]
    use std::time::SystemTime;
    #[cfg(target_arch = "wasm32")]
    use web_time::SystemTime;

    use super::testutil::{catalog, cookbook_catalog, labels};
    use super::*;
    use crate::intellisense::types::CompletionObject;
    #[cfg(not(target_arch = "wasm32"))]
    use std::time::Instant;
    #[cfg(target_arch = "wasm32")]
    use web_time::Instant;

    #[test]
    fn ranks_tables_after_from() {
        let items = complete("SELECT * FROM ord", 17, &catalog());
        assert_eq!(items[0].label, "sales.Orders");
    }

    #[test]
    fn offers_columns_after_select() {
        let items = complete("SELECT ord", 10, &catalog());
        assert!(items.iter().any(|item| item.kind == CompletionKind::Column));
    }

    #[test]
    fn offers_qualified_columns_after_dot_prefix() {
        let items = complete("SELECT sales.Orders.ord", 23, &catalog());
        assert!(
            items
                .iter()
                .any(|item| item.label == "sales.Orders.OrderId")
        );
    }

    #[test]
    fn offers_snippets() {
        let items = complete("sel", 3, &catalog());
        assert!(
            items
                .iter()
                .any(|item| item.kind == CompletionKind::Snippet)
        );
    }

    #[test]
    fn slot_values_lead_inside_a_date_part_argument() {
        let items = slot_value_items(Dialect::SqlServer, "SELECT DATEADD(", 15);
        assert!(items.iter().any(|i| i.label.eq_ignore_ascii_case("month")));
        assert!(items.iter().all(|i| i.score >= SLOT_VALUE_SCORE));
        let items = slot_value_items(Dialect::SqlServer, "SELECT DATEADD(mon", 18);
        assert!(items.iter().any(|i| i.label.eq_ignore_ascii_case("month")));
        assert!(!items.iter().any(|i| i.label.eq_ignore_ascii_case("year")));
        // The second argument takes an expression, not a fixed word.
        assert!(slot_value_items(Dialect::SqlServer, "SELECT DATEADD(day, ", 20).is_empty());
    }

    #[test]
    fn a_function_argument_offers_the_query_columns_first() {
        // The user's report: `COUNT(` in a SELECT list offered only `@@`
        // system functions.
        let sql = "SELECT\n    o.OrderId,\n    COUNT(\nFROM\n    sales.Orders o\n";
        let cursor = sql.find("COUNT(").unwrap() + 6;
        let items = complete(sql, cursor, &catalog());
        assert_eq!(
            items[0].kind,
            CompletionKind::Column,
            "{:?}",
            labels(&items)
        );
        assert!(items.iter().any(|i| i.label == "o.CustomerId"));
        // Nested calls look through every paren.
        let sql = "SELECT ROUND(SUM( FROM sales.Orders o";
        let cursor = sql.find("SUM(").unwrap() + 4;
        assert_eq!(
            complete(sql, cursor, &catalog())[0].kind,
            CompletionKind::Column
        );
        // `@@` functions are not in an ordinary list at all.
        assert!(!items.iter().any(|i| i.label.starts_with("@@")));
    }

    /// Feedback ifb_93e5: `@@` offers the dialect's system names, filtered by
    /// what follows; a single `@` never does.
    #[test]
    fn at_at_offers_the_dialects_system_names() {
        let sql = "declare @Test bigint = 10;\nSELECT\n\t@@\nFROM t";
        let cursor = sql.find("@@").unwrap() + 2;
        let items = complete(sql, cursor, &catalog());
        assert!(items.len() > 10, "{:?}", labels(&items));
        assert!(items.iter().all(|i| i.label.starts_with("@@")));
        assert!(
            items
                .iter()
                .any(|i| i.label == "@@ROWCOUNT" && !i.detail.is_empty())
        );
        // Typing after `@@` filters by the usual rules.
        let sql = "SELECT @@rowc";
        let items = complete(sql, sql.len(), &catalog());
        assert_eq!(items.first().map(|i| i.label.as_str()), Some("@@ROWCOUNT"));
        let sql = "SELECT @@tran";
        let items = complete(sql, sql.len(), &catalog());
        assert_eq!(
            items.first().map(|i| i.label.as_str()),
            Some("@@TRANCOUNT"),
            "{:?}",
            labels(&items)
        );
        // One `@` is a user variable: no system names.
        let sql = "declare @Test bigint = 10;\nSELECT @";
        let items = complete(sql, sql.len(), &catalog());
        assert!(
            !items.iter().any(|i| i.label.starts_with("@@")),
            "{:?}",
            labels(&items)
        );
        // Each dialect offers its own: MySQL variables, nothing for Postgres.
        let sql = "SELECT @@sql";
        let mysql = at_at_items(Dialect::MySql, sql, sql.len()).unwrap();
        assert_eq!(mysql.first().map(|i| i.label.as_str()), Some("@@sql_mode"));
        assert!(!mysql.iter().any(|i| i.label == "@@ROWCOUNT"));
        assert!(
            at_at_items(Dialect::Postgres, sql, sql.len())
                .unwrap()
                .is_empty()
        );
        assert!(at_at_items(Dialect::SqlServer, "SELECT @x", 9).is_none());
    }

    #[test]
    fn builtin_function_completions_follow_the_dialect() {
        let mut items = complete("SELECT date_tr", 14, &catalog());
        replace_builtin_function_items(&mut items, Dialect::Postgres, "date_tr");
        let item = items
            .iter()
            .find(|i| i.label == "date_trunc")
            .expect("postgres date_trunc");
        assert!(item.detail.starts_with("date_trunc("), "{}", item.detail);
        let mut items = complete("SELECT getd", 11, &catalog());
        replace_builtin_function_items(&mut items, Dialect::Postgres, "getd");
        assert!(
            !items.iter().any(|i| i.label == "GETDATE"),
            "GETDATE is SQL Server's"
        );
    }

    /// ClickHouse parses as MySQL, so only the server type can swap its own
    /// function list in: countIf yes, GROUP_CONCAT no, MySQL untouched.
    #[test]
    fn builtin_function_completions_follow_the_server() {
        let mut items = complete("SELECT cou", 10, &catalog());
        replace_builtin_function_items_for_server(&mut items, DatabaseType::ClickHouse, "cou");
        let item = items
            .iter()
            .find(|i| i.label == "countIf")
            .expect("clickhouse countIf");
        assert!(item.detail.starts_with("countIf("), "{}", item.detail);
        assert!(
            !items.iter().any(|i| i.label == "GROUP_CONCAT"),
            "GROUP_CONCAT is MySQL's, not ClickHouse's"
        );
        // A MySQL connection still swaps in MySQL's own list.
        let mut items = complete("SELECT grou", 11, &catalog());
        replace_builtin_function_items(&mut items, Dialect::MySql, "grou");
        assert!(items.iter().any(|i| i.label == "GROUP_CONCAT"));
        // ClickHouse has no `@@` system names at all.
        let items = at_at_items_for_server(DatabaseType::ClickHouse, "SELECT @@", 9).unwrap();
        assert!(items.is_empty());
        // …while MySQL's `@@` variables still resolve through the dialect path.
        let mysql = at_at_items(Dialect::MySql, "SELECT @@sql", 12).unwrap();
        assert!(mysql.iter().any(|i| i.label == "@@sql_mode"));
    }

    #[test]
    fn offers_builtin_functions_by_prefix() {
        let items = complete("SELECT getd", 11, &catalog());
        assert!(
            items.iter().any(|item| item.label == "GETDATE"
                && item.kind == CompletionKind::Function
                && item.source == CompletionSource::Builtin),
            "expected GETDATE builtin for prefix 'getd'"
        );
        let coalesce = complete("SELECT coa", 10, &catalog());
        assert!(
            coalesce
                .iter()
                .any(|item| item.label == "COALESCE" && item.source == CompletionSource::Builtin),
            "expected COALESCE builtin for prefix 'coa'"
        );
        // Builtins are prefix-filtered like everything else.
        let none = complete("SELECT zzz", 10, &catalog());
        assert!(
            !none
                .iter()
                .any(|item| item.source == CompletionSource::Builtin),
            "no builtin should match prefix 'zzz'"
        );
    }

    #[test]
    fn builds_catalog_from_symbol_snapshot() {
        let snapshot = SymbolSnapshot {
            live: LiveMetadataSnapshot {
                captured_at: Some(SystemTime::now()),
                active_database: Some("appdb".to_string()),
                databases: vec!["appdb".to_string()],
                schemas: vec!["sales".to_string()],
                objects: vec![CompletionObject::table(
                    "sales",
                    "Invoices",
                    vec!["InvoiceId".to_string()],
                )],
            },
            filesystem_schemas: Vec::new(),
        };

        let items = complete_from_snapshot("SELECT * FROM inv", 17, &snapshot);
        assert_eq!(items[0].label, "sales.Invoices");
        assert_eq!(items[0].source, CompletionSource::LiveMetadata);
    }

    #[test]
    fn cached_completion_stays_under_latency_budget() {
        let mut catalog = catalog();
        for idx in 0..1_000 {
            catalog.objects.push(CompletionObject::table(
                "dbo",
                format!("Table{idx}"),
                vec!["Id".to_string(), "Name".to_string()],
            ));
        }
        sqlly_testkit::assert_fastest_within(std::time::Duration::from_millis(50), || {
            let started = Instant::now();
            let items = complete("SELECT * FROM table99", 21, &catalog);
            let took = started.elapsed();
            assert!(!items.is_empty());
            took
        });
    }

    // ---- Fuzzy matching (mirrors the sqlly-modelengine cookbook tests) -----

    fn has_label(items: &[CompletionItem], expected: &str) -> bool {
        items.iter().any(|item| item.label == expected)
    }

    fn missing_label(items: &[CompletionItem], unexpected: &str) -> bool {
        !items.iter().any(|item| item.label == unexpected)
    }

    #[test]
    fn from_partial_dep_matches_hr_department() {
        let items = complete("SELECT * FROM Dep", 17, &cookbook_catalog());
        assert!(has_label(&items, "HR.Department"));
    }

    #[test]
    fn from_partial_dep_does_not_match_unrelated_tables() {
        let items = complete("SELECT * FROM Dep", 17, &cookbook_catalog());
        assert!(has_label(&items, "HR.Department"));
        assert!(missing_label(&items, "Sales.Customer"));
        assert!(missing_label(&items, "Sales.SalesOrder"));
        assert!(missing_label(&items, "HR.Employee"));
        assert!(missing_label(&items, "Archive.ArchivedOrder"));
        assert!(missing_label(&items, "Staging.RawCustomerImport"));
    }

    #[test]
    fn from_partial_dep_is_case_insensitive() {
        let items = complete("SELECT * FROM dep", 17, &cookbook_catalog());
        assert!(has_label(&items, "HR.Department"));
    }

    #[test]
    fn from_acronym_sso_matches_sales_sales_order() {
        let items = complete("SELECT * FROM SSO", 17, &cookbook_catalog());
        assert!(has_label(&items, "Sales.SalesOrder"));
    }

    #[test]
    fn from_acronym_sso_does_not_match_unrelated_objects() {
        let items = complete("SELECT * FROM SSO", 17, &cookbook_catalog());
        assert!(has_label(&items, "Sales.SalesOrder"));
        assert!(missing_label(&items, "Sales.Customer"));
        assert!(missing_label(&items, "HR.Department"));
        assert!(missing_label(&items, "HR.Employee"));
        assert!(missing_label(&items, "Archive.ArchivedOrder"));
        assert!(missing_label(&items, "Staging.RawCustomerImport"));
    }

    #[test]
    fn from_partial_saor_matches_sales_sales_order() {
        let items = complete("SELECT * FROM SaOr", 18, &cookbook_catalog());
        assert!(has_label(&items, "Sales.SalesOrder"));
    }

    #[test]
    fn from_mixed_schema_and_acronym_sasso_matches_sales_sales_order() {
        let items = complete("SELECT * FROM SaSSO", 19, &cookbook_catalog());
        assert!(has_label(&items, "Sales.SalesOrder"));
    }

    #[test]
    fn from_mixed_schema_and_name_ssaor_matches_sales_sales_order() {
        let items = complete("SELECT * FROM SSaOr", 19, &cookbook_catalog());
        assert!(has_label(&items, "Sales.SalesOrder"));
    }

    #[test]
    fn fuzzy_matching_stays_under_latency_budget() {
        let mut catalog = cookbook_catalog();
        for idx in 0..1_000 {
            catalog.objects.push(CompletionObject {
                database: Some("AppDb".to_string()),
                schema: Some("Sales".to_string()),
                name: format!("Table{idx}"),
                kind: ObjectKind::Table,
                columns: vec!["Id".to_string(), "Name".to_string()],
                parameters: Vec::new(),
                foreign_keys: Vec::new(),
            });
        }
        sqlly_testkit::assert_fastest_within(std::time::Duration::from_millis(50), || {
            let started = Instant::now();
            let items = complete("SELECT * FROM SSO", 17, &catalog);
            let took = started.elapsed();
            assert!(!items.is_empty());
            took
        });
    }

    // ---- Tier 2B: Fallback-path latency ----------------------------------

    #[test]
    fn fallback_heavy_query_stays_under_latency_budget() {
        // `SaSSO` exercises the last_run_word_anchored fallback (the most
        // expensive matching path) against every object in the catalog.
        let mut catalog = cookbook_catalog();
        for idx in 0..1_000 {
            catalog.objects.push(CompletionObject {
                database: Some("AppDb".to_string()),
                schema: Some("Sales".to_string()),
                name: format!("Table{idx}"),
                kind: ObjectKind::Table,
                columns: vec!["Id".to_string(), "Name".to_string()],
                parameters: Vec::new(),
                foreign_keys: Vec::new(),
            });
        }
        sqlly_testkit::assert_fastest_within(std::time::Duration::from_millis(50), || {
            let started = Instant::now();
            let items = complete("SELECT * FROM SaSSO", 19, &catalog);
            let took = started.elapsed();
            assert!(!items.is_empty());
            took
        });
    }

    // ---- General context tests ------------------------------------------

    #[test]
    fn prefix_filters_out_unused_schema_objects() {
        // `xyz` should not match any objects.
        let items = complete("SELECT * FROM xyz", 17, &cookbook_catalog());
        assert!(
            !items.iter().any(|item| item.kind == CompletionKind::Table),
            "prefix 'xyz' should not match any tables"
        );
    }

    #[test]
    fn general_context_offers_in_scope_columns() {
        // After SELECT, columns from catalog objects should be offered.
        let items = complete("SELECT CustomerId", 17, &cookbook_catalog());
        assert!(
            items.iter().any(|item| item.kind == CompletionKind::Column),
            "SELECT context should offer columns"
        );
    }

    // ---- Column completion in SELECT list with commas -----------------

    #[test]
    fn offers_columns_in_select_list_after_comma() {
        let sql = "SELECT CustomerId, Order";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.kind == CompletionKind::Column }),
            "SELECT list after comma should offer columns, got {:?}",
            labels(&items)
        );
    }

    // ---- Expression keywords in expression contexts -------------------

    #[test]
    fn offers_expr_keywords_in_where_clause() {
        let sql = "SELECT * FROM Sales.SalesOrder WHERE OrderId = 1 AN";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.label == "AND" && item.kind == CompletionKind::Keyword }),
            "WHERE clause should offer AND keyword, got {:?}",
            labels(&items)
        );
    }

    #[test]
    fn offers_expr_keywords_in_order_by() {
        let sql = "SELECT * FROM Sales.SalesOrder ORDER BY OrderId DE";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.label == "DESC" && item.kind == CompletionKind::Keyword }),
            "ORDER BY should offer DESC keyword, got {:?}",
            labels(&items)
        );
    }

    // https://github.com/microsoft/azuredatastudio/issues/25762
    #[test]
    fn desc_outranks_snippets_at_every_keystroke() {
        for typed in ["de", "des", "desc", "DESC"] {
            let sql = format!("SELECT * FROM Sales.SalesOrder ORDER BY OrderId {typed}");
            let items = complete(&sql, sql.len(), &cookbook_catalog());
            let desc = items
                .iter()
                .position(|item| item.label == "DESC" && item.kind == CompletionKind::Keyword)
                .unwrap_or_else(|| panic!("{typed}: no DESC in {:?}", labels(&items)));
            assert!(
                items[..desc]
                    .iter()
                    .all(|item| item.kind != CompletionKind::Snippet),
                "{typed}: a snippet outranks DESC: {:?}",
                labels(&items)
            );
        }
    }

    // ---- Latency budget with clause context ---------------------------

    #[test]
    fn clause_aware_completion_stays_under_latency_budget() {
        let mut catalog = cookbook_catalog();
        for idx in 0..1_000 {
            catalog.objects.push(CompletionObject {
                database: Some("AppDb".to_string()),
                schema: Some("Sales".to_string()),
                name: format!("Table{idx}"),
                kind: ObjectKind::Table,
                columns: vec!["Id".to_string(), "Name".to_string()],
                parameters: Vec::new(),
                foreign_keys: Vec::new(),
            });
        }
        let sql = "SELECT * FROM Sales.Customer c JOIN Sales.SalesOrder o ON c.CustomerId = o.CustomerId WHERE Cust";
        sqlly_testkit::assert_fastest_within(std::time::Duration::from_millis(50), || {
            let started = Instant::now();
            let items = complete(sql, sql.len(), &catalog);
            let took = started.elapsed();
            assert!(!items.is_empty());
            took
        });
    }

    // ---- Scanner integration: literals, comments, brackets ------------

    #[test]
    fn string_literal_parens_ignored() {
        // Parens inside string literals should not affect depth tracking.
        let sql = "SELECT * FROM Sales.Customer WHERE Name = '(test)' AND Cust";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.label == "CustomerId" && item.kind == CompletionKind::Column }),
            "string literal parens should not affect depth, got {:?}",
            labels(&items)
        );
    }

    #[test]
    fn line_comment_does_not_affect_clause_detection() {
        let sql = "SELECT * FROM Sales.Customer -- this is a comment\n WHERE Cust";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.label == "CustomerId" && item.kind == CompletionKind::Column }),
            "line comment should not affect clause detection"
        );
    }

    #[test]
    fn block_comment_does_not_affect_clause_detection() {
        let sql = "SELECT * FROM /* comment */ Sales.Customer WHERE Cust";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.label == "CustomerId" && item.kind == CompletionKind::Column }),
            "block comment should not affect clause detection"
        );
    }

    #[test]
    fn bracket_identifier_in_from_clause() {
        // Bracketed identifiers should be handled by the scanner.
        let sql = "SELECT * FROM [Sales].[Customer] WHERE Cust";
        let items = complete(sql, sql.len(), &cookbook_catalog());
        assert!(
            items
                .iter()
                .any(|item| { item.label == "CustomerId" && item.kind == CompletionKind::Column }),
            "bracketed identifiers in FROM should resolve, got {:?}",
            labels(&items)
        );
    }

    /// Feedback ifb_3798: `update` typed after a finished `SELECT … FROM t
    /// AS x` opens a new statement. It is neither the SELECT's post-FROM
    /// position (no WHERE / JOIN family) nor, without the alias, the alias of
    /// `t`; it offers the tables as UPDATE targets and none of the previous
    /// statement's columns.
    #[test]
    fn a_statement_keyword_after_a_finished_select_starts_a_new_statement() {
        let catalog = catalog();
        for sql in [
            "SELECT *\nFROM sales.Orders AS o\n\nupdate ",
            "SELECT *\nFROM sales.Orders\n\nupdate ",
            "SELECT *\nFROM sales.Orders o WHERE o.OrderId = \n\nupdate ",
            "SELECT * FROM sales.Orders o;\ndelete ",
            "SELECT * FROM sales.Orders o\nGO\nmerge ",
        ] {
            let items = complete(sql, sql.len(), &catalog);
            let got = labels(&items);
            assert_eq!(
                got.first().map(String::as_str),
                Some("sales.Orders"),
                "{sql:?}: {got:?}"
            );
            // The post-FROM clause keywords (the general keyword list still
            // carries bare JOIN / WHERE at its floor score) and the previous
            // statement's columns are gone.
            for bad in ["INNER JOIN", "LEFT JOIN", "o.OrderId", "OrderId"] {
                assert!(
                    !got.iter().any(|l| l == bad),
                    "{sql:?} offered {bad}: {got:?}"
                );
            }
        }

        // A new SELECT does not inherit the previous statement's alias.
        let sql = "SELECT *\nFROM sales.Orders AS o\n\nselect ";
        let got = labels(&complete(sql, sql.len(), &catalog));
        assert!(!got.iter().any(|l| l == "o.OrderId"), "{got:?}");

        // A fresh INSERT leads with INTO.
        let sql = "SELECT 1\n\ninsert ";
        let got = labels(&complete(sql, sql.len(), &catalog));
        assert_eq!(got.first().map(String::as_str), Some("INTO"), "{got:?}");

        // Keyword look-alikes inside the statement do not end it: the alias
        // columns are still in scope after them.
        let sql = "SELECT 'update', [delete], o.OrderId FROM sales.Orders o WHERE o.";
        let got = labels(&complete(sql, sql.len(), &catalog));
        assert!(got.iter().any(|l| l == "o.CustomerId"), "{got:?}");
    }

    /// Feedback ifb_0fbc: `SET ▏` offers the engine's settable options and
    /// nothing else — no built-in or user functions, no tables — while
    /// `UPDATE t SET ▏` keeps offering the table's columns.
    #[test]
    fn a_settings_statement_offers_only_settable_names() {
        let catalog = cookbook_catalog();
        let sql = "SET ";
        let items = complete(sql, sql.len(), &catalog);
        let got = labels(&items);
        assert!(got.iter().any(|l| l == "NOCOUNT"), "{got:?}");
        assert!(
            items.iter().all(|i| i.kind == CompletionKind::Keyword),
            "only keywords after SET: {got:?}"
        );
        for bad in ["GETDATE", "ABS", "Sales.Customer", "HR.Department"] {
            assert!(!got.iter().any(|l| l == bad), "SET offered {bad}: {got:?}");
        }

        let sql = "UPDATE Sales.Customer SET ";
        let got = labels(&complete(sql, sql.len(), &catalog));
        assert!(got.iter().any(|l| l == "FullName"), "{got:?}");
        assert!(!got.iter().any(|l| l == "NOCOUNT"), "{got:?}");
    }

    #[test]
    fn scan_aware_latency_budget() {
        let mut catalog = cookbook_catalog();
        for idx in 0..1_000 {
            catalog.objects.push(CompletionObject {
                database: Some("AppDb".to_string()),
                schema: Some("Sales".to_string()),
                name: format!("Table{idx}"),
                kind: ObjectKind::Table,
                columns: vec!["Id".to_string(), "Name".to_string()],
                parameters: Vec::new(),
                foreign_keys: Vec::new(),
            });
        }
        // Complex query with comments, string literals, subquery, and CTE.
        let sql = "WITH cte AS (SELECT a FROM t1) \
                   SELECT * FROM cte /* comment */ \
                   WHERE Name = 'test' AND Id IN \
                   (SELECT Id FROM HR.Department WHERE Dep)";
        sqlly_testkit::assert_fastest_within(std::time::Duration::from_millis(50), || {
            let started = Instant::now();
            let items = complete(sql, sql.len(), &catalog);
            let took = started.elapsed();
            assert!(!items.is_empty());
            took
        });
    }

    /// DbGate #1500: a MySQL partition list between the table and its alias
    /// (`FROM orders PARTITION (p0) a`) hid the alias, so `a.` offered nothing.
    #[test]
    fn alias_after_a_mysql_partition_list_resolves() {
        for sql in [
            "SELECT a. FROM sales.Orders PARTITION (p0) a",
            "SELECT a. FROM sales.Orders PARTITION (p0, p1) AS a",
            "SELECT a. FROM sales.Orders PARTITION (p0) a WHERE a.OrderId = 1",
            "SELECT a. FROM appdb.sales.Orders partition (p0) a JOIN sales.Orders b ON 1 = 1",
        ] {
            let cursor = sql.find("a.").unwrap() + 2;
            let items = complete(sql, cursor, &catalog());
            assert!(
                items.iter().any(|i| i.label == "a.OrderId"),
                "{sql}: {:?}",
                labels(&items)
            );
        }
        // The plain alias form keeps working.
        let sql = "SELECT a. FROM sales.Orders a";
        let items = complete(sql, 9, &catalog());
        assert!(items.iter().any(|i| i.label == "a.OrderId"));
    }

    #[test]
    fn clickhouse_server_completion_covers_ddl_clauses_table_functions_and_slot_values() {
        let cat = catalog();

        // 1. Column data types preserve ClickHouse casing and exclude engines/codecs.
        let ddl = "CREATE TABLE events (id ";
        let items = complete_for_server(ddl, ddl.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            items.iter().any(|i| i.label == "UInt64"),
            "{:?}",
            labels(&items)
        );
        assert!(
            items.iter().any(|i| i.label == "LowCardinality"),
            "{:?}",
            labels(&items)
        );
        assert!(!items.iter().any(|i| i.label == "UINT64"));
        assert!(!items.iter().any(|i| i.label == "MergeTree"));
        assert!(!items.iter().any(|i| i.label == "ZSTD"));

        // 2. CODEC(...) offers codecs; ENGINE = offers engines; table tail offers ClickHouse clauses.
        let codec_sql = "CREATE TABLE events (id UInt64 CODEC(";
        let codec_items =
            complete_for_server(codec_sql, codec_sql.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            codec_items.iter().any(|i| i.label == "ZSTD"),
            "{:?}",
            labels(&codec_items)
        );
        assert!(!codec_items.iter().any(|i| i.label == "UInt64"));

        let engine_sql = "CREATE TABLE events (id UInt64) ENGINE = ";
        let engine_items =
            complete_for_server(engine_sql, engine_sql.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            engine_items.iter().any(|i| i.label == "MergeTree"),
            "{:?}",
            labels(&engine_items)
        );
        assert!(!engine_items.iter().any(|i| i.label == "UInt64"));

        let tail_sql = "CREATE TABLE events (id UInt64, ts DateTime) ";
        let tail_items =
            complete_for_server(tail_sql, tail_sql.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            tail_items.iter().any(|i| i.label == "ENGINE ="),
            "{:?}",
            labels(&tail_items)
        );
        assert!(tail_items.iter().any(|i| i.label == "ORDER BY"));
        assert!(tail_items.iter().any(|i| i.label == "PARTITION BY"));

        // 3. Table functions are retained in FROM / JOIN slots, scalar functions dropped.
        let from_sql = "SELECT * FROM num";
        let from_items =
            complete_for_server(from_sql, from_sql.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            from_items.iter().any(|i| i.label == "numbers"),
            "{:?}",
            labels(&from_items)
        );
        let s3_sql = "SELECT * FROM s3";
        let s3_items = complete_for_server(s3_sql, s3_sql.len(), &cat, DatabaseType::ClickHouse);
        assert!(s3_items.iter().any(|i| i.label == "s3"));
        let scalar_sql = "SELECT * FROM toStartOf";
        let scalar_items =
            complete_for_server(scalar_sql, scalar_sql.len(), &cat, DatabaseType::ClickHouse);
        assert!(!scalar_items.iter().any(|i| i.label == "toStartOfHour"));

        // 4. PREWHERE, FINAL, ARRAY JOIN, LIMIT ... BY, scalar WITH, and ClickHouse scanner tokens.
        let ch_query = "WITH 'it\\'s' AS tag_filter, recent AS (SELECT OrderId FROM sales.Orders) SELECT o.OrderId # FROM fake\nFROM sales.Orders FINAL AS o LEFT ARRAY JOIN tags AS tag PREWHERE ";
        let pw_items =
            complete_for_server(ch_query, ch_query.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            pw_items.iter().any(|i| i.label == "o.OrderId"),
            "{:?}",
            labels(&pw_items)
        );
        assert!(
            pw_items.iter().any(|i| i.label == "tag_filter"),
            "{:?}",
            labels(&pw_items)
        );

        let limit_by = "SELECT OrderId, CustomerId FROM sales.Orders LIMIT 5 BY ";
        let lb_items =
            complete_for_server(limit_by, limit_by.len(), &cat, DatabaseType::ClickHouse);
        assert!(
            lb_items.iter().any(|i| i.label == "CustomerId"),
            "{:?}",
            labels(&lb_items)
        );

        // 5. dateDiff unit slot values (unquoted and inside string quotes).
        let diff_unquoted =
            slot_value_items_for_server(DatabaseType::ClickHouse, "SELECT dateDiff(", 16);
        let day_item = diff_unquoted
            .iter()
            .find(|i| i.label == "day")
            .expect("day");
        assert_eq!(day_item.insert_text, "'day'");

        let diff_quoted = slot_value_items_for_server(
            DatabaseType::ClickHouse,
            "SELECT dateDiff('da', a, b)",
            19,
        );
        let day_q = diff_quoted.iter().find(|i| i.label == "day").expect("day");
        assert_eq!(day_q.insert_text, "'day'");
        assert_eq!(day_q.replace_span, Some((16, 20)));
    }
}
