//! The tables and columns a piece of SQL uses, matched to a catalog.
//!
//! SQL that parses gives certain answers. A name that fits several tables,
//! or a body that parses only in parts, gives possible ones. Names built
//! while the SQL runs are invisible here, and callers say so.

use std::collections::{BTreeSet, HashMap};
use std::ops::ControlFlow;

use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlparser::ast::{
    AssignmentTarget, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Insert,
    JoinConstraint, JoinOperator, MergeAction, MergeUpdateKind, ObjectName, Query, Select,
    SelectItem, SelectItemQualifiedWildcardKind, Statement, TableFactor, TableObject, Value,
    ValueWithSpan, Visit, Visitor,
};
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, GenericDialect,
    MsSqlDialect, MySqlDialect, OracleDialect, PostgreSqlDialect, RedshiftSqlDialect,
    SQLiteDialect, SnowflakeDialect,
};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

use super::catalog::{Catalog, Names, ObjectId};

/// SQL longer than this is matched by name only.
const MAX_SQL: usize = 1024 * 1024;
/// Places a body that does not parse whole is tried at.
const MAX_ATTEMPTS: usize = 2_000;
/// Bodies inside bodies (`$$ … $$` in `$$ … $$`).
const MAX_DEPTH: usize = 3;
/// A long chain of `AND`s nests as deep as it is long.
const STACK: usize = 64 * 1024 * 1024;

/// Whether a use names its column or takes every column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Via {
    Name,
    /// `SELECT *`, or an `INSERT` without a column list.
    Star,
}

/// One table use, or one column use, as positions in [`Catalog::tables`]
/// and its columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Use {
    pub table: usize,
    pub column: Option<usize>,
    pub via: Via,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct References {
    pub certain: BTreeSet<Use>,
    /// Uses that fit more than one table.
    pub possible: BTreeSet<Use>,
    /// Every statement was understood.
    pub whole: bool,
}

struct ShapeTable {
    id: ObjectId,
    columns: HashMap<String, usize>,
}

/// Names of a catalog, folded for lookup.
pub struct Shape {
    names: Names,
    tables: Vec<ShapeTable>,
    by_name: HashMap<String, Vec<usize>>,
}

impl Shape {
    pub fn new(catalog: &Catalog, database: &str) -> Self {
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let tables = catalog
            .tables
            .iter()
            .enumerate()
            .map(|(at, table)| {
                by_name
                    .entry(table.id.name.to_lowercase())
                    .or_default()
                    .push(at);
                ShapeTable {
                    id: ObjectId::new(table.id.schema.to_lowercase(), table.id.name.to_lowercase()),
                    columns: table
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(at, c)| (c.name.to_lowercase(), at))
                        .collect(),
                }
            })
            .collect();
        Self {
            names: Names {
                engine: catalog.engine,
                database: database.to_string(),
            },
            tables,
            by_name,
        }
    }

    /// Tables `[database.][schema.]name` can mean.
    fn resolve(&self, parts: &[String]) -> Vec<usize> {
        let Some((name, before)) = parts.split_last() else {
            return Vec::new();
        };
        let named = self
            .by_name
            .get(&name.to_lowercase())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let Some((schema, before)) = before.split_last() else {
            return named.to_vec();
        };
        if let Some(database) = before.last()
            && !database.is_empty()
            && !self.names.database.is_empty()
            && !database.eq_ignore_ascii_case(&self.names.database)
        {
            return Vec::new();
        }
        // `db..table` leaves the schema to the server.
        if schema.is_empty() {
            return named.to_vec();
        }
        let schema = self.names.id(schema, "").schema.to_lowercase();
        named
            .iter()
            .copied()
            .filter(|at| self.tables[*at].id.schema == schema)
            .collect()
    }
}

fn dialect(engine: DatabaseType) -> Box<dyn Dialect> {
    match engine.connection_kind() {
        ConnectionKind::Tds => Box::new(MsSqlDialect {}),
        ConnectionKind::PostgresWire => Box::new(PostgreSqlDialect {}),
        ConnectionKind::RedshiftWire => Box::new(RedshiftSqlDialect {}),
        ConnectionKind::MySqlWire => Box::new(MySqlDialect {}),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => Box::new(SQLiteDialect {}),
        ConnectionKind::DuckDbFile => Box::new(DuckDbDialect),
        ConnectionKind::ClickHouseHttp => Box::new(ClickHouseDialect {}),
        ConnectionKind::OracleNet => Box::new(OracleDialect),
        ConnectionKind::SnowflakeHttp => Box::new(SnowflakeDialect),
        ConnectionKind::BigQueryHttp => Box::new(BigQueryDialect),
        ConnectionKind::DatabricksHttp => Box::new(DatabricksDialect),
        _ => Box::new(GenericDialect {}),
    }
}

/// What each text uses, in the order given. Runs on a thread of its own with
/// a deep stack; when that cannot start, nothing counts as understood.
pub fn find(shape: &Shape, texts: &[&str]) -> Vec<References> {
    let engine = shape.names.engine;
    let nothing = || vec![References::default(); texts.len()];
    // KQL and DAX are not SQL; their names are matched as text.
    if engine.is_kql() || engine.is_dax() {
        return nothing();
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, || {
                let dialect = dialect(engine);
                texts
                    .iter()
                    .map(|sql| one(shape, dialect.as_ref(), sql, 0))
                    .collect::<Vec<_>>()
            })
            .ok()
            .and_then(|worker| worker.join().ok())
            .unwrap_or_else(nothing)
    })
}

fn one(shape: &Shape, dialect: &dyn Dialect, sql: &str, depth: usize) -> References {
    let mut found = References {
        whole: true,
        ..References::default()
    };
    if sql.len() > MAX_SQL || depth > MAX_DEPTH {
        found.whole = false;
        return found;
    }
    let mut bodies: Vec<String> = Vec::new();
    match Parser::parse_sql(dialect, sql) {
        Ok(statements) => {
            for statement in &statements {
                collect(shape, statement, &mut found, &mut bodies);
            }
        }
        Err(_) => {
            found.whole = false;
            pieces(shape, dialect, sql, &mut found, &mut bodies);
        }
    }
    for body in bodies {
        let inner = one(shape, dialect, &body, depth + 1);
        found.certain.extend(inner.certain);
        found.possible.extend(inner.possible);
        found.whole &= inner.whole;
    }
    found
}

/// A body the parser cannot read whole still holds statements it can.
fn pieces(
    shape: &Shape,
    dialect: &dyn Dialect,
    sql: &str,
    found: &mut References,
    bodies: &mut Vec<String>,
) {
    let Ok(mut parser) = Parser::new(dialect).try_with_sql(sql) else {
        return;
    };
    let mut attempts = 0;
    loop {
        match parser.peek_token().token {
            Token::EOF => return,
            Token::Word(word)
                if word.quote_style.is_none()
                    && attempts < MAX_ATTEMPTS
                    && [
                        "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE",
                    ]
                    .iter()
                    .any(|w| word.value.eq_ignore_ascii_case(w)) =>
            {
                attempts += 1;
                if let Ok(Some(statement)) = parser.maybe_parse(|p| p.parse_statement()) {
                    collect(shape, &statement, found, bodies);
                    continue;
                }
            }
            Token::DollarQuotedString(text) => bodies.push(text.value),
            _ => {}
        }
        parser.next_token();
    }
}

fn collect(shape: &Shape, statement: &Statement, found: &mut References, bodies: &mut Vec<String>) {
    let mut collector = Collector::default();
    let _ = statement.visit(&mut collector);
    collector.settle(shape, found);
    bodies.append(&mut collector.bodies);
}

/// One statement, query or select: the names its own `FROM` brings in and
/// the columns it mentions.
#[derive(Default)]
struct Frame {
    parent: Option<usize>,
    /// A select's names also serve the query around it (`ORDER BY`).
    select: bool,
    /// Names of its `WITH` list and where each body is.
    ctes: Vec<(String, usize)>,
    recursive: bool,
    /// This query is a `WITH` body: its place in the parent's list.
    body_of: Option<usize>,
    /// Name a column can be qualified with, and the table's own parts.
    tables: Vec<(String, Vec<String>)>,
    columns: Vec<Vec<String>>,
    /// `USING` columns belong to every table that has them.
    shared: Vec<String>,
    stars: Vec<Option<String>>,
}

#[derive(Default)]
struct Collector {
    frames: Vec<Frame>,
    open: Vec<usize>,
    bodies: Vec<String>,
}

fn parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|part| part.as_ident().map(|i| i.value.clone()))
        .collect()
}

fn idents(names: &[Ident]) -> Vec<String> {
    names.iter().map(|i| i.value.clone()).collect()
}

impl Collector {
    fn enter(&mut self, select: bool) {
        self.frames.push(Frame {
            parent: self.open.last().copied(),
            select,
            ..Frame::default()
        });
        self.open.push(self.frames.len() - 1);
    }

    fn leave(&mut self) {
        self.open.pop();
    }

    fn frame(&mut self) -> Option<&mut Frame> {
        let at = *self.open.last()?;
        self.frames.get_mut(at)
    }

    fn column(&mut self, parts: Vec<String>) {
        if let Some(frame) = self.frame() {
            frame.columns.push(parts);
        }
    }

    /// The written table of an `INSERT`, and the columns it names.
    fn insert(&mut self, insert: &Insert) {
        let TableObject::TableName(name) = &insert.table else {
            return;
        };
        let Some(target) = parts(name).and_then(|p| p.last().cloned()) else {
            return;
        };
        if insert.columns.is_empty() && insert.assignments.is_empty() {
            if let Some(frame) = self.frame() {
                frame.stars.push(Some(target));
            }
            return;
        }
        for column in &insert.columns {
            if let Some(column) = parts(column).and_then(|p| p.last().cloned()) {
                self.column(vec![target.clone(), column]);
            }
        }
        for assignment in &insert.assignments {
            self.assigned(&assignment.target);
        }
    }

    fn assigned(&mut self, target: &AssignmentTarget) {
        let names = match target {
            AssignmentTarget::ColumnName(name) => std::slice::from_ref(name),
            AssignmentTarget::Tuple(names) => names.as_slice(),
        };
        for name in names {
            if let Some(parts) = parts(name) {
                self.column(parts);
            }
        }
    }

    fn hidden_by_cte(&self, frame: usize, name: &str) -> bool {
        let name = name.to_lowercase();
        let mut at = frame;
        // How much of a query's list is visible: a body sees the names
        // before it, and its own when recursive.
        let mut seen = usize::MAX;
        loop {
            let here = &self.frames[at];
            if here.ctes.iter().take(seen).any(|(cte, _)| *cte == name) {
                return true;
            }
            let Some(parent) = here.parent else {
                return false;
            };
            seen = match here.body_of {
                Some(place) => place + usize::from(self.frames[parent].recursive),
                None => usize::MAX,
            };
            at = parent;
        }
    }

    /// Match everything collected against the catalog, once all names of
    /// every level are known.
    fn settle(&self, shape: &Shape, found: &mut References) {
        // Per frame: qualifier and the catalog tables it can mean.
        let scopes: Vec<Vec<(String, Vec<usize>)>> = self
            .frames
            .iter()
            .enumerate()
            .map(|(at, frame)| {
                frame
                    .tables
                    .iter()
                    .filter(|(_, parts)| !(parts.len() == 1 && self.hidden_by_cte(at, &parts[0])))
                    .map(|(alias, parts)| (alias.to_lowercase(), shape.resolve(parts)))
                    .filter(|(_, tables)| !tables.is_empty())
                    .collect()
            })
            .collect();
        let mut add = |tables: &BTreeSet<usize>, column: Option<&str>, via: Via| {
            let into = if tables.len() == 1 {
                &mut found.certain
            } else {
                &mut found.possible
            };
            for table in tables {
                let column = match column {
                    None => None,
                    Some(name) => match shape.tables[*table].columns.get(name) {
                        Some(at) => Some(*at),
                        None => continue,
                    },
                };
                into.insert(Use {
                    table: *table,
                    column,
                    via,
                });
            }
        };
        for scope in &scopes {
            for (_, tables) in scope {
                add(&tables.iter().copied().collect(), None, Via::Name);
            }
        }
        // The scopes a name is looked up in, from the inside out.
        let levels = |frame: usize| {
            let mut out: Vec<Vec<usize>> = Vec::new();
            let mut at = Some(frame);
            while let Some(here) = at {
                let mut level = vec![here];
                if !self.frames[here].select {
                    level.extend((0..self.frames.len()).filter(|f| {
                        self.frames[*f].select && self.frames[*f].parent == Some(here)
                    }));
                }
                out.push(level);
                at = self.frames[here].parent;
            }
            out
        };
        let qualified = |frame: usize, alias: &str| -> BTreeSet<usize> {
            let alias = alias.to_lowercase();
            levels(frame)
                .into_iter()
                .map(|level| {
                    level
                        .iter()
                        .flat_map(|f| &scopes[*f])
                        .filter(|(name, _)| *name == alias)
                        .flat_map(|(_, tables)| tables.iter().copied())
                        .collect::<BTreeSet<_>>()
                })
                .find(|tables| !tables.is_empty())
                .unwrap_or_default()
        };
        for (at, frame) in self.frames.iter().enumerate() {
            let mut stars = frame.stars.clone();
            for parts in &frame.columns {
                let Some((name, before)) = parts.split_last() else {
                    continue;
                };
                let name = name.to_lowercase();
                if let Some(alias) = before.last() {
                    let tables = qualified(at, alias);
                    if !tables.is_empty() {
                        add(&tables, Some(&name), Via::Name);
                    } else if parts.len() > 2 {
                        // `alias.column.field`
                        let tables = qualified(at, &parts[0]);
                        add(&tables, Some(&parts[1].to_lowercase()), Via::Name);
                    }
                    continue;
                }
                let having = levels(at)
                    .into_iter()
                    .map(|level| {
                        level
                            .iter()
                            .flat_map(|f| &scopes[*f])
                            .flat_map(|(_, tables)| tables.iter().copied())
                            .filter(|t| shape.tables[*t].columns.contains_key(&name))
                            .collect::<BTreeSet<_>>()
                    })
                    .find(|tables| !tables.is_empty())
                    .unwrap_or_default();
                if having.is_empty() {
                    // PostgreSQL reads a table's own name as its whole row.
                    stars.push(Some(name));
                } else {
                    add(&having, Some(&name), Via::Name);
                }
            }
            for name in &frame.shared {
                let name = name.to_lowercase();
                for (_, tables) in &scopes[at] {
                    add(&tables.iter().copied().collect(), Some(&name), Via::Name);
                }
            }
            for star in &stars {
                let sets: Vec<BTreeSet<usize>> = match star {
                    Some(alias) => vec![qualified(at, alias)],
                    None => scopes[at]
                        .iter()
                        .map(|(_, tables)| tables.iter().copied().collect())
                        .collect(),
                };
                for tables in sets {
                    let names: BTreeSet<&String> = tables
                        .iter()
                        .flat_map(|t| shape.tables[*t].columns.keys())
                        .collect();
                    for name in names {
                        add(&tables, Some(name), Via::Star);
                    }
                }
            }
        }
    }
}

fn constraint(join: &JoinOperator) -> Option<&JoinConstraint> {
    match join {
        JoinOperator::Join(c)
        | JoinOperator::Inner(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::CrossJoin(c)
        | JoinOperator::Semi(c)
        | JoinOperator::LeftSemi(c)
        | JoinOperator::RightSemi(c)
        | JoinOperator::Anti(c)
        | JoinOperator::LeftAnti(c)
        | JoinOperator::RightAnti(c)
        | JoinOperator::StraightJoin(c)
        | JoinOperator::AsOf { constraint: c, .. } => Some(c),
        _ => None,
    }
}

impl Visitor for Collector {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        self.enter(false);
        match statement {
            Statement::Insert(insert) => self.insert(insert),
            Statement::Update(update) => {
                for assignment in &update.assignments {
                    self.assigned(&assignment.target);
                }
            }
            Statement::Merge(merge) => {
                let target = match &merge.table {
                    TableFactor::Table { name, alias, .. } => alias
                        .as_ref()
                        .map(|a| a.name.value.clone())
                        .or_else(|| parts(name).and_then(|p| p.last().cloned())),
                    _ => None,
                };
                for clause in &merge.clauses {
                    match &clause.action {
                        MergeAction::Insert(insert) => {
                            for column in &insert.columns {
                                let column = parts(column).and_then(|p| p.last().cloned());
                                if let (Some(target), Some(column)) = (&target, column) {
                                    self.column(vec![target.clone(), column]);
                                }
                            }
                        }
                        MergeAction::Update(update) => {
                            if let MergeUpdateKind::Set(assignments) = &update.kind {
                                for assignment in assignments {
                                    self.assigned(&assignment.target);
                                }
                            }
                        }
                        MergeAction::Delete { .. } | MergeAction::DoNothing { .. } => {}
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_statement(&mut self, _: &Statement) -> ControlFlow<()> {
        self.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let here = std::ptr::from_ref(query) as usize;
        let body_of = self
            .frame()
            .and_then(|parent| parent.ctes.iter().position(|(_, body)| *body == here));
        self.enter(false);
        if let Some(frame) = self.frame() {
            frame.body_of = body_of;
            if let Some(with) = &query.with {
                frame.recursive = with.recursive;
                frame.ctes = with
                    .cte_tables
                    .iter()
                    .map(|cte| {
                        let body = std::ptr::from_ref(cte.query.as_ref()) as usize;
                        (cte.alias.name.value.to_lowercase(), body)
                    })
                    .collect();
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        self.enter(true);
        let Some(frame) = self.frame() else {
            return ControlFlow::Continue(());
        };
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(_) => frame.stars.push(None),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    _,
                ) => {
                    if let Some(alias) = parts(name).and_then(|p| p.last().cloned()) {
                        frame.stars.push(Some(alias));
                    }
                }
                _ => {}
            }
        }
        for join in select.from.iter().flat_map(|from| &from.joins) {
            if let Some(JoinConstraint::Using(names) | JoinConstraint::UsingAlias(names, _)) =
                constraint(&join.join_operator)
            {
                frame.shared.extend(
                    names
                        .iter()
                        .filter_map(|n| parts(n).and_then(|p| p.last().cloned())),
                );
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &Select) -> ControlFlow<()> {
        self.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Table {
            name,
            alias: Some(alias),
            args: None,
            ..
        } = factor
            && let Some(parts) = parts(name)
            && let Some(frame) = self.frame()
        {
            frame.tables.push((alias.name.value.clone(), parts));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<()> {
        if let Some(parts) = parts(name)
            && let Some(last) = parts.last().cloned()
            && let Some(frame) = self.frame()
        {
            frame.tables.push((last, parts));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(name) => self.column(vec![name.value.clone()]),
            Expr::CompoundIdentifier(names) => self.column(idents(names)),
            // `to_jsonb(o.*)` takes every column.
            Expr::Function(function) => {
                if let FunctionArguments::List(list) = &function.args {
                    for arg in &list.args {
                        let (FunctionArg::Named { arg, .. }
                        | FunctionArg::ExprNamed { arg, .. }
                        | FunctionArg::Unnamed(arg)) = arg;
                        if let FunctionArgExpr::QualifiedWildcard(name) = arg
                            && let Some(alias) = parts(name).and_then(|p| p.last().cloned())
                            && let Some(frame) = self.frame()
                        {
                            frame.stars.push(Some(alias));
                        }
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_value(&mut self, value: &ValueWithSpan) -> ControlFlow<()> {
        if let Value::DollarQuotedString(text) = &value.value {
            self.bodies.push(text.value.clone());
        }
        ControlFlow::Continue(())
    }
}

/// Whether `text` has `name` as a whole word, without case.
pub fn mentions(text: &str, name: &str) -> bool {
    let name = name.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    let text = text.to_lowercase();
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(&name).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(part)
            && !text[at + name.len()..].chars().next().is_some_and(part)
    })
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::shop;
    use super::*;

    /// `table` or `table.column`, `*` marking a star and `?` a doubt.
    fn uses(engine: DatabaseType, sql: &str) -> (Vec<String>, bool) {
        let mut catalog = shop();
        catalog.engine = engine;
        let shape = Shape::new(&catalog, "db");
        let found = find(&shape, &[sql]).remove(0);
        let name = |u: &Use, mark: &str| {
            let table = &catalog.tables[u.table];
            let star = if u.via == Via::Star { "*" } else { "" };
            match u.column {
                None => format!("{}{mark}", table.id.name),
                Some(c) => format!("{}.{}{star}{mark}", table.id.name, table.columns[c].name),
            }
        };
        let mut out: Vec<String> = found.certain.iter().map(|u| name(u, "")).collect();
        out.extend(found.possible.iter().map(|u| name(u, "?")));
        out.sort();
        (out, found.whole)
    }

    fn pg(sql: &str) -> Vec<String> {
        uses(DatabaseType::Postgres, sql).0
    }

    #[test]
    fn aliases_joins_and_unqualified_columns() {
        assert_eq!(
            pg(
                "SELECT c.name, total FROM public.orders o JOIN customers c ON c.id = o.customer_id"
            ),
            [
                "customers",
                "customers.id",
                "customers.name",
                "orders",
                "orders.customer_id",
                "orders.total"
            ]
        );
        assert_eq!(
            pg("SELECT id FROM orders, customers"),
            ["customers", "customers.id?", "orders", "orders.id?"]
        );
    }

    #[test]
    fn subqueries_see_the_query_around_them() {
        assert_eq!(
            pg(
                "SELECT 1 FROM customers c WHERE EXISTS (SELECT 1 FROM orders WHERE customer_id = c.id)"
            ),
            ["customers", "customers.id", "orders", "orders.customer_id"]
        );
        assert_eq!(
            pg("SELECT name FROM customers ORDER BY name"),
            ["customers", "customers.name"]
        );
    }

    #[test]
    fn a_cte_hides_a_table_of_the_same_name() {
        assert_eq!(
            pg("WITH orders AS (SELECT name FROM customers) SELECT name FROM orders"),
            ["customers", "customers.name"]
        );
        // Not recursive, so the body reads the real table.
        assert_eq!(
            pg("WITH orders AS (SELECT total FROM orders) SELECT total FROM orders"),
            ["orders", "orders.total"]
        );
    }

    #[test]
    fn stars_and_writes_reach_columns() {
        assert_eq!(
            pg("SELECT * FROM customers"),
            ["customers", "customers.id*", "customers.name*"]
        );
        assert_eq!(pg("SELECT count(*) FROM customers"), ["customers"]);
        assert_eq!(
            pg("INSERT INTO customers (name) VALUES ('orders')"),
            ["customers", "customers.name"]
        );
        assert_eq!(
            pg("INSERT INTO customers VALUES (1, 'x')"),
            ["customers", "customers.id*", "customers.name*"]
        );
        assert_eq!(
            pg("UPDATE orders SET total = 0 WHERE id = 1"),
            ["orders", "orders.id", "orders.total"]
        );
    }

    #[test]
    fn a_whole_row_takes_every_column() {
        let every = ["customers", "customers.id*", "customers.name*"];
        assert_eq!(pg("SELECT row_to_json(c) FROM customers c"), every);
        assert_eq!(pg("SELECT to_jsonb(c.*) FROM customers c"), every);
    }

    #[test]
    fn a_merge_that_does_nothing_is_read() {
        let (found, whole) = uses(
            DatabaseType::Postgres,
            "MERGE INTO orders o USING customers c ON o.customer_id = c.id \
             WHEN MATCHED THEN DO NOTHING \
             WHEN NOT MATCHED THEN INSERT (total) VALUES (0)",
        );
        assert!(whole);
        assert!(found.contains(&"orders.total".to_string()), "{found:?}");
    }

    #[test]
    fn a_function_body_is_read_even_when_parts_do_not_parse() {
        let (found, whole) = uses(
            DatabaseType::Postgres,
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ DECLARE n int; BEGIN \
             FOR n IN SELECT id FROM customers LOOP UPDATE orders SET total = 0 WHERE customer_id = n; \
             END LOOP; END $$",
        );
        assert!(!whole);
        assert!(found.contains(&"orders.total".to_string()), "{found:?}");
        assert!(found.contains(&"customers.id".to_string()), "{found:?}");
    }

    #[test]
    fn a_name_in_a_string_or_another_database_is_no_use() {
        assert!(pg("SELECT 'SELECT total FROM orders'").is_empty());
        let (found, _) = uses(
            DatabaseType::SqlServer,
            "SELECT id FROM other.public.orders",
        );
        assert!(found.is_empty(), "{found:?}");
        let (found, _) = uses(
            DatabaseType::SqlServer,
            "SELECT id FROM [DB].[public].[orders]",
        );
        assert_eq!(found, ["orders", "orders.id"]);
    }

    #[test]
    fn hostile_text_neither_panics_nor_claims_to_be_understood() {
        let deep = format!("SELECT {}1{}", "(".repeat(5_000), ")".repeat(5_000));
        let chain = format!(
            "SELECT 1 FROM orders WHERE {}",
            vec!["id = 1"; 5_000].join(" OR ")
        );
        for sql in ["", "SELECT '", "$$", "SELECT FROM WHERE", deep.as_str()] {
            let _ = uses(DatabaseType::Postgres, sql);
        }
        assert!(!uses(DatabaseType::Postgres, &deep).1);
        assert_eq!(pg(&chain), ["orders", "orders.id"]);
    }

    #[test]
    fn mentions_wants_a_whole_word() {
        assert!(mentions("drop ORDERS;", "orders"));
        assert!(mentions("[orders]", "orders"));
        assert!(!mentions("orders_old myorders", "orders"));
        assert!(mentions("sélect größe", "Größe"));
        assert!(!mentions("größer", "größe"));
        assert!(!mentions("x", ""));
    }
}
