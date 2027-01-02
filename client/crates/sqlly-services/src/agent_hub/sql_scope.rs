//! Follows a query to the tables and columns it reads.
//!
//! This is a list of what is allowed, not of what is forbidden: a construct,
//! function or name that is not understood here refuses the query. The caller
//! sends the text returned in [`Checked::sql`], never the original.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    DataType, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, InTarget,
    JoinConstraint, JoinOperator, LimitClause, ObjectName, OrderBy, OrderByKind, Query, Select,
    SelectFlavor, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableAlias,
    TableFactor, TableWithJoins, Visit, Visitor, WildcardAdditionalOptions, visit_relations,
};
use sqlparser::dialect::{ClickHouseDialect, Dialect, MsSqlDialect, OracleDialect};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Location, Token, Tokenizer};

use sqlly_lang::sqlmodel::DatabaseType;

use super::functions::{is_count, is_known_function, is_known_table_function};
use super::key::AgentScope;
use super::sql_text::{dialect_for, offset, refuse, without_comments};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CatalogObject {
    pub schema: String,
    pub name: String,
    pub is_view: bool,
    pub columns: Vec<String>,
    /// The partitioned table this one is a part of, whose rules it follows.
    pub parent: Option<(String, String)>,
}

/// What exists in one database.
#[derive(Debug, Clone, Default)]
pub(super) struct Catalog {
    pub database: String,
    pub objects: Vec<CatalogObject>,
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

const SYSTEM_SCHEMAS: &[&str] = &[
    "information_schema",
    "pg_catalog",
    "pg_toast",
    "sys",
    "system",
    "mysql",
    "performance_schema",
];

impl Catalog {
    pub fn find(&self, schema: Option<&str>, name: &str) -> Vec<&CatalogObject> {
        self.objects
            .iter()
            .filter(|object| {
                same(&object.name, name) && schema.is_none_or(|s| same(&object.schema, s))
            })
            .collect()
    }

    /// The object and the partitioned tables above it.
    fn lineage<'a>(&'a self, object: &'a CatalogObject) -> Vec<(&'a str, &'a str)> {
        let mut out = vec![(object.schema.as_str(), object.name.as_str())];
        let mut at = object;
        while let Some((schema, name)) = &at.parent {
            if out.iter().any(|(s, n)| same(s, schema) && same(n, name)) {
                break;
            }
            out.push((schema, name));
            match self.find(Some(schema), name).first() {
                Some(parent) => at = parent,
                None => break,
            }
        }
        out
    }

    pub fn allows(&self, scope: &AgentScope, object: &CatalogObject) -> bool {
        !SYSTEM_SCHEMAS.iter().any(|s| same(s, &object.schema))
            && self
                .lineage(object)
                .iter()
                .all(|(schema, name)| scope.allows_table(schema, name))
    }

    pub fn shows(&self, scope: &AgentScope, object: &CatalogObject, column: &str) -> bool {
        self.lineage(object)
            .iter()
            .all(|(schema, name)| scope.allows_column(schema, name, column))
    }

    /// Whether a column rule speaks about the object, even if it hides none of
    /// the columns known now.
    pub fn is_guarded(&self, scope: &AgentScope, object: &CatalogObject) -> bool {
        self.lineage(object)
            .iter()
            .any(|(schema, name)| scope.has_column_rule(schema, name))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Checked {
    /// The statement to send: no comments, and no `*` over a guarded table.
    pub sql: String,
    /// Views it reads, whose definitions have to be checked too.
    pub views: Vec<(String, String)>,
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Object(&'a CatalogObject),
    /// A subquery, CTE or function: what it returns has been checked itself.
    Derived,
}

/// A name as it was written, and whether it was quoted. Servers fold names
/// differently, so two spellings of one name may be two names.
type Spelled = (String, bool);

fn spelled(name: &Ident) -> Spelled {
    (name.value.clone(), name.quote_style.is_some())
}

struct Reader<'a> {
    catalog: &'a Catalog,
    scope: &'a AgentScope,
    /// ClickHouse reads `x IN (t)` as the table `t`.
    in_names_table: bool,
    /// SQL Server has no RECURSIVE: a WITH query may always read itself.
    always_recursive: bool,
    /// Every WITH query of the statement, wherever it can be used.
    ctes: HashSet<String>,
    /// The WITH queries that can be used where the visitor is now.
    visible: Vec<Vec<Spelled>>,
    /// The same for the text of a WITH query, which sees only those before it.
    visible_in: HashMap<*const Query, Vec<Spelled>>,
    /// The table names that turned out to mean a WITH query.
    cte_uses: HashSet<*const ObjectName>,
    /// Every name a source goes by, anywhere in the statement.
    names: HashMap<String, Vec<Source<'a>>>,
    objects: Vec<&'a CatalogObject>,
    seen_relations: HashSet<*const ObjectName>,
    /// Names the query gives to its own columns.
    aliases: HashSet<String>,
}

type Step = ControlFlow<String>;

fn stop(why: impl std::fmt::Display) -> Step {
    ControlFlow::Break(format!("refused: {why}"))
}

fn plain(name: &ObjectName) -> Option<Vec<&Ident>> {
    name.0.iter().map(|part| part.as_ident()).collect()
}

/// Why a function or the shape of its arguments is not allowed.
fn function_problem(name: &ObjectName, table: bool) -> Option<String> {
    let parts = plain(name).unwrap_or_default();
    let known = match parts.as_slice() {
        [one] => {
            let one = one.value.to_lowercase();
            is_known_function(&one) || is_count(&one) || (table && is_known_table_function(&one))
        }
        _ => false,
    };
    (!known).then(|| format!("the function {name} is not available to this key"))
}

fn argument_problem(args: &[FunctionArg], counts: bool) -> Option<&'static str> {
    args.iter().find_map(|arg| {
        let value = match arg {
            FunctionArg::Named { arg, .. }
            | FunctionArg::ExprNamed { arg, .. }
            | FunctionArg::Unnamed(arg) => arg,
        };
        match value {
            FunctionArgExpr::Expr(_) => None,
            FunctionArgExpr::Wildcard if counts => None,
            _ => Some("`*` can only be used in count(*) here; name the columns"),
        }
    })
}

/// `regclass` and its like turn a number into the name of any object.
fn names_objects(data_type: &DataType) -> bool {
    data_type
        .to_string()
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with("reg"))
}

/// The same types before a string, `regrole '10'`, which the parser takes for
/// a column with an alias.
fn is_naming_type(name: &Ident) -> bool {
    matches!(
        name.value.to_lowercase().as_str(),
        "regclass"
            | "regcollation"
            | "regconfig"
            | "regdictionary"
            | "regnamespace"
            | "regoper"
            | "regoperator"
            | "regproc"
            | "regprocedure"
            | "regrole"
            | "regtype"
    )
}

fn is_name(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_name(inner),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        _ => false,
    }
}

impl<'a> Reader<'a> {
    fn new(
        dialect: &dyn Dialect,
        catalog: &'a Catalog,
        scope: &'a AgentScope,
        ctes: HashSet<String>,
    ) -> Self {
        Self {
            catalog,
            scope,
            in_names_table: dialect.is::<ClickHouseDialect>(),
            always_recursive: dialect.is::<MsSqlDialect>(),
            ctes,
            visible: Vec::new(),
            visible_in: HashMap::new(),
            cte_uses: HashSet::new(),
            names: HashMap::new(),
            objects: Vec::new(),
            seen_relations: HashSet::new(),
            aliases: HashSet::new(),
        }
    }

    /// Work out what the query and each of its WITH queries can use. Without
    /// RECURSIVE, a WITH query that names itself reads the real table.
    fn enter(&mut self, query: &Query) {
        let mut visible = self
            .visible_in
            .remove(&std::ptr::from_ref(query))
            .or_else(|| self.visible.last().cloned())
            .unwrap_or_default();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let name = spelled(&cte.alias.name);
                let mut inside = visible.clone();
                if (with.recursive || self.always_recursive)
                    && matches!(*cte.query.body, SetExpr::SetOperation { .. })
                {
                    inside.push(name.clone());
                }
                self.visible_in
                    .insert(std::ptr::from_ref::<Query>(&cte.query), inside);
                visible.push(name);
            }
        }
        self.visible.push(visible);
    }

    fn add_name(&mut self, name: &str, source: Source<'a>) {
        self.names
            .entry(name.to_lowercase())
            .or_default()
            .push(source);
    }

    fn guards(&self, object: &CatalogObject) -> bool {
        self.catalog.is_guarded(self.scope, object)
    }

    fn resolve(&self, name: &ObjectName) -> Result<Vec<&'a CatalogObject>, String> {
        let Some(parts) = plain(name) else {
            return Err(format!("{name} is not a table name"));
        };
        let (schema, table) = match parts.as_slice() {
            [table] => (None, table),
            [schema, table] => (Some(schema.value.as_str()), table),
            [database, schema, table] if same(&database.value, &self.catalog.database) => {
                (Some(schema.value.as_str()), table)
            }
            _ => return Err(format!("{name} is outside the current database")),
        };
        // Which schema an unqualified name means depends on the session, so
        // every table with that name has to be allowed.
        let found = self.catalog.find(schema, &table.value);
        // One message for missing and hidden, so names cannot be probed.
        if found.is_empty() || found.iter().any(|o| !self.catalog.allows(self.scope, o)) {
            return Err(format!(
                "{name} does not exist or this agent key may not read it"
            ));
        }
        Ok(found)
    }

    fn table(&mut self, name: &ObjectName, alias: Option<&TableAlias>) -> Result<(), String> {
        let parts = plain(name).unwrap_or_default();
        let last = parts
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let shown = alias.map_or(last.clone(), |alias| alias.name.value.clone());
        if parts.len() == 1 && self.ctes.contains(&last.to_lowercase()) {
            if !self.catalog.find(None, &last).is_empty() {
                return Err(format!(
                    "`{last}` is also a table; give the WITH query another name"
                ));
            }
            let usable = parts.first().is_some_and(|name| {
                self.visible
                    .last()
                    .is_some_and(|visible| visible.contains(&spelled(name)))
            });
            if !usable {
                return Err(format!(
                    "`{last}` is not a WITH query that can be used here; write its name exactly as after WITH, and use WITH RECURSIVE for one that reads itself"
                ));
            }
            self.cte_uses.insert(std::ptr::from_ref(name));
            self.add_name(&shown, Source::Derived);
            return Ok(());
        }
        let found = self.resolve(name)?;
        let guarded = found.iter().any(|object| self.guards(object));
        if guarded && found.len() > 1 {
            return Err(format!("write {name} with its schema"));
        }
        if guarded && alias.is_some_and(|alias| !alias.columns.is_empty()) {
            return Err(format!("the columns of {name} cannot be renamed in FROM"));
        }
        for object in found {
            self.add_name(&shown, Source::Object(object));
            self.objects.push(object);
        }
        Ok(())
    }
}

/// First pass: which sources exist, and is every construct a known one.
impl Visitor for Reader<'_> {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> Step {
        if query.for_clause.is_some()
            || query.settings.is_some()
            || query.format_clause.is_some()
            || !query.pipe_operators.is_empty()
            || !query.locks.is_empty()
        {
            return stop("FOR, SETTINGS, FORMAT, pipes and locks are not available to this key");
        }
        for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
            for column in &cte.alias.columns {
                self.aliases.insert(column.name.value.to_lowercase());
            }
        }
        self.enter(query);
        body(&query.body)
    }

    fn post_visit_query(&mut self, _: &Query) -> Step {
        self.visible.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> Step {
        if select.into.is_some()
            || select.exclude.is_some()
            || !select.lateral_views.is_empty()
            || select.value_table_mode.is_some()
            || !select.optimizer_hints.is_empty()
            || !matches!(select.flavor, SelectFlavor::Standard)
        {
            return stop("this form of SELECT is not available to this key");
        }
        for item in &select.projection {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => {
                    self.aliases.insert(alias.value.to_lowercase());
                }
                SelectItem::ExprWithAliases { .. } => {
                    return stop("give each column one name");
                }
                SelectItem::UnnamedExpr(_)
                | SelectItem::QualifiedWildcard(..)
                | SelectItem::Wildcard(_) => {}
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> Step {
        let derived = |alias: &Option<TableAlias>| alias.clone();
        let alias = match factor {
            TableFactor::Table {
                name,
                alias,
                args: Some(args),
                ..
            } => {
                self.seen_relations.insert(std::ptr::from_ref(name));
                if let Some(problem) = function_problem(name, true) {
                    return stop(problem);
                }
                if let Some(problem) = argument_problem(&args.args, false) {
                    return stop(problem);
                }
                derived(alias)
            }
            TableFactor::Table {
                name,
                alias,
                json_path,
                ..
            } => {
                self.seen_relations.insert(std::ptr::from_ref(name));
                if json_path.is_some() {
                    return stop("a path after a table name is not available to this key");
                }
                return match self.table(name, alias.as_ref()) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(why) => stop(why),
                };
            }
            TableFactor::Function {
                name, args, alias, ..
            } => {
                self.seen_relations.insert(std::ptr::from_ref(name));
                if let Some(problem) = function_problem(name, true) {
                    return stop(problem);
                }
                if let Some(problem) = argument_problem(args, false) {
                    return stop(problem);
                }
                derived(alias)
            }
            TableFactor::Derived { alias, .. }
            | TableFactor::UNNEST { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. } => derived(alias),
            // An alias over a join renames what is inside it.
            TableFactor::NestedJoin { alias: None, .. } => return ControlFlow::Continue(()),
            _ => return stop("this kind of table expression is not available to this key"),
        };
        if let Some(alias) = alias {
            self.add_name(&alias.name.value, Source::Derived);
            // `unnest(x) AS u` names the table and its column.
            self.aliases.insert(alias.name.value.to_lowercase());
            for column in &alias.columns {
                self.aliases.insert(column.name.value.to_lowercase());
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> Step {
        if self.seen_relations.contains(&std::ptr::from_ref(relation)) {
            ControlFlow::Continue(())
        } else {
            stop(format!("the use of {relation} could not be followed"))
        }
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> Step {
        match expr {
            Expr::Function(function) => {
                if let Some(problem) = function_problem(&function.name, false) {
                    return stop(problem);
                }
                let name = function.name.to_string().to_lowercase();
                let bare = plain(&function.name)
                    .and_then(|parts| parts.last().map(|part| part.value.to_lowercase()))
                    .unwrap_or_default();
                if matches!(bare.as_str(), "db_name" | "schema_name")
                    && matches!(&function.args, FunctionArguments::List(list) if !list.args.is_empty())
                {
                    return stop(format!("{bare} can only be used without a number"));
                }
                let counts = is_count(&name);
                for args in [&function.parameters, &function.args] {
                    if let FunctionArguments::List(list) = args
                        && let Some(problem) = argument_problem(&list.args, counts)
                    {
                        return stop(problem);
                    }
                }
                ControlFlow::Continue(())
            }
            Expr::Wildcard(_) | Expr::QualifiedWildcard(..) => {
                stop("`*` cannot be used inside an expression here; name the columns")
            }
            Expr::Cast { data_type, .. }
            | Expr::Convert {
                data_type: Some(data_type),
                ..
            } if names_objects(data_type) => {
                stop(format!("the type {data_type} is not available to this key"))
            }
            Expr::Identifier(name) if is_naming_type(name) => {
                stop(format!("the type {name} is not available to this key"))
            }
            Expr::CompoundIdentifier(parts) if parts.last().is_some_and(is_naming_type) => {
                stop("this type is not available to this key")
            }
            Expr::TypedString(text) if names_objects(&text.data_type) => stop(format!(
                "the type {} is not available to this key",
                text.data_type
            )),
            Expr::In {
                target: InTarget::List(list),
                ..
            } if self.in_names_table && matches!(list.as_slice(), [one] if is_name(one)) => {
                stop("write IN (SELECT …) for a table, or = for one column")
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

fn body(set: &SetExpr) -> Step {
    match set {
        SetExpr::Select(_) | SetExpr::Query(_) | SetExpr::Values(_) => ControlFlow::Continue(()),
        SetExpr::SetOperation { left, right, .. } => {
            body(left)?;
            body(right)
        }
        _ => stop("only SELECT is available to this key"),
    }
}

/// Second pass, when a table with a column rule is read: every name in an
/// expression has to be one that is known and shown.
struct Names<'r, 'a> {
    reader: &'r Reader<'a>,
    /// A `*` to replace: where it is, and with what.
    edits: Vec<(Location, String)>,
    quotes: (char, char),
    may_edit: bool,
    oracle: bool,
    /// The tables of each SELECT around the visitor, innermost last.
    frames: Vec<Vec<&'a CatalogObject>>,
    /// The tables of each query around it, and what it calls its columns.
    queries: Vec<(Vec<&'a CatalogObject>, HashSet<Spelled>)>,
    /// Names that cannot mean a column of a table where they stand.
    not_columns: HashSet<*const Expr>,
}

/// Functions with a unit such as `day` as a bare word.
const UNIT_FUNCTIONS: &[&str] = &[
    "date_add",
    "date_diff",
    "date_sub",
    "date_trunc",
    "dateadd",
    "datediff",
    "datename",
    "datepart",
    "datetime_add",
    "datetime_diff",
    "datetime_sub",
    "datetime_trunc",
    "time_diff",
    "time_trunc",
    "timestamp_diff",
    "timestamp_trunc",
    "timestampadd",
    "timestampdiff",
];
const UNITS: &[&str] = &[
    "day",
    "dayofweek",
    "dayofyear",
    "epoch",
    "hour",
    "minute",
    "month",
    "quarter",
    "second",
    "week",
    "weekday",
    "year",
];

struct Direct<'a> {
    label: String,
    name: String,
    source: Source<'a>,
}

impl<'a> Names<'_, 'a> {
    fn quoted(&self, name: &str) -> String {
        let (open, close) = self.quotes;
        let doubled = format!("{close}{close}");
        format!("{open}{}{close}", name.replace(close, &doubled))
    }

    fn known(&self, name: &str) -> bool {
        self.reader.objects.iter().any(|o| has_column(o, name))
            || (name.is_ascii()
                && (self.reader.aliases.contains(&name.to_lowercase())
                    || is_known_function(&name.to_lowercase())))
    }

    /// Whether a bare name may reach a column that the catalog does not list,
    /// such as a hidden, generated or system column, of a table whose rules do
    /// not show it. That the query also uses the name for something of its own
    /// says nothing about what the server finds first.
    fn may_reach_unlisted(&self, name: &str) -> bool {
        for tables in self.frames.iter().rev() {
            if tables.iter().any(|table| has_column(table, name)) {
                return false;
            }
            if tables.iter().any(|table| {
                self.reader.guards(table)
                    && !self.reader.catalog.shows(self.reader.scope, table, name)
            }) {
                return true;
            }
        }
        false
    }

    /// The tables under an ORDER BY, and the column names it may use.
    fn output(
        &self,
        set: &SetExpr,
        tables: &mut Vec<&'a CatalogObject>,
        names: &mut HashSet<Spelled>,
    ) -> Result<(), String> {
        match set {
            SetExpr::Select(select) => {
                let mut sources = Vec::new();
                self.direct(&select.from, &mut sources)?;
                tables.extend(objects(&sources));
                for item in &select.projection {
                    if let SelectItem::ExprWithAlias { alias, .. } = item {
                        names.insert(spelled(alias));
                    }
                }
                Ok(())
            }
            SetExpr::Query(query) => self.output(&query.body, tables, names),
            SetExpr::SetOperation { left, right, .. } => {
                self.output(left, tables, names)?;
                // The first query names the columns.
                self.output(right, tables, &mut HashSet::new())
            }
            _ => Ok(()),
        }
    }

    fn direct(&self, from: &[TableWithJoins], out: &mut Vec<Direct<'a>>) -> Result<(), String> {
        for item in from {
            self.direct_factor(&item.relation, out)?;
            for join in &item.joins {
                self.direct_factor(&join.relation, out)?;
                let constraint = match &join.join_operator {
                    JoinOperator::Join(c)
                    | JoinOperator::Inner(c)
                    | JoinOperator::Left(c)
                    | JoinOperator::LeftOuter(c)
                    | JoinOperator::Right(c)
                    | JoinOperator::RightOuter(c)
                    | JoinOperator::FullOuter(c)
                    | JoinOperator::CrossJoin(c) => c,
                    JoinOperator::CrossApply | JoinOperator::OuterApply => &JoinConstraint::None,
                    _ => return Err("this kind of join is not available on these tables".into()),
                };
                if !matches!(constraint, JoinConstraint::On(_) | JoinConstraint::None) {
                    return Err("join these tables with ON, not USING or NATURAL".into());
                }
            }
        }
        Ok(())
    }

    fn direct_factor(&self, factor: &TableFactor, out: &mut Vec<Direct<'a>>) -> Result<(), String> {
        match factor {
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => self.direct(std::slice::from_ref(table_with_joins), out),
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let last = plain(name).and_then(|parts| parts.last().copied());
                let Some(shown) = alias.as_ref().map(|alias| &alias.name).or(last) else {
                    return Err(format!("{name} is not a table name"));
                };
                let source = if self.reader.cte_uses.contains(&std::ptr::from_ref(name)) {
                    Source::Derived
                } else {
                    match self.reader.resolve(name)?.as_slice() {
                        &[one] => Source::Object(one),
                        _ => return Err(format!("write {name} with its schema")),
                    }
                };
                out.push(Direct {
                    label: shown.to_string(),
                    name: shown.value.clone(),
                    source,
                });
                Ok(())
            }
            _ => {
                out.push(Direct {
                    label: String::new(),
                    name: String::new(),
                    source: Source::Derived,
                });
                Ok(())
            }
        }
    }

    fn shown_columns(&self, label: &str, object: &CatalogObject) -> Result<Vec<String>, String> {
        let columns: Vec<String> = object
            .columns
            .iter()
            .filter(|c| self.reader.catalog.shows(self.reader.scope, object, c))
            .map(|c| format!("{label}.{}", self.quoted(c)))
            .collect();
        if columns.is_empty() {
            return Err(format!(
                "this agent key may read no column of {}",
                object.name
            ));
        }
        Ok(columns)
    }

    fn star(
        &mut self,
        options: &WildcardAdditionalOptions,
        qualifier: Option<&Ident>,
        sources: &[Direct<'a>],
    ) -> Result<(), String> {
        let chosen: Vec<&Direct<'a>> = sources
            .iter()
            .filter(|s| qualifier.is_none_or(|q| same(&q.value, &s.name)))
            .collect();
        let guarded = |s: &&Direct<'a>| match s.source {
            Source::Object(object) => self.reader.guards(object),
            Source::Derived => false,
        };
        if !chosen.is_empty() && !chosen.iter().any(guarded) {
            return Ok(());
        }
        let bare = options.opt_ilike.is_none()
            && options.opt_exclude.is_none()
            && options.opt_except.is_none()
            && options.opt_replace.is_none()
            && options.opt_rename.is_none()
            && options.opt_alias.is_none();
        if !self.may_edit || !bare || chosen.is_empty() || (qualifier.is_some() && chosen.len() > 1)
        {
            return Err("name the columns instead of `*`".into());
        }
        let mut columns = Vec::new();
        for source in chosen {
            match source.source {
                Source::Object(object) => {
                    columns.extend(self.shown_columns(&source.label, object)?);
                }
                Source::Derived => return Err("name the columns instead of `*`".into()),
            }
        }
        let mut text = columns.join(", ");
        // `c.*` already has its first `c.` in the query.
        if qualifier.is_some() {
            let label = sources
                .iter()
                .find(|s| qualifier.is_some_and(|q| same(&q.value, &s.name)))
                .map(|s| format!("{}.", s.label))
                .unwrap_or_default();
            text = text[label.len()..].to_string();
        }
        self.edits.push((options.wildcard_token.0.span.start, text));
        Ok(())
    }

    fn select(&mut self, select: &Select) -> Result<(), String> {
        let mut sources = Vec::new();
        self.direct(&select.from, &mut sources)?;
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(options) => self.star(options, None, &sources)?,
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    options,
                ) => {
                    let parts = plain(name).unwrap_or_default();
                    let [one] = parts.as_slice() else {
                        return Err(format!("give {name} an alias, or name the columns"));
                    };
                    self.star(options, Some(one), &sources)?;
                }
                SelectItem::QualifiedWildcard(..) => {
                    return Err("name the columns instead of `*`".into());
                }
                _ => {}
            }
        }
        self.frames.push(objects(&sources).collect());
        Ok(())
    }

    fn column(
        &self,
        qualifier: Option<&Ident>,
        name: &Ident,
        not_column: bool,
    ) -> Result<(), String> {
        if let Some(qualifier) = qualifier {
            let Some(sources) = self.reader.names.get(&qualifier.value.to_lowercase()) else {
                return Err(format!("`{qualifier}` is not a table of this query"));
            };
            for source in sources {
                if let Source::Object(object) = source
                    && self.reader.guards(object)
                    && !(self
                        .reader
                        .catalog
                        .shows(self.reader.scope, object, &name.value)
                        && object.columns.iter().any(|c| same(c, &name.value)))
                {
                    return Err(hidden(&name.value));
                }
            }
            return Ok(());
        }
        // `SELECT c FROM customers c` is the whole row in some engines.
        let row = self.reader.names.get(&name.value.to_lowercase());
        let whole = row.is_some_and(|sources| {
            sources
                .iter()
                .any(|s| matches!(s, Source::Object(object) if self.reader.guards(object)))
        });
        if whole || !self.known(&name.value) {
            return Err(hidden(&name.value));
        }
        if !not_column && self.may_reach_unlisted(&name.value) {
            return Err(format!(
                "{}; if the query makes it itself, write table.{name} or repeat its expression",
                hidden(&name.value)
            ));
        }
        Ok(())
    }
}

fn objects<'s, 'a>(sources: &'s [Direct<'a>]) -> impl Iterator<Item = &'a CatalogObject> + 's {
    sources.iter().filter_map(|source| match source.source {
        Source::Object(object) => Some(object),
        Source::Derived => None,
    })
}

/// Some servers compare names without accents or width, so a name outside
/// ASCII has to be spelled as the catalog spells it.
fn has_column(object: &CatalogObject, name: &str) -> bool {
    object.columns.iter().any(|column| {
        if name.is_ascii() {
            same(column, name)
        } else {
            column == name
        }
    })
}

fn hidden(name: &str) -> String {
    format!("the column {name} does not exist or this agent key may not read it")
}

impl Visitor for Names<'_, '_> {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> Step {
        let (mut tables, mut names) = (Vec::new(), HashSet::new());
        if let Err(why) = self.output(&query.body, &mut tables, &mut names) {
            return stop(why);
        }
        if let Some(LimitClause::LimitOffset { limit_by, .. }) = &query.limit_clause
            && !limit_by.is_empty()
        {
            return stop("LIMIT BY is not available on these tables");
        }
        self.queries.push((tables, names));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> Step {
        self.queries.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> Step {
        match self.select(select) {
            Ok(()) => ControlFlow::Continue(()),
            Err(why) => stop(why),
        }
    }

    fn post_visit_select(&mut self, _: &Select) -> Step {
        self.frames.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_order_by(&mut self, order_by: &OrderBy) -> Step {
        let (tables, names) = self.queries.last().cloned().unwrap_or_default();
        if let OrderByKind::Expressions(list) = &order_by.kind {
            for item in list {
                // A name alone is the query's own column before it is a
                // table's; inside an expression it is not.
                if matches!(&item.expr, Expr::Identifier(name) if names.contains(&spelled(name))) {
                    self.not_columns.insert(std::ptr::from_ref(&item.expr));
                }
            }
        }
        self.frames.push(tables);
        ControlFlow::Continue(())
    }

    fn post_visit_order_by(&mut self, _: &OrderBy) -> Step {
        self.frames.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> Step {
        let result = match expr {
            Expr::Identifier(name) => {
                let built_in = self.oracle
                    && name.quote_style.is_none()
                    && name.value.eq_ignore_ascii_case("sysdate");
                let not_column = built_in || self.not_columns.contains(&std::ptr::from_ref(expr));
                self.column(None, name, not_column)
            }
            Expr::Function(function) => {
                let name = function.name.to_string().to_lowercase();
                if UNIT_FUNCTIONS.contains(&name.as_str())
                    && let FunctionArguments::List(list) = &function.args
                {
                    for arg in &list.args {
                        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(unit)) = arg
                            && matches!(unit, Expr::Identifier(word)
                                if word.quote_style.is_none()
                                    && UNITS.contains(&word.value.to_lowercase().as_str()))
                        {
                            self.not_columns.insert(std::ptr::from_ref(unit));
                        }
                    }
                }
                Ok(())
            }
            Expr::CompoundIdentifier(parts) => match parts.as_slice() {
                [.., qualifier, name] => self.column(Some(qualifier), name, false),
                [name] => self.column(None, name, false),
                [] => Ok(()),
            },
            _ => Ok(()),
        };
        match result {
            Ok(()) => ControlFlow::Continue(()),
            Err(why) => stop(why),
        }
    }
}

/// Third pass, over the words themselves, for names in places the parser does
/// not call an expression: a hidden name may only stand behind the name of a
/// source that does not hide it.
fn check_words(dialect: &dyn Dialect, sql: &str, reader: &Reader<'_>) -> Result<(), String> {
    let tokens: Vec<Token> = Tokenizer::new(dialect, sql)
        .tokenize()
        .map_err(|error| format!("refused: the query could not be read: {error}"))?
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    let hides = |object: &CatalogObject, word: &str| {
        object
            .columns
            .iter()
            .any(|c| same(c, word) && !reader.catalog.shows(reader.scope, object, c))
    };
    for (at, token) in tokens.iter().enumerate() {
        let word = match token {
            Token::Word(word) => word.value.as_str(),
            Token::DoubleQuotedString(text) => text.as_str(),
            Token::Placeholder(_) => return refuse("name the columns instead of their positions"),
            _ => continue,
        };
        if !reader.objects.iter().any(|object| hides(object, word)) {
            continue;
        }
        let qualifier = match (
            at.checked_sub(2).map(|i| &tokens[i]),
            at.checked_sub(1).map(|i| &tokens[i]),
        ) {
            (Some(Token::Word(qualifier)), Some(Token::Period)) => Some(&qualifier.value),
            _ => None,
        };
        let safe = qualifier
            .and_then(|q| reader.names.get(&q.to_lowercase()))
            .is_some_and(|sources| {
                sources.iter().all(|source| match source {
                    Source::Object(object) => !hides(object, word),
                    Source::Derived => true,
                })
            });
        if !safe {
            return Err(format!("refused: {}", hidden(word)));
        }
    }
    Ok(())
}

struct CteNames(HashSet<String>);

impl Visitor for CteNames {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> Step {
        for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
            if cte.from.is_some() {
                return stop("this form of WITH is not available to this key");
            }
            self.0.insert(cte.alias.name.value.to_lowercase());
        }
        ControlFlow::Continue(())
    }
}

fn finish(step: Step) -> Result<(), String> {
    match step {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(why) => Err(why),
    }
}

const UNREADABLE_ENGINE: &str = "queries on this kind of database cannot be followed to their tables, so a key that is limited to some databases, tables or columns cannot run them";

/// Check one query. `in_view` is for the text of a view, which cannot be
/// rewritten before the server runs it.
pub(super) fn check(
    engine: DatabaseType,
    sql: &str,
    scope: &AgentScope,
    catalog: &Catalog,
    in_view: bool,
) -> Result<Checked, String> {
    let Some((dialect, quotes)) = dialect_for(engine) else {
        return refuse(UNREADABLE_ENGINE);
    };
    let clean = without_comments(dialect.as_ref(), sql)?;
    let first = check_once(dialect.as_ref(), quotes, &clean, scope, catalog, in_view)?;
    if first.sql == clean {
        return Ok(first);
    }
    // What is sent has been read from start to end itself.
    let second = check_once(dialect.as_ref(), quotes, &first.sql, scope, catalog, true)?;
    if second.sql == first.sql {
        Ok(second)
    } else {
        refuse("name the columns instead of `*`")
    }
}

fn check_once(
    dialect: &dyn Dialect,
    quotes: (char, char),
    sql: &str,
    scope: &AgentScope,
    catalog: &Catalog,
    in_view: bool,
) -> Result<Checked, String> {
    let statements = Parser::parse_sql(dialect, sql)
        .map_err(|error| format!("refused: the query could not be read: {error}"))?;
    let query: &Query = match statements.as_slice() {
        [Statement::Query(query)] => query,
        [Statement::CreateView(view)] if in_view => &view.query,
        _ => return refuse("send one SELECT statement"),
    };
    let mut ctes = CteNames(HashSet::new());
    finish(query.visit(&mut ctes))?;
    let mut reader = Reader::new(dialect, catalog, scope, ctes.0);
    finish(query.visit(&mut reader))?;
    let mut out = sql.to_string();
    if reader.objects.iter().any(|object| reader.guards(object)) {
        let mut names = Names {
            reader: &reader,
            edits: Vec::new(),
            quotes,
            may_edit: !in_view,
            oracle: dialect.is::<OracleDialect>(),
            frames: Vec::new(),
            queries: Vec::new(),
            not_columns: HashSet::new(),
        };
        finish(query.visit(&mut names))?;
        let mut edits = names.edits;
        check_words(dialect, sql, &reader)?;
        edits.sort_by_key(|(at, _)| (at.line, at.column));
        for (at, text) in edits.iter().rev() {
            match offset(sql, *at) {
                Some(start) if sql[start..].starts_with('*') => {
                    out.replace_range(start..=start, text);
                }
                _ => return refuse("name the columns instead of `*`"),
            }
        }
    }
    Ok(Checked {
        sql: out,
        views: views_of(&reader),
    })
}

fn views_of(reader: &Reader<'_>) -> Vec<(String, String)> {
    let mut views: Vec<(String, String)> = reader
        .objects
        .iter()
        .filter(|o| o.is_view && !reader.scope.trusts_view(&o.schema, &o.name))
        .map(|o| (o.schema.clone(), o.name.clone()))
        .collect();
    views.sort();
    views.dedup();
    views
}

/// What the tables of a change go by.
struct TableNames(HashSet<String>);

impl Visitor for TableNames {
    type Break = String;

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> Step {
        let name = match factor {
            TableFactor::Table {
                alias: Some(alias), ..
            }
            | TableFactor::Derived {
                alias: Some(alias), ..
            } => Some(&alias.name),
            TableFactor::Table { name, .. } => plain(name).and_then(|parts| parts.last().copied()),
            _ => None,
        };
        self.0.extend(name.map(|name| name.value.to_lowercase()));
        ControlFlow::Continue(())
    }
}

/// Finds whole rows in a change: they would copy hidden columns to a place
/// where the key can read them.
struct WholeRows {
    names: HashSet<String>,
    /// Whether the change uses a table with a column rule.
    guarded: bool,
}

const WHOLE_ROWS: &str = "name the columns this change reads instead of whole rows";

fn reads_table_whole(set: &SetExpr) -> bool {
    match set {
        SetExpr::Table(_) => true,
        SetExpr::SetOperation { left, right, .. } => {
            reads_table_whole(left) || reads_table_whole(right)
        }
        _ => false,
    }
}

impl Visitor for WholeRows {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> Step {
        // `TABLE x` is not reported as a relation, so it is never followed.
        if reads_table_whole(&query.body) {
            return stop(WHOLE_ROWS);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> Step {
        let star = |item: &SelectItem| {
            matches!(
                item,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        };
        if self.guarded && select.projection.iter().any(star) {
            return stop(WHOLE_ROWS);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> Step {
        let whole = match expr {
            Expr::Wildcard(_) | Expr::QualifiedWildcard(..) => true,
            Expr::Identifier(name) => self.names.contains(&name.value.to_lowercase()),
            Expr::Function(function) => match &function.args {
                FunctionArguments::List(list) => argument_problem(&list.args, true).is_some(),
                _ => false,
            },
            _ => false,
        };
        if self.guarded && whole {
            return stop(WHOLE_ROWS);
        }
        ControlFlow::Continue(())
    }
}

/// Whether a definition names a table or column that is hidden from the key,
/// as a foreign key does. A name that something visible also has is let by.
pub(super) fn mentions_hidden(text: &str, scope: &AgentScope, catalog: &Catalog) -> bool {
    let text = text.to_lowercase();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let words: HashSet<&str> = text.split(|c: char| !is_word(c)).collect();
    let (mut shown, mut hidden) = (HashSet::new(), HashSet::new());
    for object in &catalog.objects {
        let allowed = catalog.allows(scope, object);
        let set = if allowed { &mut shown } else { &mut hidden };
        set.insert(object.name.to_lowercase());
        for column in object.columns.iter().filter(|_| allowed) {
            let set = if catalog.shows(scope, object, column) {
                &mut shown
            } else {
                &mut hidden
            };
            set.insert(column.to_lowercase());
        }
    }
    hidden.difference(&shown).any(|name| {
        if name.chars().all(is_word) {
            words.contains(name.as_str())
        } else {
            text.contains(name.as_str())
        }
    })
}

/// Check a change the agent proposes. It returns nothing to the agent and a
/// person approves it, so it only has to stay with tables and columns of the
/// key. Returns the views it uses, whose definitions have to be checked too.
pub(super) fn check_change(
    engine: DatabaseType,
    sql: &str,
    scope: &AgentScope,
    catalog: &Catalog,
) -> Result<Vec<(String, String)>, String> {
    let Some((dialect, _)) = dialect_for(engine) else {
        return refuse(UNREADABLE_ENGINE);
    };
    let clean = without_comments(dialect.as_ref(), sql)?;
    let statements = Parser::parse_sql(dialect.as_ref(), &clean)
        .map_err(|error| format!("refused: the change could not be read: {error}"))?;
    let mut reader = Reader::new(dialect.as_ref(), catalog, scope, HashSet::new());
    let mut objects = Vec::new();
    for statement in &statements {
        if matches!(
            statement,
            Statement::StartTransaction { .. }
                | Statement::Commit { .. }
                | Statement::Rollback { .. }
        ) {
            continue;
        }
        let before = objects.len();
        finish(visit_relations(statement, |name| {
            match reader.resolve(name) {
                Ok(found) => {
                    objects.extend(found);
                    ControlFlow::Continue(())
                }
                Err(why) => stop(why),
            }
        }))?;
        // Each statement on its own, so none hides behind another.
        if objects.len() == before {
            return refuse("the tables this change touches could not be found in it");
        }
    }
    if objects.is_empty() {
        return refuse("the tables this change touches could not be found in it");
    }
    reader.objects = objects;
    let mut names = TableNames(HashSet::new());
    finish(statements.visit(&mut names))?;
    finish(statements.visit(&mut WholeRows {
        names: names.0,
        guarded: reader.objects.iter().any(|object| reader.guards(object)),
    }))?;
    check_words(dialect.as_ref(), &clean, &reader)?;
    Ok(views_of(&reader))
}
