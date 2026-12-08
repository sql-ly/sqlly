//! Pure visual-query-builder state and SQL generation.
//!
//! No gpui: table/join/column/filter state maps to one SELECT per dialect.
//! The overlay view formats the one-line result; this module never executes SQL.

use sqlly_core::ObjectKind;
use sqlly_intel::intellisense::{CompletionCatalog, CompletionObject, FkRelation};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use crate::grid_filter_builder::{BuilderOp, predicate_sql};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Inner => "INNER",
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
            Self::Full => "FULL",
        }
    }

    fn cycle(self) -> Self {
        match self {
            Self::Inner => Self::Left,
            Self::Left => Self::Right,
            Self::Right => Self::Full,
            Self::Full => Self::Inner,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    None,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl Aggregate {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Count => "COUNT",
            Self::Sum => "SUM",
            Self::Avg => "AVG",
            Self::Min => "MIN",
            Self::Max => "MAX",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::None => Self::Count,
            Self::Count => Self::Sum,
            Self::Sum => Self::Avg,
            Self::Avg => Self::Min,
            Self::Min => Self::Max,
            Self::Max => Self::None,
        }
    }

    fn wrap(self, expr: &str) -> String {
        match self {
            Self::None => expr.to_string(),
            Self::Count => format!("COUNT({expr})"),
            Self::Sum => format!("SUM({expr})"),
            Self::Avg => format!("AVG({expr})"),
            Self::Min => format!("MIN({expr})"),
            Self::Max => format!("MAX({expr})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

impl SortDir {
    pub fn sql(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub schema: String,
    pub name: String,
    pub alias: String,
    pub columns: Vec<String>,
    pub position: (f32, f32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub from: usize,
    pub from_column: String,
    pub to: usize,
    pub to_column: String,
    pub kind: JoinKind,
    pub from_fk: bool,
    /// `Some(probability)` when this join was inferred by the decision model
    /// rather than declared (FK) or drawn by the user. `from_fk: false` alone
    /// already means "user-drawn", so inferred joins carry their own marker.
    pub inferred: Option<f32>,
    /// The join's whole ON condition as written, for a join read from an
    /// existing view whose condition is more than one column equality
    /// (`a.x = b.x AND a.y = b.y`, a literal test, …). When set it replaces
    /// the `from_column = to_column` pair in the generated SQL; `from`/`to`
    /// still name the two tables so the canvas can draw the line.
    pub on_sql: Option<String>,
}

/// Which selected column a piece of UI belongs to; see
/// [`QueryBuilderState::column_identities`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnIdentity {
    pub table: usize,
    pub column: String,
    pub aggregate: Aggregate,
    pub expression: Option<String>,
    pub occurrence: usize,
}

/// Space between table cards when they are laid out automatically.
pub const CARD_GAP: f32 = 20.0;

/// Where cards of the given heights go when laid out left to right and
/// wrapped to the canvas width: as many `card_w` columns as fit (at least
/// one), each row as tall as its tallest card. Coordinates are canvas-local,
/// so nothing lands under the side panels or off the right edge.
pub fn flow_card_positions(
    heights: &[f32],
    card_w: f32,
    gap: f32,
    canvas_w: f32,
) -> Vec<(f32, f32)> {
    let per_row = (((canvas_w + gap) / (card_w + gap)).floor() as usize).max(1);
    let mut out = Vec::with_capacity(heights.len());
    let mut y = 0.0;
    for row in heights.chunks(per_row) {
        for (col, _) in row.iter().enumerate() {
            out.push((col as f32 * (card_w + gap), y));
        }
        y += row.iter().copied().fold(0.0, f32::max) + gap;
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedColumn {
    pub table: usize,
    pub column: String,
    pub aggregate: Aggregate,
    pub alias: Option<String>,
    /// A calculated column (`a.Price * a.Qty`, `CASE …`, a window
    /// function, …) kept as written. When set, `table`/`column`/`aggregate`
    /// are ignored and `table` is [`EXPRESSION_TABLE`].
    pub expression: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub table: usize,
    pub column: String,
    pub op: BuilderOp,
    pub a: String,
    pub b: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderBy {
    pub table: usize,
    pub column: String,
    pub dir: SortDir,
    /// A sort key that is not a plain column (`2`, an alias, `UPPER(x)`),
    /// kept as written; `dir` still applies. `table` is [`EXPRESSION_TABLE`].
    pub expression: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryBuilderState {
    pub tables: Vec<TableRef>,
    pub joins: Vec<Join>,
    pub columns: Vec<SelectedColumn>,
    pub conditions: Vec<Condition>,
    pub group_by: Vec<(usize, String)>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<u64>,
    pub distinct: bool,
    /// WHERE conditions the structured filter rows cannot express, kept as
    /// written and ANDed after them.
    pub where_raw: Vec<String>,
    /// GROUP BY items that are not plain columns, kept as written.
    pub group_by_raw: Vec<String>,
    /// The HAVING condition, kept as written.
    pub having: Option<String>,
}

/// `table` index of a selected column or sort key that is a free-form
/// expression rather than a column of one table. Never a real index, so
/// table removal and reindexing leave it alone.
pub const EXPRESSION_TABLE: usize = usize::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    NoTables,
    NoColumns,
    DisconnectedTable(String),
    EmptyGroupByWithAggregates,
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTables => {
                f.write_str(&crate::localization::text("query.builder.error_no_tables"))
            }
            Self::NoColumns => {
                f.write_str(&crate::localization::text("query.builder.error_no_columns"))
            }
            Self::DisconnectedTable(alias) => f.write_str(&crate::localization::format(
                "query.builder.error_disconnected_table",
                &[("alias", alias)],
            )),
            Self::EmptyGroupByWithAggregates => {
                f.write_str(&crate::localization::text("query.builder.error_group_by"))
            }
        }
    }
}

impl QueryBuilderState {
    /// Add a catalog table (dedupe by schema+name → returns existing index);
    /// alias `t{n}`; positions cascade (x += 260, wrap every 4).
    pub fn add_table(&mut self, obj: &CompletionObject) -> usize {
        let schema = obj.schema.clone().unwrap_or_default();
        if let Some(i) = self
            .tables
            .iter()
            .position(|t| t.schema == schema && t.name == obj.name)
        {
            return i;
        }
        let n = self.tables.len();
        let col = n % 4;
        let row = n / 4;
        let alias = next_alias(&self.tables);
        self.tables.push(TableRef {
            schema,
            name: obj.name.clone(),
            alias,
            columns: obj.columns.clone(),
            position: (col as f32 * 260.0, row as f32 * 280.0),
        });
        n
    }

    pub fn remove_table(&mut self, index: usize) {
        if index >= self.tables.len() {
            return;
        }
        self.tables.remove(index);
        self.joins.retain(|j| j.from != index && j.to != index);
        self.columns
            .retain(|c| c.expression.is_some() || c.table != index);
        self.conditions.retain(|c| c.table != index);
        self.group_by.retain(|(t, _)| *t != index);
        self.order_by
            .retain(|o| o.expression.is_some() || o.table != index);
        let reindex = |t: &mut usize| {
            if *t != EXPRESSION_TABLE && *t > index {
                *t -= 1;
            }
        };
        for j in &mut self.joins {
            reindex(&mut j.from);
            reindex(&mut j.to);
        }
        for c in &mut self.columns {
            reindex(&mut c.table);
        }
        for c in &mut self.conditions {
            reindex(&mut c.table);
        }
        for (t, _) in &mut self.group_by {
            reindex(t);
        }
        for o in &mut self.order_by {
            reindex(&mut o.table);
        }
    }

    pub fn toggle_column(&mut self, table: usize, column: &str) {
        if let Some(i) = self.columns.iter().position(|c| {
            c.expression.is_none()
                && c.table == table
                && c.column == column
                && c.aggregate == Aggregate::None
        }) {
            let removed = self.columns.remove(i);
            self.group_by
                .retain(|(t, col)| !(*t == removed.table && col == &removed.column));
            return;
        }
        self.columns.push(SelectedColumn {
            table,
            column: column.to_string(),
            aggregate: Aggregate::None,
            alias: None,
            expression: None,
        });
    }

    /// A stable identity per selected column, in order, for UI state that
    /// must follow a column rather than its row (the alias boxes). Two
    /// otherwise-identical columns are told apart by occurrence.
    pub fn column_identities(&self) -> Vec<ColumnIdentity> {
        let mut out: Vec<ColumnIdentity> = Vec::with_capacity(self.columns.len());
        for c in &self.columns {
            let occurrence = out
                .iter()
                .filter(|k| {
                    k.table == c.table
                        && k.column == c.column
                        && k.aggregate == c.aggregate
                        && k.expression == c.expression
                })
                .count();
            out.push(ColumnIdentity {
                table: c.table,
                column: c.column.clone(),
                aggregate: c.aggregate,
                expression: c.expression.clone(),
                occurrence,
            });
        }
        out
    }

    pub fn column_selected(&self, table: usize, column: &str) -> bool {
        self.columns
            .iter()
            .any(|c| c.expression.is_none() && c.table == table && c.column == column)
    }

    #[allow(dead_code)]
    pub fn set_join_kind(&mut self, join: usize, kind: JoinKind) {
        if let Some(j) = self.joins.get_mut(join) {
            j.kind = kind;
        }
    }

    pub fn cycle_join_kind(&mut self, join: usize) {
        if let Some(j) = self.joins.get_mut(join) {
            j.kind = j.kind.cycle();
        }
    }

    /// The generated SELECT will have an ORDER BY clause.
    pub fn sorts(&self) -> bool {
        self.order_by.iter().any(|o| match o.expression.as_deref() {
            Some(expr) => !expr.trim().is_empty(),
            None => self.tables.get(o.table).is_some(),
        })
    }

    /// A key per output column, in order: the alias when there is one,
    /// otherwise the column name, aggregate call or expression as written.
    /// Two states whose keys match produce the same columns under the same
    /// names; it is a comparison key, not the engine's own naming of
    /// unaliased expressions.
    pub fn output_column_keys(&self) -> Vec<String> {
        self.columns
            .iter()
            .map(|c| {
                if let Some(alias) = c.alias.as_deref().filter(|a| !a.is_empty()) {
                    return alias.to_string();
                }
                if let Some(expr) = c.expression.as_deref() {
                    return expr.trim().to_string();
                }
                match c.aggregate {
                    Aggregate::None => c.column.clone(),
                    agg => format!("{}({})", agg.label(), c.column),
                }
            })
            .collect()
    }

    /// The SELECT with no primary-key knowledge (the strict GROUP BY check
    /// everywhere). The builder itself goes through [`Self::to_sql_with_keys`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn to_sql(&self, db: DatabaseType) -> Result<String, BuildError> {
        self.to_sql_with_keys(db, &|_| Vec::new())
    }

    /// [`Self::to_sql`] with each table's primary key from `primary_key`
    /// (empty when unknown). PostgreSQL treats every column of a table as
    /// grouped once its whole primary key is in GROUP BY (functional
    /// dependency), so the GROUP BY check accepts those columns there.
    pub fn to_sql_with_keys(
        &self,
        db: DatabaseType,
        primary_key: &dyn Fn(&TableRef) -> Vec<String>,
    ) -> Result<String, BuildError> {
        if self.tables.is_empty() {
            return Err(BuildError::NoTables);
        }
        if self.columns.is_empty() {
            return Err(BuildError::NoColumns);
        }
        if let Some(alias) = disconnected_alias(self) {
            return Err(BuildError::DisconnectedTable(alias));
        }
        if has_incomplete_group_by(self, db, primary_key) {
            return Err(BuildError::EmptyGroupByWithAggregates);
        }

        let mut sql = String::from("SELECT ");
        if self.distinct {
            sql.push_str("DISTINCT ");
        }
        if let Some(n) = self.limit
            && uses_top(db)
        {
            sql.push_str(&format!("TOP ({n}) "));
        }
        let col_sql: Vec<String> = self
            .columns
            .iter()
            .map(|c| render_selected(db, self, c))
            .collect();
        sql.push_str(&col_sql.join(", "));

        let t0 = &self.tables[0];
        sql.push_str(" FROM ");
        sql.push_str(&table_source(db, t0));

        let mysql_full = db.connection_kind() == ConnectionKind::MySqlWire;
        for join in &self.joins {
            let (kind_sql, comment) = if join.kind == JoinKind::Full && mysql_full {
                ("LEFT JOIN", " /* FULL JOIN is not supported on MySQL */")
            } else {
                (join_keyword(join.kind), "")
            };
            let Some(from_t) = self.tables.get(join.from) else {
                continue;
            };
            let Some(to_t) = self.tables.get(join.to) else {
                continue;
            };
            // FROM is always table 0. JOIN the other endpoint of this edge.
            let join_table = if join.from == 0 || (join.to != 0 && join.from <= join.to) {
                to_t
            } else {
                from_t
            };
            sql.push(' ');
            sql.push_str(kind_sql);
            sql.push(' ');
            sql.push_str(&table_source(db, join_table));
            sql.push_str(" ON ");
            match join.on_sql.as_deref().filter(|on| !on.trim().is_empty()) {
                Some(on) => sql.push_str(on.trim()),
                None => {
                    sql.push_str(&qualify_col(db, from_t, &join.from_column));
                    sql.push_str(" = ");
                    sql.push_str(&qualify_col(db, to_t, &join.to_column));
                }
            }
            sql.push_str(comment);
        }

        let mut where_parts = Vec::new();
        for cond in &self.conditions {
            let Some(table) = self.tables.get(cond.table) else {
                continue;
            };
            let expr = qualify_col(db, table, &cond.column);
            if let Some(pred) = predicate_sql(db, &expr, cond.op, &cond.a, &cond.b) {
                where_parts.push(pred);
            }
        }
        let raw_where: Vec<&str> = self
            .where_raw
            .iter()
            .map(|w| w.trim())
            .filter(|w| !w.is_empty())
            .collect();
        let several = where_parts.len() + raw_where.len() > 1;
        for raw in raw_where {
            // A condition with a top-level OR needs its own parentheses once
            // another condition is ANDed next to it.
            if several && has_top_level_or(db, raw) {
                where_parts.push(format!("({raw})"));
            } else {
                where_parts.push(raw.to_string());
            }
        }
        if !where_parts.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_parts.join(" AND "));
        }

        if !self.group_by.is_empty() || !self.group_by_raw.is_empty() {
            let groups: Vec<String> = self
                .group_by
                .iter()
                .filter_map(|(t, col)| self.tables.get(*t).map(|table| qualify_col(db, table, col)))
                .chain(
                    self.group_by_raw
                        .iter()
                        .map(|g| g.trim())
                        .filter(|g| !g.is_empty())
                        .map(str::to_string),
                )
                .collect();
            if !groups.is_empty() {
                sql.push_str(" GROUP BY ");
                sql.push_str(&groups.join(", "));
            }
        }

        if let Some(having) = self
            .having
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            sql.push_str(" HAVING ");
            sql.push_str(having);
        }

        if !self.order_by.is_empty() {
            let orders: Vec<String> = self
                .order_by
                .iter()
                .filter_map(|o| {
                    if let Some(expr) = o.expression.as_deref() {
                        let expr = expr.trim();
                        return (!expr.is_empty()).then(|| format!("{expr} {}", o.dir.sql()));
                    }
                    let table = self.tables.get(o.table)?;
                    let expr = order_expr(db, self, table, o);
                    Some(format!("{expr} {}", o.dir.sql()))
                })
                .collect();
            if !orders.is_empty() {
                sql.push_str(" ORDER BY ");
                sql.push_str(&orders.join(", "));
            }
        }

        if let Some(n) = self.limit
            && !uses_top(db)
        {
            sql.push_str(&format!(" LIMIT {n}"));
        }

        Ok(sql)
    }
}

/// True when `sql` has an OR outside any parentheses, so ANDing something
/// next to it would change its meaning.
pub(crate) fn has_top_level_or(db: DatabaseType, sql: &str) -> bool {
    use sqlly_lang::sqllex::{StrictLexer, TokenKind};
    let mut depth = 0i32;
    for token in StrictLexer::tokenize(sql, db.family()) {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Keyword | TokenKind::Ident(sqlly_lang::sqllex::IdentQuote::None)
                if depth == 0 && token.text.eq_ignore_ascii_case("OR") =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn uses_top(db: DatabaseType) -> bool {
    db.connection_kind() == ConnectionKind::Tds
}

fn join_keyword(kind: JoinKind) -> &'static str {
    match kind {
        JoinKind::Inner => "INNER JOIN",
        JoinKind::Left => "LEFT JOIN",
        JoinKind::Right => "RIGHT JOIN",
        JoinKind::Full => "FULL JOIN",
    }
}

fn table_source(db: DatabaseType, table: &TableRef) -> String {
    let name = if table.schema.is_empty() {
        db.quote_identifier(&table.name)
    } else {
        format!(
            "{}.{}",
            db.quote_identifier(&table.schema),
            db.quote_identifier(&table.name)
        )
    };
    format!("{} AS {}", name, db.quote_identifier(&table.alias))
}

fn qualify_col(db: DatabaseType, table: &TableRef, column: &str) -> String {
    format!(
        "{}.{}",
        db.quote_identifier(&table.alias),
        db.quote_identifier(column)
    )
}

fn render_selected(db: DatabaseType, state: &QueryBuilderState, col: &SelectedColumn) -> String {
    if let Some(expr) = col.expression.as_deref() {
        let mut out = expr.trim().to_string();
        if let Some(alias) = col.alias.as_deref().filter(|a| !a.is_empty()) {
            out.push_str(" AS ");
            out.push_str(&db.quote_identifier(alias));
        }
        return out;
    }
    let Some(table) = state.tables.get(col.table) else {
        return String::new();
    };
    let inner = if col.aggregate == Aggregate::Count && col.column == "*" {
        "*".to_string()
    } else {
        qualify_col(db, table, &col.column)
    };
    let mut expr = col.aggregate.wrap(&inner);
    if let Some(alias) = col.alias.as_deref().filter(|a| !a.is_empty()) {
        expr.push_str(" AS ");
        expr.push_str(&db.quote_identifier(alias));
    }
    expr
}

fn order_expr(
    db: DatabaseType,
    state: &QueryBuilderState,
    table: &TableRef,
    order: &OrderBy,
) -> String {
    if let Some(sel) = state
        .columns
        .iter()
        .find(|c| c.expression.is_none() && c.table == order.table && c.column == order.column)
        && let Some(alias) = sel.alias.as_deref().filter(|a| !a.is_empty())
    {
        return db.quote_identifier(alias);
    }
    qualify_col(db, table, &order.column)
}

fn has_incomplete_group_by(
    state: &QueryBuilderState,
    db: DatabaseType,
    primary_key: &dyn Fn(&TableRef) -> Vec<String>,
) -> bool {
    // Free-form grouping or calculated columns are beyond what this check
    // can reason about; the engine judges those.
    if !state.group_by_raw.is_empty() {
        return false;
    }
    let any_agg = state
        .columns
        .iter()
        .any(|c| c.expression.is_none() && c.aggregate != Aggregate::None);
    if !any_agg {
        return false;
    }
    let grouped = |table: usize, column: &str| {
        state
            .group_by
            .iter()
            .any(|(t, col)| *t == table && col == column)
    };
    let mut key_grouped: Vec<(usize, bool)> = Vec::new();
    let mut whole_key_grouped = |table: usize| -> bool {
        if !groups_by_functional_dependency(db) {
            return false;
        }
        if let Some((_, known)) = key_grouped.iter().find(|(t, _)| *t == table) {
            return *known;
        }
        let known = state.tables.get(table).is_some_and(|t| {
            let key = primary_key(t);
            !key.is_empty() && key.iter().all(|k| grouped(table, k))
        });
        key_grouped.push((table, known));
        known
    };
    state.columns.iter().any(|c| {
        c.expression.is_none()
            && c.aggregate == Aggregate::None
            && !grouped(c.table, &c.column)
            && !whole_key_grouped(c.table)
    })
}

/// PostgreSQL accepts a table's other columns in a grouped SELECT once its
/// whole primary key is grouped. CockroachDB and the other engines don't
/// get that leniency here.
fn groups_by_functional_dependency(db: DatabaseType) -> bool {
    db.connection_kind() == ConnectionKind::PostgresWire && db != DatabaseType::CockroachDb
}

fn disconnected_alias(state: &QueryBuilderState) -> Option<String> {
    if state.tables.len() <= 1 {
        return None;
    }
    let n = state.tables.len();
    let mut seen = vec![false; n];
    let mut stack = vec![0usize];
    seen[0] = true;
    while let Some(i) = stack.pop() {
        for j in &state.joins {
            let other = if j.from == i {
                Some(j.to)
            } else if j.to == i {
                Some(j.from)
            } else {
                None
            };
            if let Some(o) = other
                && o < n
                && !seen[o]
            {
                seen[o] = true;
                stack.push(o);
            }
        }
    }
    seen.iter()
        .position(|s| !s)
        .map(|i| state.tables[i].alias.clone())
}

fn next_alias(tables: &[TableRef]) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("t{n}");
        if tables.iter().all(|t| t.alias != candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn object_schema(obj: &CompletionObject) -> String {
    obj.schema.clone().unwrap_or_default()
}

fn resolve_fk_target(fk: &FkRelation, referencing_schema: &str) -> (String, String) {
    let schema = if fk.target_schema.is_empty() {
        referencing_schema.to_string()
    } else {
        fk.target_schema.clone()
    };
    (schema, fk.target_table.clone())
}

fn same_table(obj: &CompletionObject, schema: &str, name: &str) -> bool {
    object_schema(obj) == schema && obj.name == name
}

fn find_table_index(state: &QueryBuilderState, schema: &str, name: &str) -> Option<usize> {
    state
        .tables
        .iter()
        .position(|t| t.schema == schema && t.name == name)
}

pub(crate) fn join_dup(existing: &[Join], join: &Join) -> bool {
    existing.iter().any(|j| {
        (j.from == join.from
            && j.to == join.to
            && j.from_column == join.from_column
            && j.to_column == join.to_column)
            || (j.from == join.to
                && j.to == join.from
                && j.from_column == join.to_column
                && j.to_column == join.from_column)
    })
}

/// Every FK relation between `new_table` and the tables already in `state`,
/// both directions, as ready `Join`s (kind Inner, from_fk true). An empty
/// `target_schema` resolves to the referencing object's schema.
pub fn suggest_joins(
    catalog: &CompletionCatalog,
    state: &QueryBuilderState,
    new_table: usize,
) -> Vec<Join> {
    let Some(added) = state.tables.get(new_table) else {
        return Vec::new();
    };
    let Some(added_obj) = catalog
        .objects
        .iter()
        .find(|o| same_table(o, &added.schema, &added.name))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // Outbound FKs on the newly added table.
    for fk in &added_obj.foreign_keys {
        let (ts, tn) = resolve_fk_target(fk, &added.schema);
        if let Some(to) = find_table_index(state, &ts, &tn)
            && to != new_table
        {
            let join = Join {
                from: new_table,
                from_column: fk.column.clone(),
                to,
                to_column: fk.target_column.clone(),
                kind: JoinKind::Inner,
                from_fk: true,
                inferred: None,
                on_sql: None,
            };
            if !join_dup(&out, &join) && !join_dup(&state.joins, &join) {
                out.push(join);
            }
        }
    }
    // Inbound FKs: existing tables pointing at the new table.
    for (i, table) in state.tables.iter().enumerate() {
        if i == new_table {
            continue;
        }
        let Some(obj) = catalog
            .objects
            .iter()
            .find(|o| same_table(o, &table.schema, &table.name))
        else {
            continue;
        };
        for fk in &obj.foreign_keys {
            let (ts, tn) = resolve_fk_target(fk, &table.schema);
            if ts == added.schema && tn == added.name {
                let join = Join {
                    from: i,
                    from_column: fk.column.clone(),
                    to: new_table,
                    to_column: fk.target_column.clone(),
                    kind: JoinKind::Inner,
                    from_fk: true,
                    inferred: None,
                    on_sql: None,
                };
                if !join_dup(&out, &join) && !join_dup(&state.joins, &join) {
                    out.push(join);
                }
            }
        }
    }
    out
}

/// Tables/views from the catalog, sorted by schema then name, filtered by a
/// case-insensitive substring on `schema.name`.
pub fn list_tables<'a>(catalog: &'a CompletionCatalog, filter: &str) -> Vec<&'a CompletionObject> {
    let needle = filter.trim().to_lowercase();
    let mut out: Vec<&CompletionObject> = catalog
        .objects
        .iter()
        .filter(|o| matches!(o.kind, ObjectKind::Table | ObjectKind::View))
        .filter(|o| {
            if needle.is_empty() {
                return true;
            }
            let schema = o.schema.as_deref().unwrap_or("");
            let key = format!("{schema}.{}", o.name);
            key.to_lowercase().contains(&needle)
        })
        .collect();
    out.sort_by(|a, b| {
        let sa = a.schema.as_deref().unwrap_or("");
        let sb = b.schema.as_deref().unwrap_or("");
        sa.cmp(sb).then_with(|| a.name.cmp(&b.name))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn customers() -> CompletionObject {
        CompletionObject::table(
            "dbo",
            "Customers",
            vec!["Id".into(), "CustomerId".into(), "Name".into()],
        )
    }

    fn orders() -> CompletionObject {
        let mut obj = CompletionObject::table(
            "dbo",
            "Orders",
            vec!["Id".into(), "CustomerId".into(), "Total".into()],
        );
        obj.foreign_keys.push(FkRelation {
            column: "CustomerId".into(),
            target_schema: "dbo".into(),
            target_table: "Customers".into(),
            target_column: "Id".into(),
            constraint: None,
        });
        obj
    }

    fn products() -> CompletionObject {
        CompletionObject::table("dbo", "Products", vec!["Id".into(), "Sku".into()])
    }

    fn catalog_two() -> CompletionCatalog {
        CompletionCatalog {
            objects: vec![customers(), orders()],
            ..Default::default()
        }
    }

    fn catalog_three() -> CompletionCatalog {
        CompletionCatalog {
            objects: vec![customers(), orders(), products()],
            ..Default::default()
        }
    }

    fn golden_state() -> QueryBuilderState {
        let catalog = catalog_two();
        let mut state = QueryBuilderState::default();
        state.add_table(&catalog.objects[0]);
        let i = state.add_table(&catalog.objects[1]);
        for join in suggest_joins(&catalog, &state, i) {
            state.joins.push(join);
        }
        state.set_join_kind(0, JoinKind::Left);
        state.toggle_column(0, "CustomerId");
        state.toggle_column(0, "Name");
        state.columns.push(SelectedColumn {
            table: 1,
            column: "*".into(),
            aggregate: Aggregate::Count,
            alias: Some("OrderCount".into()),
            expression: None,
        });
        state.conditions.push(Condition {
            table: 0,
            column: "Name".into(),
            op: BuilderOp::Contains,
            a: "ann".into(),
            b: String::new(),
        });
        state.conditions.push(Condition {
            table: 1,
            column: "Total".into(),
            op: BuilderOp::Ge,
            a: "10".into(),
            b: String::new(),
        });
        state.group_by = vec![(0, "CustomerId".into()), (0, "Name".into())];
        state.order_by.push(OrderBy {
            table: 1,
            column: "*".into(),
            dir: SortDir::Desc,
            expression: None,
        });
        state.limit = Some(50);
        state
    }

    /// Four cards on a ~620px canvas (the view designer between its table
    /// list and clause panel) used to go at x = 0, 260, 520, 780: the third
    /// slid under the panel and the fourth off the canvas. They now wrap.
    #[test]
    fn flow_card_positions_wrap_to_the_canvas_width() {
        let heights = [100.0, 140.0, 80.0, 60.0];
        let pos = flow_card_positions(&heights, 240.0, CARD_GAP, 620.0);
        assert_eq!(
            pos,
            vec![(0.0, 0.0), (260.0, 0.0), (0.0, 160.0), (260.0, 160.0)]
        );
        for (x, _) in &pos {
            assert!(x + 240.0 <= 620.0, "card at {x} overflows");
        }
        // Wide canvas: all four on one row.
        let wide = flow_card_positions(&heights, 240.0, CARD_GAP, 1100.0);
        assert!(wide.iter().all(|(_, y)| *y == 0.0), "{wide:?}");
        // Narrower than one card: still one column, stacked.
        let narrow = flow_card_positions(&heights, 240.0, CARD_GAP, 100.0);
        assert!(narrow.iter().all(|(x, _)| *x == 0.0), "{narrow:?}");
        assert_eq!(narrow[3].1, 100.0 + 140.0 + 80.0 + 3.0 * CARD_GAP);
    }

    #[test]
    fn add_table_dedupes_and_aliases() {
        let mut state = QueryBuilderState::default();
        let c = customers();
        let i0 = state.add_table(&c);
        let i1 = state.add_table(&c);
        assert_eq!(i0, 0);
        assert_eq!(i1, 0);
        assert_eq!(state.tables.len(), 1);
        assert_eq!(state.tables[0].alias, "t1");
        let i2 = state.add_table(&orders());
        assert_eq!(i2, 1);
        assert_eq!(state.tables[1].alias, "t2");
    }

    #[test]
    fn suggest_joins_outbound_and_inbound_fk() {
        let catalog = catalog_two();
        let mut state = QueryBuilderState::default();
        state.add_table(&catalog.objects[0]);
        let i = state.add_table(&catalog.objects[1]);
        let joins = suggest_joins(&catalog, &state, i);
        assert_eq!(joins.len(), 1);
        assert_eq!(joins[0].from, 1);
        assert_eq!(joins[0].from_column, "CustomerId");
        assert_eq!(joins[0].to, 0);
        assert_eq!(joins[0].to_column, "Id");
        assert!(joins[0].from_fk);
        assert_eq!(joins[0].kind, JoinKind::Inner);

        let mut inbound = QueryBuilderState::default();
        inbound.add_table(&catalog.objects[1]);
        let i = inbound.add_table(&catalog.objects[0]);
        let joins = suggest_joins(&catalog, &inbound, i);
        assert_eq!(joins.len(), 1);
        assert_eq!(joins[0].from, 0);
        assert_eq!(joins[0].to, 1);
    }

    #[test]
    fn suggest_joins_resolves_empty_target_schema() {
        let mut orders =
            CompletionObject::table("dbo", "Orders", vec!["Id".into(), "CustomerId".into()]);
        orders.foreign_keys.push(FkRelation {
            column: "CustomerId".into(),
            target_schema: String::new(),
            target_table: "Customers".into(),
            target_column: "Id".into(),
            constraint: None,
        });
        let catalog = CompletionCatalog {
            objects: vec![customers(), orders],
            ..Default::default()
        };
        let mut state = QueryBuilderState::default();
        state.add_table(&catalog.objects[0]);
        let i = state.add_table(&catalog.objects[1]);
        let joins = suggest_joins(&catalog, &state, i);
        assert_eq!(joins.len(), 1);
        assert_eq!(joins[0].to, 0);
        assert_eq!(joins[0].to_column, "Id");
    }

    #[test]
    fn remove_table_reindexes_everything() {
        let catalog = catalog_three();
        let mut state = QueryBuilderState::default();
        state.add_table(&catalog.objects[0]);
        let i1 = state.add_table(&catalog.objects[1]);
        let i2 = state.add_table(&catalog.objects[2]);
        state.joins.push(Join {
            from: i1,
            from_column: "CustomerId".into(),
            to: 0,
            to_column: "Id".into(),
            kind: JoinKind::Inner,
            from_fk: true,
            inferred: None,
            on_sql: None,
        });
        state.joins.push(Join {
            from: i2,
            from_column: "Id".into(),
            to: 0,
            to_column: "Id".into(),
            kind: JoinKind::Inner,
            from_fk: false,
            inferred: None,
            on_sql: None,
        });
        state.toggle_column(0, "Name");
        state.toggle_column(i1, "Total");
        state.toggle_column(i2, "Sku");
        state.conditions.push(Condition {
            table: i1,
            column: "Total".into(),
            op: BuilderOp::Ge,
            a: "1".into(),
            b: String::new(),
        });
        state.group_by.push((i2, "Sku".into()));
        state.order_by.push(OrderBy {
            table: i1,
            column: "Total".into(),
            dir: SortDir::Asc,
            expression: None,
        });
        state.remove_table(i1);
        assert_eq!(state.tables.len(), 2);
        assert_eq!(state.tables[0].name, "Customers");
        assert_eq!(state.tables[1].name, "Products");
        assert_eq!(state.joins.len(), 1);
        assert_eq!(state.joins[0].from, 1);
        assert_eq!(state.joins[0].to, 0);
        assert_eq!(state.columns.len(), 2);
        assert!(state.columns.iter().all(|c| c.table < 2));
        assert!(state.conditions.is_empty());
        assert_eq!(state.group_by, vec![(1, "Sku".into())]);
        assert!(state.order_by.is_empty());
    }

    #[test]
    fn to_sql_requires_tables_and_columns() {
        let state = QueryBuilderState::default();
        assert_eq!(
            state.to_sql(DatabaseType::Postgres),
            Err(BuildError::NoTables)
        );
        let mut state = QueryBuilderState::default();
        state.add_table(&customers());
        assert_eq!(
            state.to_sql(DatabaseType::Postgres),
            Err(BuildError::NoColumns)
        );
    }

    #[test]
    fn to_sql_disconnected_table_errors() {
        let mut state = QueryBuilderState::default();
        state.add_table(&customers());
        state.add_table(&products());
        state.toggle_column(0, "Name");
        match state.to_sql(DatabaseType::Postgres) {
            Err(BuildError::DisconnectedTable(alias)) => assert_eq!(alias, "t2"),
            other => panic!("expected disconnected, got {other:?}"),
        }
    }

    #[test]
    fn to_sql_group_by_validation() {
        let mut state = QueryBuilderState::default();
        state.add_table(&customers());
        state.toggle_column(0, "Name");
        state.columns.push(SelectedColumn {
            table: 0,
            column: "*".into(),
            aggregate: Aggregate::Count,
            alias: None,
            expression: None,
        });
        assert_eq!(
            state.to_sql(DatabaseType::Postgres),
            Err(BuildError::EmptyGroupByWithAggregates)
        );
        state.group_by.push((0, "Name".into()));
        assert!(state.to_sql(DatabaseType::Postgres).is_ok());
    }

    /// Customers grouped by its primary key `Id`, selecting `Name` and
    /// counting Orders.
    fn grouped_by_customer_key() -> QueryBuilderState {
        let mut state = QueryBuilderState::default();
        state.add_table(&customers());
        let orders_idx = state.add_table(&orders());
        state.joins.push(Join {
            from: orders_idx,
            from_column: "CustomerId".into(),
            to: 0,
            to_column: "Id".into(),
            kind: JoinKind::Left,
            from_fk: true,
            inferred: None,
            on_sql: None,
        });
        state.toggle_column(0, "Id");
        state.toggle_column(0, "Name");
        state.columns.push(SelectedColumn {
            table: orders_idx,
            column: "Id".into(),
            aggregate: Aggregate::Count,
            alias: Some("orders".into()),
            expression: None,
        });
        state.group_by.push((0, "Id".into()));
        state
    }

    fn customer_key(table: &TableRef) -> Vec<String> {
        match table.name.as_str() {
            "Customers" => vec!["Id".into()],
            _ => Vec::new(),
        }
    }

    #[test]
    fn postgres_group_by_the_whole_primary_key_covers_the_tables_other_columns() {
        let state = grouped_by_customer_key();
        let sql = state
            .to_sql_with_keys(DatabaseType::Postgres, &customer_key)
            .expect("functional dependency on the primary key");
        assert!(sql.ends_with("GROUP BY \"t1\".\"Id\""), "{sql}");
        // PostgreSQL-compatible hosted engines get the same leniency.
        assert!(
            state
                .to_sql_with_keys(DatabaseType::Supabase, &customer_key)
                .is_ok()
        );
    }

    #[test]
    fn group_by_primary_key_leniency_is_postgres_only_and_needs_the_key() {
        let state = grouped_by_customer_key();
        for db in [
            DatabaseType::SqlServer,
            DatabaseType::MySql,
            DatabaseType::Sqlite,
            DatabaseType::CockroachDb,
        ] {
            assert_eq!(
                state.to_sql_with_keys(db, &customer_key),
                Err(BuildError::EmptyGroupByWithAggregates),
                "{db:?}"
            );
        }
        // Without key information the check stays strict on PostgreSQL too.
        assert_eq!(
            state.to_sql(DatabaseType::Postgres),
            Err(BuildError::EmptyGroupByWithAggregates)
        );
        // A composite key needs every key column grouped.
        let composite = |t: &TableRef| -> Vec<String> {
            if t.name == "Customers" {
                vec!["Id".into(), "CustomerId".into()]
            } else {
                Vec::new()
            }
        };
        assert_eq!(
            state.to_sql_with_keys(DatabaseType::Postgres, &composite),
            Err(BuildError::EmptyGroupByWithAggregates)
        );
        let mut both = state.clone();
        both.group_by.push((0, "CustomerId".into()));
        assert!(
            both.to_sql_with_keys(DatabaseType::Postgres, &composite)
                .is_ok()
        );
        // Grouping one table's key never covers another table's columns.
        let mut other = state.clone();
        other.toggle_column(1, "Total");
        assert_eq!(
            other.to_sql_with_keys(DatabaseType::Postgres, &customer_key),
            Err(BuildError::EmptyGroupByWithAggregates)
        );
    }

    #[test]
    fn output_column_keys_and_sorts() {
        let mut state = grouped_by_customer_key();
        assert_eq!(state.output_column_keys(), vec!["Id", "Name", "orders"]);
        state.columns[2].alias = None;
        assert_eq!(state.output_column_keys()[2], "COUNT(Id)");
        assert!(!state.sorts());
        state.order_by.push(OrderBy {
            table: EXPRESSION_TABLE,
            column: String::new(),
            dir: SortDir::Asc,
            expression: Some("  ".into()),
        });
        assert!(!state.sorts(), "a blank sort expression renders nothing");
        state.order_by.push(OrderBy {
            table: 0,
            column: "Name".into(),
            dir: SortDir::Asc,
            expression: None,
        });
        assert!(state.sorts());
    }

    #[test]
    fn golden_sqlserver() {
        let sql = golden_state().to_sql(DatabaseType::SqlServer).expect("sql");
        assert_eq!(
            sql,
            "SELECT TOP (50) [t1].[CustomerId], [t1].[Name], COUNT(*) AS [OrderCount] FROM [dbo].[Customers] AS [t1] LEFT JOIN [dbo].[Orders] AS [t2] ON [t2].[CustomerId] = [t1].[Id] WHERE [t1].[Name] LIKE N'%ann%' AND [t2].[Total] >= 10 GROUP BY [t1].[CustomerId], [t1].[Name] ORDER BY [OrderCount] DESC"
        );
    }

    #[test]
    fn golden_postgres() {
        let sql = golden_state().to_sql(DatabaseType::Postgres).expect("sql");
        assert_eq!(
            sql,
            "SELECT \"t1\".\"CustomerId\", \"t1\".\"Name\", COUNT(*) AS \"OrderCount\" FROM \"dbo\".\"Customers\" AS \"t1\" LEFT JOIN \"dbo\".\"Orders\" AS \"t2\" ON \"t2\".\"CustomerId\" = \"t1\".\"Id\" WHERE \"t1\".\"Name\" LIKE '%ann%' AND \"t2\".\"Total\" >= 10 GROUP BY \"t1\".\"CustomerId\", \"t1\".\"Name\" ORDER BY \"OrderCount\" DESC LIMIT 50"
        );
    }

    #[test]
    fn golden_mysql() {
        let sql = golden_state().to_sql(DatabaseType::MySql).expect("sql");
        assert_eq!(
            sql,
            "SELECT `t1`.`CustomerId`, `t1`.`Name`, COUNT(*) AS `OrderCount` FROM `dbo`.`Customers` AS `t1` LEFT JOIN `dbo`.`Orders` AS `t2` ON `t2`.`CustomerId` = `t1`.`Id` WHERE `t1`.`Name` LIKE '%ann%' AND `t2`.`Total` >= 10 GROUP BY `t1`.`CustomerId`, `t1`.`Name` ORDER BY `OrderCount` DESC LIMIT 50"
        );
    }

    #[test]
    fn golden_sqlite() {
        let sql = golden_state().to_sql(DatabaseType::Sqlite).expect("sql");
        assert_eq!(
            sql,
            "SELECT \"t1\".\"CustomerId\", \"t1\".\"Name\", COUNT(*) AS \"OrderCount\" FROM \"dbo\".\"Customers\" AS \"t1\" LEFT JOIN \"dbo\".\"Orders\" AS \"t2\" ON \"t2\".\"CustomerId\" = \"t1\".\"Id\" WHERE \"t1\".\"Name\" LIKE '%ann%' AND \"t2\".\"Total\" >= 10 GROUP BY \"t1\".\"CustomerId\", \"t1\".\"Name\" ORDER BY \"OrderCount\" DESC LIMIT 50"
        );
    }

    #[test]
    fn golden_mysql_full_join_falls_back() {
        let mut state = golden_state();
        state.set_join_kind(0, JoinKind::Full);
        let sql = state.to_sql(DatabaseType::MySql).expect("sql");
        assert!(sql.contains("LEFT JOIN"), "{sql}");
        assert!(
            sql.contains("/* FULL JOIN is not supported on MySQL */"),
            "{sql}"
        );
        assert!(!sql.contains("FULL JOIN `"), "{sql}");
    }
}
