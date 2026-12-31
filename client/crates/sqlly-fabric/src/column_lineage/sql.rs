//! Column lineage from T-SQL (Fabric warehouses and SQL analytics endpoints)
//! and Spark SQL (notebooks), read through a real parser.
//!
//! Queries go through `sqlparser`; the procedural shell of a T-SQL module is
//! walked here statement by statement, so one statement the parser refuses
//! costs that statement and nothing else. Whatever cannot be resolved to one
//! column is recorded as a gap and never becomes a link.

use std::collections::{BTreeSet, HashMap};

use sqlparser::ast::{
    AssignmentTarget, CreateTableLikeKind, Delete, DuplicateTreatment, ExcludeSelectItem, Expr,
    FromTable, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments,
    GroupByExpr, Ident, InTarget, Insert, JoinConstraint, JoinOperator, Merge, MergeAction,
    MergeInsertKind, MergeUpdateKind, NamedWindowDefinition, NamedWindowExpr, ObjectName,
    ObjectNamePart, OrderByKind, OutputClause, PivotValueSource, Query, RenameSelectItem, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator, SetQuantifier, Statement,
    TableAlias, TableFactor, TableObject, TableWithJoins, Update, UpdateTableFromKind,
    WildcardAdditionalOptions, WindowSpec, WindowType,
};
use sqlparser::dialect::{DatabricksDialect, Dialect, MsSqlDialect, SparkSqlDialect};
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer};

use super::graph::{
    Builder, Callee, DatasetId, DatasetKind, Evidence, Place, ProcessId, Site, UnknownReason,
    Usage, Written,
};
use super::hide::Pivot;
use super::relation::{Field, Gap, Relation, Write, either};
use super::scope::{Lookup, Scope, Source, UseSite, find_in, resolved, star, whole};
use crate::model::ResourceKey;

/// Nesting at which a query is reported instead of read.
const MAX_DEPTH: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlFlavor {
    Tsql,
    Spark,
}

/// Where names in a piece of SQL are looked up.
#[derive(Clone, Debug)]
pub struct SqlHome {
    pub flavor: SqlFlavor,
    pub workspace_id: String,
    /// The current database: the warehouse, endpoint or default lakehouse,
    /// or where `USE` went. `None` when the code names none, and then an
    /// unqualified table cannot be placed.
    pub store: Option<ResourceKey>,
    pub schema: String,
    /// The current database when it has a name and is no item that was read.
    pub outside: Option<String>,
    /// The current schema may as well be a lakehouse nobody read.
    unsure: bool,
    /// What the code is attached to. Paths stay there whatever `USE` says.
    pub own: Option<ResourceKey>,
    /// `USE` ran, or something like it.
    pub moved: bool,
    /// There is more than one Spark session, each with its own database.
    pub sessions: bool,
    /// `USE` ran on a connection to a warehouse.
    pub linked: bool,
}

impl SqlHome {
    pub fn new(flavor: SqlFlavor, workspace_id: String, store: Option<ResourceKey>) -> Self {
        Self {
            flavor,
            workspace_id,
            own: store.clone(),
            store,
            schema: "dbo".into(),
            outside: None,
            unsure: false,
            moved: false,
            sessions: false,
            linked: false,
        }
    }

    /// The current database is not known any more.
    pub fn lose(&mut self) {
        self.store = None;
        self.outside = None;
        self.schema = "dbo".into();
        self.unsure = false;
        self.moved = true;
    }

    pub fn is_at(&self, other: &SqlHome) -> bool {
        self.store == other.store
            && self.outside == other.outside
            && self.schema.eq_ignore_ascii_case(&other.schema)
    }

    /// Another path through the code may have been taken instead.
    pub fn merge(&mut self, other: &SqlHome) {
        if !self.is_at(other) {
            self.lose();
        }
        self.unsure |= other.unsure && self.store.is_some();
        self.moved |= other.moved;
        self.sessions |= other.sessions;
        self.linked |= other.linked;
    }

    /// Where a file stands after `USE`, which only names items beside
    /// `store`. An empty name is one nobody can tell.
    pub fn after_use(b: &Builder, store: &ResourceKey, db: Option<&Vec<String>>) -> (Place, Self) {
        let mut home = Self::new(
            SqlFlavor::Tsql,
            store.workspace_id.clone(),
            Some(store.clone()),
        );
        let Some(db) = db else {
            return (Place::Item(store.clone()), home);
        };
        home.lose();
        let place = match db.first() {
            None => Place::External("USE ?".into()),
            Some(name) => match b.store_by_name(&store.workspace_id, name) {
                Some(found) => {
                    home.store = Some(found.clone());
                    Place::Item(found)
                }
                None => {
                    home.outside = Some(name.clone());
                    Place::External(name.clone())
                }
            },
        };
        (place, home)
    }
}

/// Words Spark SQL takes in front of a path in backticks.
const FILE_FORMATS: &[&str] = &[
    "avro",
    "binaryfile",
    "csv",
    "delta",
    "iceberg",
    "json",
    "orc",
    "parquet",
    "text",
];

/// Whether text that is not followed may change the current database:
/// `USE x` where a statement can start, or one of the calls that do it.
pub fn may_move(text: &str) -> bool {
    let lower = text.to_lowercase();
    if [
        "setcurrentdatabase",
        "setcurrentcatalog",
        "set catalog ",
        "defaultdatabase",
        "defaultcatalog",
    ]
    .iter()
    .any(|w| lower.contains(w))
    {
        return true;
    }
    lower.match_indices("use").any(|(at, _)| {
        let line = &lower[lower[..at].rfind('\n').map_or(0, |n| n + 1)..at];
        let before = line.trim();
        // `# MAGIC USE x` in a notebook file.
        let before = before
            .strip_prefix('#')
            .and_then(|b| b.trim_start().strip_prefix("magic"))
            .map_or(before, str::trim);
        if !(before.is_empty() || before.ends_with([';', '"', '\''])) {
            return false;
        }
        let rest = &lower[at + 3..];
        let Some(mut rest) = rest.strip_prefix([' ', '\t']).map(str::trim_start) else {
            return false;
        };
        // `"USE " + something`
        if rest.is_empty() {
            return true;
        }
        for word in ["namespace ", "database ", "schema ", "catalog "] {
            rest = rest.strip_prefix(word).unwrap_or(rest);
        }
        // One name and nothing after it, or a name put together.
        let after = rest
            .trim_start_matches(|c: char| c.is_alphanumeric() || "_-.`{}[]$()'\"".contains(c))
            .trim_start_matches([' ', '\t', '\r']);
        after.is_empty() || after.starts_with([';', '\n', '\\', '+', '%', ',', ')'])
    })
}

/// Procedures and functions by store, schema and name, lowercase.
pub type Routines = HashMap<(ResourceKey, String, String), ProcessId>;

pub struct SqlReader<'a> {
    pub b: &'a mut Builder,
    pub home: SqlHome,
    pub process: ProcessId,
    /// Added to the parser's line numbers (a notebook cell starts mid-file).
    pub line_base: u32,
    /// Temp tables, table variables and Spark temp views, lowercase.
    pub locals: HashMap<String, Relation>,
    /// T-SQL variables and what their value came from, lowercase.
    pub vars: HashMap<String, Field>,
    pub routines: &'a Routines,
    ctes: Vec<HashMap<String, Relation>>,
    depth: usize,
    /// Line and column of the name being looked up.
    spot: Option<(u32, u32)>,
    /// Line of the statement being read, for what has no line of its own.
    at: u32,
}

/// Where a table name leads.
pub enum Target {
    Local(String),
    Stored(DatasetId),
    System,
    Unplaced(Gap),
}

fn ident(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => i.value.clone(),
            ObjectNamePart::Function(f) => f.to_string(),
        })
        .collect()
}

/// Where the last part of a name is written.
fn name_at(name: &ObjectName) -> Location {
    name.0
        .iter()
        .rev()
        .find_map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i.span.start),
            ObjectNamePart::Function(_) => None,
        })
        .unwrap_or(Location::empty())
}

fn last(name: &ObjectName) -> String {
    ident(name).pop().unwrap_or_default()
}

/// Functions whose first argument is a unit word such as `day`, which the
/// parser reads as a column name.
const UNIT_FIRST: &[&str] = &[
    "dateadd",
    "datediff",
    "datediff_big",
    "datepart",
    "datename",
    "datetrunc",
    "date_bucket",
    "timestampadd",
    "timestampdiff",
    "date_diff",
    "date_add",
];

const AGGREGATES: &[&str] = &[
    "sum",
    "min",
    "max",
    "avg",
    "count",
    "count_big",
    "stdev",
    "stdevp",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "var",
    "varp",
    "variance",
    "var_pop",
    "var_samp",
    "string_agg",
    "approx_count_distinct",
    "collect_list",
    "collect_set",
    "first",
    "last",
    "first_value",
    "last_value",
    "any_value",
    "bool_and",
    "bool_or",
    "count_if",
    "max_by",
    "min_by",
    "mean",
    "median",
    "percentile",
    "percentile_approx",
    "checksum_agg",
    "listagg",
    "array_agg",
];

pub fn is_aggregate(name: &str) -> bool {
    AGGREGATES.contains(&name.to_lowercase().as_str())
}

/// Splits SQL into tokens without whitespace or comments.
fn tokens(flavor: SqlFlavor, sql: &str) -> Result<Vec<TokenWithSpan>, String> {
    let dialect: &dyn Dialect = match flavor {
        SqlFlavor::Tsql => &MsSqlDialect {},
        SqlFlavor::Spark => &SparkSqlDialect {},
    };
    Tokenizer::new(dialect, sql)
        .tokenize_with_location()
        .map(|all| {
            let code = all
                .into_iter()
                .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
                .collect();
            match flavor {
                SqlFlavor::Tsql => spelled_out(code),
                SqlFlavor::Spark => code,
            }
        })
        .map_err(|e| e.to_string())
}

/// `a.x += e` as `a.x = a.x + e`, which the SQL parser does not know.
fn spelled_out(code: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let compound = |i: usize| {
        i > 0
            && matches!(
                code[i].token,
                Token::Plus
                    | Token::Minus
                    | Token::Mul
                    | Token::Div
                    | Token::Mod
                    | Token::Ampersand
                    | Token::Pipe
                    | Token::Caret
            )
            && matches!(code[i - 1].token, Token::Word(_))
            && code
                .get(i + 1)
                .is_some_and(|n| n.token == Token::Eq && n.span.start == code[i].span.end)
    };
    if !(0..code.len()).any(compound) {
        return code;
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(code.len() + 8);
    let mut i = 0;
    while i < code.len() {
        if !compound(i) {
            out.push(code[i].clone());
            i += 1;
            continue;
        }
        let mut from = out.len() - 1;
        while from >= 2
            && out[from - 1].token == Token::Period
            && matches!(out[from - 2].token, Token::Word(_))
        {
            from -= 2;
        }
        let target = out[from..].to_vec();
        out.push(code[i + 1].clone());
        out.extend(target);
        out.push(code[i].clone());
        i += 2;
    }
    out
}

/// Runs `read` on the tokens from `from`. The parser wants its own copy, so
/// it gets the statement up to its `;`, or a stretch that grows when it was
/// too short: a long script is not copied once per statement.
fn parse_at<T>(
    dialect: &dyn Dialect,
    t: &[TokenWithSpan],
    from: usize,
    read: impl Fn(&mut Parser<'_>) -> Result<T, ParserError>,
) -> Option<(T, usize)> {
    let rest = t.get(from..)?;
    let mut size = 512;
    loop {
        let stretch = &rest[..rest.len().min(size)];
        let mut depth = 0usize;
        let mut hint = false;
        let stop = stretch.iter().enumerate().position(|(i, t)| {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            // `FROM orders OPTION (…)`: a hint, not another name for the table.
            hint = depth == 0
                && i > 0
                && is_word(Some(t), "OPTION")
                && is_tok(stretch.get(i + 1), &Token::LParen);
            hint || depth == 0 && t.token == Token::SemiColon
        });
        let end = stop.map_or(stretch.len(), |s| s + usize::from(!hint));
        let whole = stop.is_some() || end == rest.len();
        let mut p = Parser::new(dialect)
            .with_recursion_limit(MAX_DEPTH)
            .with_tokens_with_locations(rest[..end].to_vec());
        match read(&mut p) {
            Ok(found) if whole || p.index() < end => {
                return Some((found, (from + p.index()).min(t.len())));
            }
            _ if whole || size >= MAX_STATEMENT => return None,
            _ => size *= 4,
        }
    }
}

fn word(t: &TokenWithSpan) -> Option<&str> {
    match &t.token {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.as_str()),
        _ => None,
    }
}

/// Adds what the views and temporary tables named in `code` stand for.
pub fn over_named(gap: &mut Gap, locals: &HashMap<String, Relation>, code: &str) {
    if locals.is_empty() {
        return;
    }
    let code = code.to_lowercase();
    let named: BTreeSet<&str> = code
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '#' | '@')))
        .collect();
    for (name, rel) in locals {
        // A name with other characters in it is only found as it is written.
        if named.contains(name.as_str()) || code.contains(&format!("`{name}`")) {
            gap.over(rel);
        }
    }
}

fn is_word(t: Option<&TokenWithSpan>, wanted: &str) -> bool {
    t.and_then(word)
        .is_some_and(|w| w.eq_ignore_ascii_case(wanted))
}

fn is_tok(t: Option<&TokenWithSpan>, wanted: &Token) -> bool {
    t.is_some_and(|t| &t.token == wanted)
}

/// The text of a token run, close enough to the source to show and to scan
/// for names.
fn text_of(tokens: &[TokenWithSpan]) -> String {
    text_up_to(tokens, 400)
}

fn text_up_to(tokens: &[TokenWithSpan], most: usize) -> String {
    let mut out = String::new();
    for t in tokens.iter().take(most) {
        let piece = t.token.to_string();
        let tight = matches!(t.token, Token::Period | Token::Comma | Token::RParen)
            || out.ends_with(['.', '(']);
        if !out.is_empty() && !tight {
            out.push(' ');
        }
        out.push_str(&piece);
    }
    out
}

const STARTERS: &[&str] = &[
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "WITH",
    "EXEC",
    "EXECUTE",
    "DECLARE",
    "SET",
    "IF",
    "ELSE",
    "BEGIN",
    "END",
    "WHILE",
    "PRINT",
    "RETURN",
    "CREATE",
    "DROP",
    "TRUNCATE",
    "ALTER",
    "COMMIT",
    "ROLLBACK",
    "THROW",
    "RAISERROR",
    "COPY",
];

/// Methods of `xml` and spatial columns, written like a schema's function.
const XML_METHODS: &[&str] = &[
    "value",
    "query",
    "exist",
    "nodes",
    "modify",
    "tostring",
    "stastext",
    "stdistance",
];

/// How the procedures SQL Server ships begin that scripts commonly run.
const SYSTEM_PROCEDURES: &[&str] = &[
    "sp_help",
    "sp_who",
    "sp_lock",
    "sp_spaceused",
    "sp_set_session_context",
    "sp_getapplock",
    "sp_releaseapplock",
    "sp_recompile",
    "sp_refresh",
    "sp_columns",
    "sp_tables",
    "sp_describe_",
    "sp_updatestats",
    "sp_createstats",
    "sp_addextendedproperty",
    "sp_updateextendedproperty",
    "sp_dropextendedproperty",
    "sp_configure",
    "sp_get_table_health_metrics",
];

/// Tokens tried as one statement before it counts as unreadable.
const MAX_STATEMENT: usize = 32 * 1024;

/// Reserved words that start a statement wherever they stand.
const ALWAYS_START: [&str; 6] = ["EXEC", "EXECUTE", "DECLARE", "PRINT", "RETURN", "WHILE"];

/// The index after the statement at `from`: past its `;`, at the next line
/// that starts one, or at the `END` of the block around it.
fn boundary(tokens: &[TokenWithSpan], from: usize) -> usize {
    let mut depth = 0usize;
    let mut cases = 0usize;
    let mut line = tokens.get(from).map_or(0, |t| t.span.start.line);
    // `UPDATE t`, then `SET …` on its own line, is one statement.
    let mut own_set = is_word(from.checked_sub(1).and_then(|i| tokens.get(i)), "UPDATE");
    for (i, t) in tokens.iter().enumerate().skip(from) {
        let first_on_line = t.span.start.line > line;
        line = t.span.start.line;
        match &t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::SemiColon if depth == 0 => return i + 1,
            _ if is_word(Some(t), "CASE") => cases += 1,
            _ if is_word(Some(t), "END") && cases > 0 => cases -= 1,
            _ if depth == 0 && i > from && is_word(Some(t), "END") => return i,
            _ if depth == 0 && i > from && ALWAYS_START.iter().any(|w| is_word(Some(t), w)) => {
                return i;
            }
            _ if depth == 0 && own_set && is_word(Some(t), "SET") => own_set = false,
            _ if depth == 0
                && i > from
                && first_on_line
                && word(t).is_some_and(|w| STARTERS.iter().any(|s| s.eq_ignore_ascii_case(w))) =>
            {
                return i;
            }
            _ => {}
        }
    }
    tokens.len()
}

/// The index of the `)` that closes the `(` at `open`.
fn closing(tokens: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Reads `a.b.[c d]` starting at `at`; returns the parts and the index after.
fn dotted(tokens: &[TokenWithSpan], at: usize) -> Option<(Vec<String>, usize)> {
    let mut parts = Vec::new();
    let mut i = at;
    loop {
        match tokens.get(i).map(|t| &t.token) {
            Some(Token::Word(w)) => parts.push(w.value.clone()),
            _ => return (!parts.is_empty()).then_some((parts, i)),
        }
        i += 1;
        if is_tok(tokens.get(i), &Token::Period) {
            i += 1;
        } else {
            return Some((parts, i));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleKind {
    View,
    Procedure,
    /// `RETURNS TABLE AS RETURN`: read like a view.
    TableFunction,
    /// `RETURNS @t TABLE (…)`: a body that fills `@t`. The first of the
    /// module's columns is the variable's name.
    FilledTable,
    ScalarFunction,
    Trigger,
    Table,
}

impl ModuleKind {
    /// Whether it is read from like a table.
    pub fn is_source(self) -> bool {
        matches!(
            self,
            ModuleKind::View | ModuleKind::TableFunction | ModuleKind::FilledTable
        )
    }
}

/// A column name and where it is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub text: String,
    pub line: u32,
    pub col: u32,
}

/// A `CREATE` or `ALTER` statement split into its header and the tokens of
/// its body.
#[derive(Clone, Debug)]
pub struct Module {
    pub kind: ModuleKind,
    pub name: Vec<String>,
    /// A view's column list, or a table's columns.
    pub columns: Vec<Name>,
    /// The table a trigger is on.
    on: Vec<String>,
    on_at: Location,
    pub line: u32,
    body: Vec<TokenWithSpan>,
    pub db: Db,
}

/// The database an earlier `USE` of the file moved to; see [`use_at`].
pub type Db = Option<Vec<String>>;

/// `USE x` at `i`: the name, or nothing in the list when it may not run or
/// is only known then.
fn use_at(batch: &[TokenWithSpan], i: usize) -> Db {
    // `OPTION (USE HINT (…))`
    let hint = i.checked_sub(1).is_some_and(|p| {
        matches!(batch[p].token, Token::LParen | Token::Comma) || is_word(batch.get(p), "AS")
    });
    if hint || !is_word(batch.get(i), "USE") || is_word(batch.get(i + 1), "HINT") {
        return None;
    }
    let may = batch[..i].iter().any(|t| {
        ["IF", "WHILE", "ELSE", "TRY"]
            .iter()
            .any(|w| is_word(Some(t), w))
    });
    Some(match dotted(batch, i + 1) {
        Some((parts, _)) if parts.len() == 1 && !may && !parts[0].contains("$(") => parts,
        _ => Vec::new(),
    })
}

impl Module {
    /// Every dotted name in the body, lowercase, for ordering views.
    pub fn names(&self) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.body.len() {
            match dotted(&self.body, i) {
                Some((parts, next)) => {
                    out.push(parts.iter().map(|p| p.to_lowercase()).collect());
                    i = next.max(i + 1);
                }
                None => i += 1,
            }
        }
        out
    }
}

/// Statements that are not a view, procedure, function or trigger: a
/// deployment script, or what comes before a module in its batch.
#[derive(Clone, Debug)]
pub struct Loose {
    /// The table it creates first, or empty.
    pub name: String,
    pub line: u32,
    body: Vec<TokenWithSpan>,
    pub db: Db,
}

/// A T-SQL file taken apart.
#[derive(Clone, Debug, Default)]
pub struct Script {
    pub modules: Vec<Module>,
    pub loose: Vec<Loose>,
    /// `ALTER TABLE t ADD a int`: columns the table's own list lacks.
    pub added: Vec<(Vec<String>, Vec<Name>, Db)>,
    db: Db,
}

/// Splits a T-SQL file or module text into the modules it defines and the
/// statements around them. A file from a warehouse project holds one; `GO`
/// separates more.
pub fn script(sql: &str) -> Result<Script, String> {
    let all = tokens(SqlFlavor::Tsql, sql)?;
    let mut out = Script::default();
    for batch in batches(&all) {
        let mut rest = batch;
        loop {
            let at = module_start(rest);
            loose(&rest[..at.unwrap_or(rest.len())], &mut out);
            let Some(at) = at else { break };
            let end = view_end(rest, at);
            match module(&rest[at..end]) {
                Some(mut m) => {
                    m.db.clone_from(&out.db);
                    out.modules.push(m);
                }
                None => loose(&rest[at..end], &mut out),
            }
            rest = &rest[end..];
        }
    }
    Ok(out)
}

/// Where a view, procedure, function or trigger is defined.
fn module_start(batch: &[TokenWithSpan]) -> Option<usize> {
    let mut depth = 0usize;
    (0..batch.len()).find(|i| {
        match batch[*i].token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        // `GRANT CREATE VIEW TO …`
        let allowed = i.checked_sub(1).is_none_or(|p| {
            batch[p].token != Token::Comma
                && !["GRANT", "DENY", "REVOKE", "FOR", "ADD"]
                    .iter()
                    .any(|w| is_word(batch.get(p), w))
        });
        depth == 0 && allowed && module_word(batch, *i).is_some()
    })
}

/// The index of `VIEW`, `PROCEDURE`, … in `CREATE [OR ALTER] VIEW`.
fn module_word(batch: &[TokenWithSpan], at: usize) -> Option<usize> {
    let mut i = at + 1;
    if is_word(batch.get(at), "CREATE") {
        if is_word(batch.get(i), "OR") {
            i += 2;
        }
        if is_word(batch.get(i), "MATERIALIZED") {
            i += 1;
        }
    } else if !is_word(batch.get(at), "ALTER") {
        return None;
    }
    let known = ["VIEW", "PROC", "PROCEDURE", "FUNCTION", "TRIGGER"]
        .iter()
        .any(|w| is_word(batch.get(i), w));
    (known && matches!(batch.get(i + 1).map(|t| &t.token), Some(Token::Word(_)))).then_some(i)
}

/// A view ends at its `;`. Everything else runs to the end of the batch.
fn view_end(batch: &[TokenWithSpan], at: usize) -> usize {
    if !module_word(batch, at).is_some_and(|i| is_word(batch.get(i), "VIEW")) {
        return batch.len();
    }
    let mut depth = 0usize;
    for (i, t) in batch.iter().enumerate().skip(at) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::SemiColon if depth == 0 => return i + 1,
            _ => {}
        }
    }
    batch.len()
}

/// Statements outside a module: kept to be read as a script, with the tables
/// and synonyms they create taken out first, since views need those.
fn loose(batch: &[TokenWithSpan], out: &mut Script) {
    let Some(first) = batch.first() else { return };
    let mut name = String::new();
    let db = out.db.clone();
    for i in 0..batch.len() {
        if let Some(next) = use_at(batch, i) {
            out.db = Some(next);
        } else if is_word(batch.get(i), "CREATE") && is_word(batch.get(i + 1), "TABLE") {
            if let Some(mut m) = module(&batch[i..])
                && !m.name.last().is_some_and(|n| n.starts_with('#'))
            {
                if name.is_empty() {
                    name = m.name.join(".");
                }
                m.db.clone_from(&out.db);
                out.modules.push(m);
            }
        } else if is_word(batch.get(i), "CREATE")
            && is_word(batch.get(i + 1), "SYNONYM")
            && let Some((own, at)) = dotted(batch, i + 2)
            && is_word(batch.get(at), "FOR")
            && let Some((_, end)) = dotted(batch, at + 1)
        {
            // It reads like the view `SELECT * FROM target`.
            let line = batch[i].span;
            let word = |w: &str| TokenWithSpan::new(Token::make_keyword(w), line);
            let mut body = vec![
                word("SELECT"),
                TokenWithSpan::new(Token::Mul, line),
                word("FROM"),
            ];
            body.extend_from_slice(&batch[at + 1..end]);
            out.modules.push(Module {
                kind: ModuleKind::View,
                name: own,
                columns: Vec::new(),
                on: Vec::new(),
                on_at: Location::empty(),
                line: line.start.line as u32,
                body,
                db: out.db.clone(),
            });
        } else if is_word(batch.get(i), "DROP")
            && (i == 0 || batch[i - 1].token == Token::SemiColon)
            && ["VIEW", "PROCEDURE", "PROC", "FUNCTION", "TRIGGER"]
                .iter()
                .any(|w| is_word(batch.get(i + 1), w))
        {
            // What an earlier batch of the file made is gone again.
            let at = i
                + 2
                + if is_word(batch.get(i + 2), "IF") {
                    2
                } else {
                    0
                };
            if let Some((gone, _)) = dotted(batch, at) {
                let same = |name: &[String]| {
                    let part = |n: &[String], i: usize| {
                        let at = n.len().checked_sub(i);
                        at.map_or("dbo".into(), |at| n[at].to_lowercase())
                    };
                    part(name, 1) == part(&gone, 1) && part(name, 2) == part(&gone, 2)
                };
                let db = out.db.clone();
                out.modules
                    .retain(|m| m.kind == ModuleKind::Table || m.db != db || !same(&m.name));
            }
        } else if is_word(batch.get(i), "ALTER")
            && is_word(batch.get(i + 1), "TABLE")
            && let Some((table, at)) = dotted(batch, i + 2)
            && is_word(batch.get(at), "ADD")
        {
            let end = boundary(batch, at);
            let list = table_columns(&batch[at + 1..end.max(at + 1)]);
            if !list.is_empty() {
                let db = out.db.clone();
                out.added.push((table, list, db));
            }
        }
    }
    // Session settings alone are nothing to report on.
    let settings = ["SET", "GO", "USE", "PRINT"]
        .iter()
        .any(|w| is_word(Some(first), w))
        && !batch.iter().skip(1).any(|t| {
            word(t).is_some_and(|w| {
                STARTERS
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(w) && *s != "SET")
            })
        });
    if !settings {
        out.loose.push(Loose {
            name,
            line: first.span.start.line as u32,
            body: batch.to_vec(),
            db,
        });
    }
}

/// Batches between `GO` lines.
fn batches(all: &[TokenWithSpan]) -> Vec<&[TokenWithSpan]> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..all.len() {
        let own_line = (i == 0 || all[i - 1].span.start.line < all[i].span.start.line)
            && all.get(i + 1).is_none_or(|n| {
                n.span.start.line > all[i].span.start.line || matches!(n.token, Token::Number(..))
            });
        if own_line && is_word(all.get(i), "GO") {
            out.push(&all[start..i]);
            start = i + 1;
        }
    }
    out.push(&all[start..]);
    out.retain(|b| !b.is_empty());
    out
}

fn module(batch: &[TokenWithSpan]) -> Option<Module> {
    let start = 0;
    let i = module_word(batch, 0).unwrap_or(1);
    let what = word(batch.get(i)?)?.to_uppercase();
    let line = batch[start].span.start.line as u32;
    let (name, mut i) = dotted(batch, i + 1)?;
    let rest = |from: usize| batch.get(from..).unwrap_or_default().to_vec();
    match what.as_str() {
        "VIEW" => {
            let mut columns = Vec::new();
            if is_tok(batch.get(i), &Token::LParen) {
                let end = closing(batch, i)?;
                columns = listed_names(&batch[i + 1..end]);
                i = end + 1;
            }
            while i < batch.len() && !is_word(batch.get(i), "AS") {
                i += 1;
            }
            let mut body = rest(i + 1);
            // `WITH CHECK OPTION` closes the view, not the query.
            if body.len() > 3
                && is_word(body.last(), "OPTION")
                && is_word(body.get(body.len() - 2), "CHECK")
            {
                body.truncate(body.len() - 3);
            }
            Some(Module {
                kind: ModuleKind::View,
                name,
                columns,
                on: Vec::new(),
                on_at: Location::empty(),
                line,
                body,
                db: None,
            })
        }
        "PROC" | "PROCEDURE" => {
            let mut depth = 0usize;
            while i < batch.len() {
                match &batch[i].token {
                    Token::LParen => depth += 1,
                    Token::RParen => depth = depth.saturating_sub(1),
                    _ if depth == 0 && is_word(batch.get(i), "AS") => {
                        let before = i.checked_sub(1).and_then(|p| batch.get(p));
                        let typed = before.and_then(word).is_some_and(|w| {
                            w.starts_with('@')
                                || w.eq_ignore_ascii_case("EXECUTE")
                                || w.eq_ignore_ascii_case("EXEC")
                        });
                        if !typed {
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            Some(Module {
                kind: ModuleKind::Procedure,
                name,
                columns: Vec::new(),
                on: Vec::new(),
                on_at: Location::empty(),
                line,
                body: rest(i + 1),
                db: None,
            })
        }
        "FUNCTION" => {
            if is_tok(batch.get(i), &Token::LParen) {
                i = closing(batch, i)? + 1;
            }
            let returns = is_word(batch.get(i), "RETURNS");
            // RETURNS @t TABLE (…) AS BEGIN … END
            if returns
                && let Some(var) = batch.get(i + 1).and_then(word)
                && var.starts_with('@')
                && is_word(batch.get(i + 2), "TABLE")
                && is_tok(batch.get(i + 3), &Token::LParen)
            {
                let end = closing(batch, i + 3)?;
                let begin = (end..batch.len()).find(|j| is_word(batch.get(*j), "BEGIN"));
                return Some(Module {
                    kind: ModuleKind::FilledTable,
                    name,
                    columns: std::iter::once(Name {
                        text: var.to_lowercase(),
                        line,
                        col: 0,
                    })
                    .chain(table_columns(&batch[i + 4..end]))
                    .collect(),
                    on: Vec::new(),
                    on_at: Location::empty(),
                    line,
                    body: rest(begin.unwrap_or(batch.len())),
                    db: None,
                });
            }
            let table = returns && is_word(batch.get(i + 1), "TABLE");
            if !table {
                let begin = (i..batch.len()).find(|j| {
                    ["BEGIN", "RETURN"]
                        .iter()
                        .any(|w| is_word(batch.get(*j), w))
                });
                return Some(Module {
                    kind: ModuleKind::ScalarFunction,
                    name,
                    columns: Vec::new(),
                    on: Vec::new(),
                    on_at: Location::empty(),
                    line,
                    body: rest(begin.unwrap_or(batch.len())),
                    db: None,
                });
            }
            let ret = (i..batch.len()).find(|j| is_word(batch.get(*j), "RETURN"));
            let mut body = rest(ret.map_or(batch.len(), |r| r + 1));
            while matches!(body.last().map(|t| &t.token), Some(Token::SemiColon)) {
                body.pop();
            }
            if is_tok(body.first(), &Token::LParen) && closing(&body, 0) == Some(body.len() - 1) {
                body.pop();
                body.remove(0);
            }
            Some(Module {
                kind: ModuleKind::TableFunction,
                name,
                columns: Vec::new(),
                on: Vec::new(),
                on_at: Location::empty(),
                line,
                body,
                db: None,
            })
        }
        "TRIGGER" if is_word(batch.get(i), "ON") => {
            let (on, after) = dotted(batch, i + 1)?;
            let start = (after..batch.len()).find(|j| is_word(batch.get(*j), "AS"))?;
            Some(Module {
                kind: ModuleKind::Trigger,
                name,
                columns: Vec::new(),
                on,
                on_at: batch[after - 1].span.start,
                line,
                body: rest(start + 1),
                db: None,
            })
        }
        "TABLE" => {
            let mut columns = Vec::new();
            if is_tok(batch.get(i), &Token::LParen) {
                let end = closing(batch, i)?;
                columns = table_columns(&batch[i + 1..end]);
            }
            Some(Module {
                kind: ModuleKind::Table,
                name,
                columns,
                on: Vec::new(),
                on_at: Location::empty(),
                line,
                body: rest(start),
                db: None,
            })
        }
        _ => None,
    }
}

/// `a, [b c], d` as names.
fn listed_names(tokens: &[TokenWithSpan]) -> Vec<Name> {
    tokens
        .iter()
        .filter_map(|t| match &t.token {
            Token::Word(w) => Some(Name {
                text: w.value.clone(),
                line: t.span.start.line as u32,
                col: t.span.start.column as u32,
            }),
            _ => None,
        })
        .collect()
}

/// What starts an entry of `CREATE TABLE (…)` that is not a column.
const CONSTRAINTS: [&str; 8] = [
    "CONSTRAINT",
    "PRIMARY",
    "UNIQUE",
    "FOREIGN",
    "INDEX",
    "CHECK",
    "PERIOD",
    "DEFAULT",
];

/// Splits at commas outside brackets.
fn entries(tokens: &[TokenWithSpan]) -> Vec<&[TokenWithSpan]> {
    let mut depth = 0usize;
    tokens
        .split(|t| {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0 && t.token == Token::Comma
        })
        .filter(|e| !e.is_empty())
        .collect()
}

fn is_constraint(entry: &[TokenWithSpan]) -> bool {
    CONSTRAINTS.iter().any(|k| is_word(entry.first(), k))
}

/// The column names of a `CREATE TABLE` body: the first word of each entry
/// that is not a constraint.
fn table_columns(tokens: &[TokenWithSpan]) -> Vec<Name> {
    entries(tokens)
        .into_iter()
        .filter(|e| !is_constraint(e))
        .filter_map(|e| listed_names(&e[..1]).pop())
        .collect()
}

fn texts(names: &[Name]) -> Vec<String> {
    names.iter().map(|n| n.text.clone()).collect()
}

impl<'a> SqlReader<'a> {
    pub fn new(
        b: &'a mut Builder,
        home: SqlHome,
        process: ProcessId,
        routines: &'a Routines,
    ) -> Self {
        Self {
            b,
            home,
            process,
            line_base: 0,
            locals: HashMap::new(),
            vars: HashMap::new(),
            routines,
            ctes: Vec::new(),
            depth: 0,
            spot: None,
            at: 0,
        }
    }

    fn here(&self) -> u32 {
        self.at.max(self.line(1))
    }

    /// A name this code gives to something of its own.
    fn own_name(&mut self, i: &Ident) {
        let site = self.on(i.span.start);
        let site = self.site(site);
        self.b.saw(self.process, &i.value, site.line, site.site);
    }

    fn own_object(&mut self, name: &ObjectName) {
        if let Some(i) = name.0.iter().rev().find_map(|p| p.as_ident()) {
            self.own_name(i);
        }
    }

    /// The `t` of `t.a`, where it can only mean a table that was found.
    fn own_qualifier(&mut self, name: &ObjectName) {
        if let Some(i) = name.0.iter().rev().nth(1).and_then(|p| p.as_ident()) {
            self.own_name(i);
        }
    }

    fn own_names(&mut self, names: &[Name]) {
        for n in names {
            let line = self.line(n.line);
            self.b.saw(self.process, &n.text, line, Site::Col(n.col));
        }
    }

    fn line(&self, parser_line: u32) -> u32 {
        self.line_base + parser_line.max(1)
    }

    fn write(&self, target: DatasetId, line: u32) -> Write {
        Write {
            target,
            process: self.process,
            evidence: Evidence::Parsed,
            line,
        }
    }

    /// The line of a name that is about to be looked up.
    fn on(&mut self, at: Location) -> u32 {
        let line = self.line(at.line as u32);
        self.spot = Some((line, at.column as u32));
        line
    }

    /// Where that name is, once.
    fn spot(&mut self, line: u32) -> Site {
        match self.spot.take() {
            Some((l, col)) if l == line => Site::Col(col),
            _ => Site::Unknown,
        }
    }

    fn site(&mut self, line: u32) -> UseSite {
        let site = self.spot(line);
        UseSite {
            process: self.process,
            line,
            site,
            record: true,
        }
    }

    pub fn note(
        &mut self,
        reason: UnknownReason,
        subject: &str,
        scan: &str,
        line: u32,
    ) -> Option<usize> {
        let gap = Gap::new(reason, subject, line);
        self.b.gap(self.process, &gap, scan)
    }

    /// Notes a statement that was not read. Every name in it counts, not
    /// only those in the part that is shown.
    fn unread(&mut self, reason: UnknownReason, code: &[TokenWithSpan], line: u32) -> Relation {
        self.unread_text(reason, &text_of(code), &text_up_to(code, usize::MAX), line)
    }

    /// Notes SQL that was not read, and gives what comes out of it. A view or
    /// temporary table it names may be a table with another name.
    fn unread_text(
        &mut self,
        reason: UnknownReason,
        subject: &str,
        code: &str,
        line: u32,
    ) -> Relation {
        let mut gap = Gap::new(reason, subject, line);
        over_named(&mut gap, &self.locals, code);
        self.b.gap(self.process, &gap, code);
        Relation {
            opaque: Some(gap),
            ..Relation::default()
        }
    }

    // ---- names -----------------------------------------------------------

    /// Places a table name by the rules of the flavor.
    pub fn place(&mut self, parts: &[String], line: u32) -> Target {
        let lower: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        let (at, site) = match self.spot.take() {
            Some((line, col)) => (line, Site::Col(col)),
            // Python and pipelines hand over one name.
            None if self.b.written.as_ref().is_some_and(Written::is_name) => (line, Site::Next),
            None => (line, Site::Unknown),
        };
        let gap = |reason| Target::Unplaced(Gap::new(reason, parts.join("."), line));
        let Some(name) = parts.last().filter(|n| !n.is_empty()) else {
            return gap(UnknownReason::OutsideSource);
        };
        if parts.len() == 1 || name.starts_with('#') {
            let key = name.to_lowercase();
            if self.locals.contains_key(&key) || name.starts_with(['#', '@']) {
                self.b.saw(self.process, name, at, site);
                return Target::Local(key);
            }
        }
        if lower
            .iter()
            .rev()
            .skip(1)
            .any(|p| p == "information_schema")
            || lower.len() >= 2 && lower[lower.len() - 2] == "sys"
            || lower.first().is_some_and(|p| p == "queryinsights")
        {
            return Target::System;
        }
        let process = self.process;
        let stored = |b: &mut Builder, place: Place, schema: &str| {
            let schema = if schema.is_empty() { "dbo" } else { schema };
            b.saw(process, name, at, site);
            Target::Stored(b.dataset(place, schema, name, DatasetKind::Table))
        };
        let ws = self.home.workspace_id.clone();
        let home = self.home.store.clone();
        let default_schema = self.home.schema.clone();
        let current = home
            .clone()
            .map(Place::Item)
            .or_else(|| self.home.outside.clone().map(Place::External));
        match (self.home.flavor, parts.len()) {
            (_, 1) => match current {
                Some(place) => {
                    let found = stored(self.b, place, &default_schema);
                    if let Target::Stored(id) = found {
                        if self.home.unsure {
                            self.b.graph.unsure.insert(id);
                        }
                        if !self.home.moved && self.home.flavor == SqlFlavor::Spark {
                            self.b.bare(process, id, line);
                        }
                    }
                    found
                }
                None => gap(UnknownReason::OutsideSource),
            },
            (SqlFlavor::Tsql, 2) => match current {
                Some(place) => stored(self.b, place, &parts[0]),
                None => gap(UnknownReason::OutsideSource),
            },
            (SqlFlavor::Tsql, 3) => match self.b.store_by_name(&ws, &parts[0]) {
                Some(store) => stored(self.b, Place::Item(store), &parts[1]),
                None => stored(self.b, Place::External(parts[0].clone()), &parts[1]),
            },
            (SqlFlavor::Tsql, _) => stored(
                self.b,
                Place::External(parts[..parts.len() - 2].join(".")),
                &parts[parts.len() - 2],
            ),
            // delta.`Tables/orders`
            (SqlFlavor::Spark, 2)
                if FILE_FORMATS.contains(&lower[0].as_str())
                    && (parts[1].contains('/') || parts[1].contains('*')) =>
            {
                match self.path_to(&parts[1], line) {
                    Ok(id) => {
                        let name = self.b.graph.datasets[id as usize].name.clone();
                        self.b.saw(process, &name, at, site);
                        Target::Stored(id)
                    }
                    Err(gap) => Target::Unplaced(gap),
                }
            }
            // `lakehouse.table` where lakehouses have no schemas,
            // `schema.table` where they do. Both can be true at once.
            (SqlFlavor::Spark, 2) => {
                let by_store = self.b.store_by_name(&ws, &parts[0]);
                let by_schema = home
                    .as_ref()
                    .is_some_and(|h| self.b.has_schema(h, &parts[0]));
                match (by_store, home) {
                    (Some(_), Some(_)) if by_schema => gap(UnknownReason::Ambiguous),
                    (Some(store), _) => stored(self.b, Place::Item(store), "dbo"),
                    (None, Some(store)) => {
                        let found = stored(self.b, Place::Item(store), &parts[0]);
                        // The first part may as well be a lakehouse nobody
                        // read; the default one having such a schema is only
                        // sure when something else says so.
                        if !by_schema && let Target::Stored(id) = found {
                            self.b.graph.unsure.insert(id);
                        }
                        found
                    }
                    (None, None) => stored(self.b, Place::External(parts[0].clone()), "dbo"),
                }
            }
            (SqlFlavor::Spark, 3) => match self.b.store_by_name(&ws, &parts[0]) {
                Some(store) => stored(self.b, Place::Item(store), &parts[1]),
                None => stored(self.b, Place::External(parts[0].clone()), &parts[1]),
            },
            (SqlFlavor::Spark, _) => {
                let n = parts.len();
                let store = self
                    .b
                    .workspace_by_name(&parts[n - 4])
                    .and_then(|w| self.b.store_by_name(&w, &parts[n - 3]));
                match store {
                    Some(store) => stored(self.b, Place::Item(store), &parts[n - 2]),
                    None => stored(
                        self.b,
                        Place::External(parts[..n - 2].join(".")),
                        &parts[n - 2],
                    ),
                }
            }
        }
    }

    /// A table name as a source of columns.
    pub fn source_relation(&mut self, parts: &[String], line: u32) -> Relation {
        if let [name] = parts {
            let lower = name.to_lowercase();
            if let Some(rel) = self.ctes.iter().rev().find_map(|m| m.get(&lower)) {
                let mut rel = rel.clone();
                rel.base = None;
                let site = self.spot(line);
                self.b.saw(self.process, name, line, site);
                return rel;
            }
        }
        match self.place(parts, line) {
            Target::Local(key) => match self.locals.get(&key) {
                Some(rel) => {
                    let mut rel = rel.clone();
                    rel.base = None;
                    rel
                }
                None => Relation::opaque(UnknownReason::OutsideSource, parts.join("."), line),
            },
            Target::Stored(id) => {
                self.b.touch(self.process, id, line);
                Relation::table(self.b, id)
            }
            Target::System => Relation::quiet(),
            Target::Unplaced(gap) => Relation {
                opaque: Some(gap),
                ..Relation::default()
            },
        }
    }

    // ---- scripts ---------------------------------------------------------

    /// Reads a T-SQL module body.
    pub fn read_body(&mut self, module: &Module) {
        self.at = self.line(module.line);
        if !module.on.is_empty() {
            let line = self.line(module.line);
            self.on(module.on_at);
            let table = self.source_relation(&module.on, line);
            for name in ["inserted", "deleted"] {
                self.locals.insert(name.into(), table.clone());
            }
        }
        let limit = self.b.limits.statements;
        let mut budget = limit;
        self.whole_block(&module.body, &mut budget);
        if budget == 0 {
            self.b.graph.truncated = true;
            self.note(
                UnknownReason::Limit,
                &module.name.join("."),
                "",
                module.line,
            );
        }
    }

    /// The query a view or table function is made of.
    pub fn read_view(&mut self, module: &Module) -> Relation {
        let line = self.line(module.line);
        self.at = line;
        if module.kind == ModuleKind::FilledTable {
            let Some((var, columns)) = module.columns.split_first() else {
                return Relation::default();
            };
            let var = &var.text;
            self.own_names(columns);
            let fields = columns.iter().map(|n| Field::named(&n.text)).collect();
            self.locals.insert(
                var.clone(),
                Relation {
                    fields,
                    ..Relation::default()
                },
            );
            self.read_body(module);
            return self.locals.remove(var).unwrap_or_default();
        }
        match self.parse_query(&module.body) {
            Ok(q) => {
                let rel = self.query(&q, None);
                self.own_names(&module.columns);
                rel.rename_all(&texts(&module.columns), line)
            }
            Err(_) => {
                self.unread(UnknownReason::NotParsed, &module.body, line);
                Relation::opaque(UnknownReason::NotParsed, module.name.join("."), line)
            }
        }
    }

    /// Reads the statements around a file's modules.
    pub fn read_loose(&mut self, l: &Loose) {
        let mut budget = self.b.limits.statements;
        self.whole_block(&l.body, &mut budget);
        self.b.graph.truncated |= budget == 0;
    }

    /// Reads a T-SQL script that is not a module (a pipeline Script activity
    /// or an ad-hoc batch).
    pub fn read_tsql(&mut self, sql: &str) {
        match tokens(SqlFlavor::Tsql, sql) {
            Ok(all) => {
                let mut budget = self.b.limits.statements;
                for batch in batches(&all) {
                    self.whole_block(batch, &mut budget);
                }
                if budget == 0 {
                    self.b.graph.truncated = true;
                }
            }
            Err(_) => {
                self.note(UnknownReason::NotParsed, sql, sql, self.here());
            }
        }
    }

    /// One query on its own: a copy activity's source query. Its columns are
    /// what the caller wants.
    pub fn read_query(&mut self, sql: &str) -> Relation {
        self.at = 0;
        let parsed = tokens(self.home.flavor, sql).and_then(|t| self.parse_query(&t));
        match parsed {
            Ok(q) => self.query(&q, None),
            Err(_) => {
                let line = self.here();
                self.unread_text(UnknownReason::NotParsed, sql, sql, line)
            }
        }
    }

    /// Spark SQL, statements separated by `;`. Returns what the last query
    /// gives, for `spark.sql(...)`.
    pub fn read_spark(&mut self, sql: &str) -> Relation {
        let mut last = Relation::default();
        self.at = 0;
        let all = match tokens(SqlFlavor::Spark, sql) {
            Ok(t) => t,
            Err(_) => {
                let line = self.here();
                if may_move(sql) {
                    self.home.lose();
                }
                return self.unread_text(UnknownReason::NotParsed, sql, sql, line);
            }
        };
        for piece in all.split(|t| t.token == Token::SemiColon) {
            if piece.is_empty() {
                continue;
            }
            let line = self.line(piece[0].span.start.line as u32);
            self.at = line;
            if self.spark_use(piece, line) {
                last = Relation::quiet();
                continue;
            }
            if [
                "SHOW", "VACUUM", "REFRESH", "SET", "RESET", "DROP", "TRUNCATE", "MSCK", "EXPLAIN",
            ]
            .iter()
            .any(|k| is_word(piece.first(), k))
                || self.spark_ddl(piece, line)
            {
                last = Relation::quiet();
                continue;
            }
            match parse_spark_statement(piece) {
                Ok(statement) => {
                    last = self.statement(&statement, line);
                    self.spark_layout(piece, line);
                }
                Err(_) => {
                    let out = self.unread(UnknownReason::NotParsed, piece, line);
                    // What the name meant before no longer holds.
                    if is_word(piece.first(), "CREATE")
                        && let Some(at) = piece.iter().position(|t| is_word(Some(t), "VIEW"))
                    {
                        let skip = if is_word(piece.get(at + 1), "IF") {
                            4
                        } else {
                            1
                        };
                        if let Some((name, _)) = dotted(piece, at + skip)
                            && let Some(own) = name.last()
                        {
                            self.locals.insert(own.to_lowercase(), out.clone());
                        }
                    }
                    last = out;
                }
            }
        }
        last
    }

    /// `USE [CATALOG | DATABASE | …] a.b`, `SET CATALOG a`, and the setting
    /// behind them. False for any other statement.
    fn spark_use(&mut self, t: &[TokenWithSpan], line: u32) -> bool {
        let set = is_word(t.first(), "SET");
        let catalog = is_word(t.get(1), "CATALOG") && t.len() > 2;
        let kind = ["NAMESPACE", "DATABASE", "SCHEMA"]
            .iter()
            .any(|w| is_word(t.get(1), w))
            && t.len() > 2;
        if set && !catalog {
            if may_move(&text_up_to(t, usize::MAX)) {
                self.lose_database(line);
                return true;
            }
            return false;
        }
        if !set && !is_word(t.first(), "USE") {
            return false;
        }
        let at = 1 + usize::from(catalog || kind);
        let quoted = match t.get(at).map(|t| &t.token) {
            Some(Token::SingleQuotedString(s) | Token::DoubleQuotedString(s)) => {
                Some((vec![s.clone()], at + 1))
            }
            _ => dotted(t, at),
        };
        match quoted {
            Some((parts, end)) if end == t.len() => self.move_to(&parts, catalog, line),
            // `USE IDENTIFIER(:x)`
            _ => self.lose_database(line),
        }
        true
    }

    /// The current database changes to one nobody can name here.
    pub fn lose_database(&mut self, line: u32) {
        self.home.lose();
        self.note(UnknownReason::Dynamic, "USE ?", "", line);
    }

    /// `USE` and `setCurrentDatabase`: names without a database mean another
    /// one from here on.
    pub fn move_to(&mut self, parts: &[String], catalog: bool, line: u32) {
        let spark = self.home.flavor == SqlFlavor::Spark;
        let parts = match parts {
            // The catalog every lakehouse is in.
            [first, rest @ ..] if spark && first.eq_ignore_ascii_case("spark_catalog") => rest,
            all => all,
        };
        let said = format!("USE {}", parts.join("."));
        if self.home.sessions
            || parts
                .iter()
                .any(|p| p.trim().is_empty() || p.contains("$("))
        {
            // Which of the sessions it was is not followed.
            self.home.lose();
            self.note(UnknownReason::NotFollowed, &said, "", line);
            return;
        }
        let ws = self.home.workspace_id.clone();
        self.home.moved |= !parts.is_empty();
        let (store, schema) = match parts {
            [] => return,
            [name] => {
                let store = self.b.store_by_name(&ws, name);
                let here = self.home.store.as_ref().filter(|_| spark && !catalog);
                let known = here.is_some_and(|h| {
                    name.eq_ignore_ascii_case("dbo") || self.b.has_schema(h, name)
                });
                match store {
                    Some(_) if known => {
                        self.home.lose();
                        self.note(UnknownReason::Ambiguous, &said, "", line);
                        return;
                    }
                    None if here.is_some() => {
                        // A schema of this lakehouse, or, when nothing else
                        // says so, a lakehouse that was not read.
                        self.home.schema.clone_from(name);
                        self.home.unsure = !known;
                        if !known {
                            self.note(UnknownReason::OutsideSource, &said, "", line);
                        }
                        return;
                    }
                    store => (store, "dbo".to_string()),
                }
            }
            [lake, schema] => (self.b.store_by_name(&ws, lake), schema.clone()),
            [.., workspace, lake, schema] => (
                self.b
                    .workspace_by_name(workspace)
                    .and_then(|w| self.b.store_by_name(&w, lake)),
                schema.clone(),
            ),
        };
        self.home.lose();
        self.home.schema = schema;
        if store.is_none() {
            let named = &parts[..parts.len().max(2) - 1];
            self.home.outside = Some(named.join("."));
            self.note(UnknownReason::OutsideSource, &said, "", line);
        }
        self.home.store = store;
    }

    /// An expression on its own (`df.selectExpr`, `df.filter("…")`).
    pub fn read_expr(&mut self, sql: &str, scope: &Scope<'_>, usage: Usage) -> Field {
        let parsed = tokens(SqlFlavor::Spark, sql).and_then(|t| {
            let dialect = SparkSqlDialect {};
            let mut p = Parser::new(&dialect).with_tokens_with_locations(t);
            let item = p.parse_select_item().map_err(|e| e.to_string())?;
            if p.peek_token().token == Token::EOF {
                Ok(item)
            } else {
                Err("trailing text".to_string())
            }
        });
        self.at = self.line(1);
        let line = self.at;
        match parsed {
            Ok(SelectItem::UnnamedExpr(e)) => {
                let mut f = self.expr(&e, scope, usage);
                f.name = implied_name(&e);
                f.text = expression_text(&e);
                f
            }
            Ok(SelectItem::ExprWithAlias { expr, alias }) => {
                let mut f = self.expr(&expr, scope, usage);
                self.own_name(&alias);
                f.name = alias.value;
                f.text = expression_text(&expr);
                f
            }
            _ => {
                let mut gap = Gap::new(UnknownReason::NotParsed, sql, line);
                let mut around = Some(scope);
                while let Some(s) = around {
                    s.sources.iter().for_each(|s| gap.over(&s.rel));
                    around = s.parent;
                }
                let mut f = Field::named("");
                f.gaps.insert(gap);
                f
            }
        }
    }

    fn parse_query(&self, body: &[TokenWithSpan]) -> Result<Box<Query>, String> {
        let body = trim_semicolons(body);
        let run = |dialect: &dyn Dialect| {
            let mut p = Parser::new(dialect)
                .with_recursion_limit(MAX_DEPTH)
                .with_tokens_with_locations(body.to_vec());
            let q = p.parse_query().map_err(|e| e.to_string())?;
            // `OPTION (LABEL = '…')` is a hint, not part of the query.
            if p.peek_token().token == Token::EOF || is_word(body.get(p.index()), "OPTION") {
                Ok(q)
            } else {
                Err("trailing text".to_string())
            }
        };
        match self.home.flavor {
            SqlFlavor::Tsql => run(&MsSqlDialect {}),
            SqlFlavor::Spark => run(&SparkSqlDialect {}).or_else(|_| run(&DatabricksDialect {})),
        }
    }

    /// Runs every statement. An `END` left over from a block whose start
    /// could not be read does not end the module.
    fn whole_block(&mut self, t: &[TokenWithSpan], budget: &mut usize) {
        let mut i = 0;
        while i < t.len() && *budget > 0 {
            i = self.block(t, i, budget) + 1;
        }
    }

    /// Runs statements from `i` until the block's `END` or the end.
    fn block(&mut self, t: &[TokenWithSpan], mut i: usize, budget: &mut usize) -> usize {
        while i < t.len() && *budget > 0 {
            if is_word(t.get(i), "END") {
                return i;
            }
            i = self.step(t, i, budget);
        }
        i
    }

    /// Runs the statement at `i` and returns the index after it.
    fn step(&mut self, t: &[TokenWithSpan], i: usize, budget: &mut usize) -> usize {
        *budget = budget.saturating_sub(1);
        let line = self.line(t[i].span.start.line as u32);
        self.at = line;
        if self.depth > MAX_DEPTH || self.b.full() {
            self.unread(UnknownReason::Limit, &t[i..], line);
            return t.len();
        }
        let Some(first) = word(&t[i]).map(str::to_uppercase) else {
            return match t[i].token {
                Token::LParen => self.sql_statement(t, i, line),
                _ => i + 1,
            };
        };
        match first.as_str() {
            "BEGIN" => {
                if ["TRAN", "TRANSACTION", "DISTRIBUTED"]
                    .iter()
                    .any(|k| is_word(t.get(i + 1), k))
                {
                    return after_transaction(t, i + 1);
                }
                let handler = is_word(t.get(i + 1), "TRY") || is_word(t.get(i + 1), "CATCH");
                self.depth += 1;
                let end = self.block(t, if handler { i + 2 } else { i + 1 }, budget);
                self.depth -= 1;
                // `END`, then `TRY` or `CATCH` after a handler block.
                let mut after = end + 1;
                if handler && (is_word(t.get(after), "TRY") || is_word(t.get(after), "CATCH")) {
                    after += 1;
                }
                after
            }
            "COMMIT" | "ROLLBACK" | "SAVE" => after_transaction(t, i + 1),
            "IF" | "WHILE" => self.branch(t, i, first == "WHILE", budget),
            // An `ELSE` whose `IF` could not be read.
            "ELSE" => i + 1,
            "DECLARE" => self.declare(t, i, line),
            "SET" => self.set(t, i),
            "EXEC" | "EXECUTE" => self.exec(t, i, line),
            "CREATE" if is_word(t.get(i + 1), "TABLE") => self.create_table(t, i, line),
            "DROP" => {
                let end = boundary(t, i + 1);
                for tok in &t[i..end] {
                    if let Token::Word(w) = &tok.token
                        && w.value.starts_with('#')
                    {
                        self.locals.remove(&w.value.to_lowercase());
                    }
                }
                end
            }
            "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" => {
                if first == "UPDATE" && is_word(t.get(i + 1), "STATISTICS") {
                    return boundary(t, i + 1);
                }
                if first == "INSERT"
                    && let Some(end) = self.insert_exec(t, i, line)
                {
                    return end;
                }
                self.sql_statement(t, i, line)
            }
            "COPY" => {
                let end = boundary(t, i + 1);
                self.unread(UnknownReason::OutsideSource, &t[i..end], line);
                end
            }
            "TRUNCATE" => {
                let at = i + 1 + usize::from(is_word(t.get(i + 1), "TABLE"));
                let Some((name, next)) = dotted(t, at) else {
                    return boundary(t, i + 1).max(i + 1);
                };
                self.on(t[next - 1].span.start);
                if let Target::Local(key) = self.place(&name, line) {
                    self.empty_local(&key);
                }
                match closing(t, next + 1) {
                    Some(end) if is_word(t.get(next), "WITH") => end + 1,
                    _ => next,
                }
            }
            "RETURN" => {
                // A function's value. `RETURN` alone may be followed by
                // another statement on the next line.
                let value = t.get(i + 1).is_some_and(|n| {
                    n.token == Token::LParen
                        || n.span.start.line == t[i].span.start.line
                            && !matches!(n.token, Token::SemiColon)
                            && !word(n)
                                .is_some_and(|w| STARTERS.iter().any(|s| s.eq_ignore_ascii_case(w)))
                });
                match parse_tsql_expr(t, i + 1, t.len()) {
                    Some((e, next)) if value => {
                        let f = self.expr(&e, &Scope::default(), Usage::Identity);
                        self.report(&f);
                        next.max(i + 1)
                    }
                    _ if value => {
                        let end = boundary(t, i + 1).max(i + 1);
                        self.unread(UnknownReason::NotParsed, &t[i..end], line);
                        end
                    }
                    _ => i + 1,
                }
            }
            "ALTER" | "GRANT" | "DENY" | "REVOKE" | "CREATE" => self.ddl(t, i, line),
            "USE" => {
                match dotted(t, i + 1) {
                    Some((parts, _)) if parts.len() == 1 => self.move_to(&parts, false, line),
                    _ => self.lose_database(line),
                }
                boundary(t, i + 1).max(i + 1)
            }
            "PRINT" | "THROW" | "RAISERROR" | "WAITFOR" | "OPTION" | "BREAK" | "CONTINUE"
            | "GOTO" | "CLOSE" | "DEALLOCATE" | "OPEN" | "GO" => boundary(t, i + 1).max(i + 1),
            _ if is_tok(t.get(i + 1), &Token::Colon) => i + 2,
            _ => {
                let end = boundary(t, i + 1);
                self.unread(UnknownReason::NotParsed, &t[i..end], line);
                end
            }
        }
    }

    /// `IF … ELSE …` and `WHILE …`. Either branch may have run, so temp
    /// tables afterwards hold what both could have put there.
    fn branch(
        &mut self,
        t: &[TokenWithSpan],
        i: usize,
        repeats: bool,
        budget: &mut usize,
    ) -> usize {
        let line = self.line(t[i].span.start.line as u32);
        let body = match parse_tsql_expr(t, i + 1, t.len()) {
            Some((e, next)) => {
                let f = self.expr(&e, &Scope::default(), Usage::Filter);
                self.report(&f);
                next
            }
            None => {
                let end = boundary(t, i + 1);
                self.unread(UnknownReason::NotParsed, &t[i..end], line);
                return end;
            }
        };
        if body >= t.len() {
            return t.len();
        }
        self.depth += 1;
        let before = (self.locals.clone(), self.vars.clone());
        let home = self.home.clone();
        let mut after = self.step(t, body, budget);
        if repeats {
            self.step(t, body, budget);
        }
        let mut semis = after;
        while is_tok(t.get(semis), &Token::SemiColon) {
            semis += 1;
        }
        let taken = (self.locals.clone(), self.vars.clone());
        self.locals = before.0;
        self.vars = before.1;
        let there = std::mem::replace(&mut self.home, home);
        if !repeats && is_word(t.get(semis), "ELSE") && semis + 1 < t.len() {
            after = self.step(t, semis + 1, budget);
        }
        self.merge_branch(taken, line);
        self.home.merge(&there);
        self.depth -= 1;
        after
    }

    fn merge_branch(
        &mut self,
        other: (HashMap<String, Relation>, HashMap<String, Field>),
        line: u32,
    ) {
        for (name, rel) in other.0 {
            match self.locals.remove(&name) {
                Some(mine) if mine == rel => {
                    self.locals.insert(name, mine);
                }
                Some(mine) => {
                    let joined = if mine.fields.is_empty() && mine.closed() {
                        rel
                    } else {
                        mine.union_by_position(rel, line)
                    };
                    self.locals.insert(name, joined);
                }
                None => {
                    self.locals.insert(name, rel);
                }
            }
        }
        for (name, field) in other.1 {
            self.vars
                .entry(name)
                .and_modify(|mine| mine.absorb(&field, Usage::Identity))
                .or_insert(field);
        }
    }

    fn declare(&mut self, t: &[TokenWithSpan], i: usize, line: u32) -> usize {
        // DECLARE @t TABLE (…)
        let mut at = i + 2;
        if is_word(t.get(at), "AS") {
            at += 1;
        }
        if let Some(name) = t.get(i + 1).and_then(word).map(str::to_lowercase)
            && is_word(t.get(at), "TABLE")
            && is_tok(t.get(at + 1), &Token::LParen)
            && let Some(end) = closing(t, at + 1)
        {
            let names = table_columns(&t[at + 2..end]);
            self.own_names(&names);
            let rel = Relation {
                fields: names.into_iter().map(|n| Field::named(n.text)).collect(),
                ..Relation::default()
            };
            self.locals.insert(name, rel);
            return end + 1;
        }
        let end = boundary(t, i + 1);
        if t[i..end].iter().any(|t| is_word(Some(t), "CURSOR")) {
            self.unread(UnknownReason::NotFollowed, &t[i..end], line);
            return end;
        }
        // DECLARE @a int = (…), @b date = …
        let mut j = i + 1;
        let mut current: Option<String> = None;
        while j < end {
            match &t[j].token {
                Token::Word(w) if w.value.starts_with('@') => {
                    current = Some(w.value.to_lowercase());
                    j += 1;
                }
                Token::Eq => {
                    let Some((e, next)) = parse_tsql_expr(t, j + 1, end) else {
                        break;
                    };
                    let f = self.expr(&e, &Scope::default(), Usage::Identity);
                    if let Some(name) = current.take() {
                        self.vars.insert(name, f);
                    }
                    j = next.max(j + 1);
                }
                _ => j += 1,
            }
        }
        end.max(i + 1)
    }

    /// `SET @x = …`; session settings are skipped.
    fn set(&mut self, t: &[TokenWithSpan], i: usize) -> usize {
        let end = boundary(t, i + 1);
        if let Some(name) = t.get(i + 1).and_then(word).filter(|w| w.starts_with('@'))
            && let Some(eq) = (i + 2..end).find(|j| t[*j].token == Token::Eq)
            && let Some((e, next)) = parse_tsql_expr(t, eq + 1, t.len())
        {
            let f = self.expr(&e, &Scope::default(), Usage::Identity);
            self.vars.insert(name.to_lowercase(), f);
            return next.max(i + 1);
        }
        if t.get(i + 1)
            .and_then(word)
            .is_some_and(|w| w.starts_with('@'))
        {
            let line = self.line(t[i].span.start.line as u32);
            self.unread(UnknownReason::NotParsed, &t[i..end], line);
        }
        end.max(i + 1)
    }

    fn exec(&mut self, t: &[TokenWithSpan], i: usize, line: u32) -> usize {
        let end = boundary(t, i + 1);
        let mut at = i + 1;
        // EXEC @rc = dbo.p
        if t.get(at).and_then(word).is_some_and(|w| w.starts_with('@'))
            && is_tok(t.get(at + 1), &Token::Eq)
        {
            at += 2;
        }
        // What comes back through an OUTPUT parameter is not followed.
        for pair in t[i..end].windows(2) {
            if let [var, out] = pair
                && (is_word(Some(out), "OUTPUT") || is_word(Some(out), "OUT"))
                && let Some(v) = word(var).filter(|v| v.starts_with('@'))
            {
                let mut f = Field::named(v);
                f.gaps.insert(Gap::new(
                    UnknownReason::NotFollowed,
                    text_of(&t[i..end]),
                    line,
                ));
                self.vars.insert(v.to_lowercase(), f);
            }
        }
        let dynamic = is_tok(t.get(at), &Token::LParen);
        let name = dotted(t, at).map(|(parts, _)| parts).unwrap_or_default();
        let last = name.last().map(|n| n.to_lowercase()).unwrap_or_default();
        if dynamic || last == "sp_executesql" || last.starts_with('@') || last.is_empty() {
            // The text was built from strings: list the names seen in every
            // literal of the module, since the pieces are assembled above.
            let mut scan = text_up_to(&t[i..end], usize::MAX);
            let mut pieces = Vec::new();
            for tok in t.iter().take(end) {
                if let Token::SingleQuotedString(s) | Token::NationalStringLiteral(s) = &tok.token {
                    scan.push(' ');
                    scan.push_str(s);
                    pieces.push((
                        self.line(tok.span.start.line as u32),
                        self.line(tok.span.end.line as u32),
                    ));
                }
            }
            let subject = text_of(&t[i..end]);
            if let Some(at) = self.note(UnknownReason::Dynamic, &subject, &scan, line) {
                for (from, to) in pieces {
                    self.b.cover(self.process, at, from, to);
                }
            }
            return end;
        }
        if last == "sp_rename" {
            self.unread(UnknownReason::NotFollowed, &t[i..end], line);
            return end;
        }
        // Many teams name their own procedures `sp_…`, so only the names
        // SQL Server ships are passed over.
        let shipped = last.starts_with("xp_")
            || SYSTEM_PROCEDURES.iter().any(|p| last.starts_with(p))
            || name.len() >= 2 && name[name.len() - 2].eq_ignore_ascii_case("sys");
        if !shipped {
            self.call_routine(&name, line);
        }
        end
    }

    fn routine(&self, name: &[String]) -> Option<ProcessId> {
        let store = match name {
            [_, _, _] => self.b.store_by_name(&self.home.workspace_id, &name[0]),
            _ => self.home.store.clone(),
        };
        let schema = name
            .len()
            .checked_sub(2)
            .map_or("dbo".to_string(), |s| name[s].to_lowercase());
        let own = name.last().map(|n| n.to_lowercase()).unwrap_or_default();
        store
            .map(|s| self.b.canonical(&s))
            .and_then(|s| self.routines.get(&(s, schema, own)).copied())
    }

    /// Records a call to a stored procedure; one that was not read is a gap.
    pub fn call_routine(&mut self, name: &[String], line: u32) {
        match self.routine(name) {
            Some(callee) => self.b.call(self.process, Callee::Process(callee)),
            None => {
                let subject = format!("EXEC {}", name.join("."));
                self.note(UnknownReason::OutsideSource, &subject, "", line);
            }
        }
    }

    /// `INSERT INTO t EXEC p`: what the procedure returns is not followed.
    fn insert_exec(&mut self, t: &[TokenWithSpan], i: usize, line: u32) -> Option<usize> {
        let into = i + usize::from(is_word(t.get(i + 1), "INTO")) + 1;
        let (_, mut at) = dotted(t, into)?;
        if is_tok(t.get(at), &Token::LParen) {
            at = closing(t, at)? + 1;
        }
        if !is_word(t.get(at), "EXEC") && !is_word(t.get(at), "EXECUTE") {
            return None;
        }
        let end = self.exec(t, at, line);
        self.unread(UnknownReason::NotFollowed, &t[i..end], line);
        Some(end)
    }

    /// `CREATE TABLE t (…)` and `CREATE TABLE t [WITH (…)] AS SELECT …`.
    fn create_table(&mut self, t: &[TokenWithSpan], i: usize, line: u32) -> usize {
        let Some((name, mut at)) = dotted(t, i + 2) else {
            return boundary(t, i + 1);
        };
        let named = t[at - 1].span.start;
        let mut columns = Vec::new();
        let mut inside: &[TokenWithSpan] = &[];
        if is_tok(t.get(at), &Token::LParen)
            && let Some(end) = closing(t, at)
        {
            inside = &t[at + 1..end];
            columns = table_columns(inside);
            self.own_names(&columns);
            at = end + 1;
        }
        let mut options: &[TokenWithSpan] = &[];
        if is_word(t.get(at), "WITH")
            && is_tok(t.get(at + 1), &Token::LParen)
            && let Some(end) = closing(t, at + 1)
        {
            options = &t[at + 2..end];
            at = end + 1;
        }
        if is_word(t.get(at), "AS") && !is_word(t.get(at + 1), "CLONE") {
            return match parse_at(&MsSqlDialect {}, t, at + 1, |p| p.parse_query()) {
                Some((q, next)) => {
                    let rel = self.query(&q, None);
                    self.on(named);
                    self.create_from(&name, rel, line);
                    self.layout(&name, options, line);
                    next
                }
                None => {
                    let end = boundary(t, at + 2);
                    self.unread(UnknownReason::NotParsed, &t[i..end], line);
                    end
                }
            };
        }
        if is_word(t.get(at), "AS")
            && is_word(t.get(at + 2), "OF")
            && let Some((source, next)) = dotted(t, at + 3)
        {
            self.on(t[next - 1].span.start);
            let rel = self.clone_of(&source, line);
            self.on(named);
            self.create_from(&name, rel, line);
            return boundary(t, at);
        }
        if !columns.is_empty() {
            self.on(named);
            match self.place(&name, line) {
                Target::Local(key) => {
                    let fields = columns.into_iter().map(|n| Field::named(n.text)).collect();
                    self.locals.insert(
                        key,
                        Relation {
                            fields,
                            ..Relation::default()
                        },
                    );
                }
                Target::Stored(id) => {
                    self.b.set_known(id, &texts(&columns));
                    self.constraints(id, inside, line);
                    self.layout(&name, options, line);
                }
                Target::System | Target::Unplaced(_) => {}
            }
        }
        boundary(t, at.max(i + 1)).max(i + 1)
    }

    // ---- definitions that name columns -----------------------------------

    /// A table as the only thing names can belong to.
    fn over(rel: &Relation) -> Scope<'static> {
        Scope {
            sources: vec![Source {
                alias: None,
                path: Vec::new(),
                rel: rel.clone(),
                hidden: false,
            }],
            ..Scope::default()
        }
    }

    /// `a, [b c] DESC, d`: each names a column of `rel`.
    fn columns_in(&mut self, rel: &Relation, list: &[TokenWithSpan]) {
        for entry in entries(list) {
            for n in listed_names(&entry[..1]) {
                let line = self.line(n.line);
                self.spot = Some((line, n.col));
                let site = self.site(line);
                let f = resolved(find_in(self.b, rel, &n.text, site), &n.text, line);
                self.report(&f);
            }
        }
    }

    /// The bracketed list at `at`, if there is one, as columns of `rel`.
    /// Returns the index after it.
    fn list_at(&mut self, rel: &Relation, t: &[TokenWithSpan], at: usize) -> Option<usize> {
        if !is_tok(t.get(at), &Token::LParen) {
            return None;
        }
        let end = closing(t, at)?;
        self.columns_in(rel, &t[at + 1..end]);
        Some(end + 1)
    }

    /// An expression over one table: a `CHECK`, a filter, a computed column.
    fn condition(&mut self, rel: &Relation, t: &[TokenWithSpan], at: usize) -> Option<Field> {
        let line = t
            .get(at)
            .map_or(self.at, |t| self.line(t.span.start.line as u32));
        match parse_tsql_expr(t, at, t.len()) {
            Some((e, _)) => {
                let mut f = self.expr(&e, &Self::over(rel), Usage::Identity);
                f.text = expression_text(&e);
                self.report(&f);
                Some(f)
            }
            None => {
                self.unread(UnknownReason::NotParsed, &t[at.min(t.len())..], line);
                None
            }
        }
    }

    /// Keys, checks, indexes and computed columns of a `CREATE TABLE` or an
    /// `ALTER TABLE … ADD`.
    fn constraints(&mut self, id: DatasetId, inside: &[TokenWithSpan], line: u32) {
        let own = Relation::table(self.b, id);
        for e in entries(inside) {
            let table_level = is_constraint(e);
            if !table_level && is_word(e.get(1), "AS") {
                if let Some(f) = self.condition(&own, e, 2)
                    && let Some(n) = listed_names(&e[..1]).pop()
                {
                    let w = self.write(id, self.line(n.line));
                    self.b.write_field(w, &n.text, &f);
                }
                continue;
            }
            let mut i = usize::from(!table_level);
            while i < e.len() {
                if is_word(e.get(i), "REFERENCES")
                    && let Some((other, at)) = dotted(e, i + 1)
                {
                    self.on(e[at - 1].span.start);
                    let other = self.source_relation(&other, line);
                    i = self.list_at(&other, e, at).unwrap_or(at);
                } else if is_word(e.get(i), "CHECK") {
                    self.condition(&own, e, i + 1);
                    i = closing(e, i + 1).map_or(e.len(), |c| c + 1);
                } else if table_level && is_tok(e.get(i), &Token::LParen) {
                    i = self.list_at(&own, e, i).unwrap_or(e.len());
                } else if table_level && is_word(e.get(i), "WHERE") {
                    self.condition(&own, e, i + 1);
                    i = e.len();
                } else if table_level && is_word(e.get(i), "WITH") {
                    i = e.len();
                } else {
                    i += 1;
                }
            }
        }
    }

    /// `CLUSTER BY (a)`, `DISTRIBUTION = HASH(a)`, `PARTITIONED BY (a)`.
    fn layout(&mut self, table: &[String], options: &[TokenWithSpan], line: u32) {
        let mut rel = None;
        for i in 0..options.len() {
            let named = is_word(options.get(i), "HASH")
                || is_word(options.get(i), "BY")
                    && i > 0
                    && [
                        "CLUSTER",
                        "CLUSTERED",
                        "PARTITIONED",
                        "ZORDER",
                        "ORDER",
                        "SORTED",
                    ]
                    .iter()
                    .any(|w| is_word(options.get(i - 1), w))
                || is_word(options.get(i), "INDEX");
            if !named || !is_tok(options.get(i + 1), &Token::LParen) {
                continue;
            }
            if rel.is_none() {
                let Target::Stored(id) = self.place(table, line) else {
                    return;
                };
                rel = Some(Relation::table(self.b, id));
            }
            if let Some(rel) = &rel {
                self.list_at(rel, options, i + 1);
            }
        }
    }

    /// The parts of a Spark `CREATE TABLE` that say how it is stored.
    fn spark_layout(&mut self, piece: &[TokenWithSpan], line: u32) {
        if !is_word(piece.first(), "CREATE") && !is_word(piece.first(), "REPLACE") {
            return;
        }
        let Some(at) = piece.iter().take(8).position(|t| is_word(Some(t), "TABLE")) else {
            return;
        };
        let skip = if is_word(piece.get(at + 1), "IF") {
            4
        } else {
            1
        };
        if let Some((name, next)) = dotted(piece, at + skip) {
            let named = piece[next - 1].span.start;
            if is_tok(piece.get(next), &Token::LParen)
                && let Some(end) = closing(piece, next)
            {
                let own = table_columns(&piece[next + 1..end]);
                self.own_names(&own);
                self.on(named);
                if let Target::Stored(id) = self.place(&name, line) {
                    self.constraints(id, &piece[next + 1..end], line);
                }
            }
            self.layout(&name, &piece[next..], line);
        }
    }

    /// Spark statements that name columns without reading them. `false` when
    /// the piece is none of those.
    fn spark_ddl(&mut self, t: &[TokenWithSpan], line: u32) -> bool {
        let first = t.first().and_then(word).map(str::to_uppercase);
        let mut at = match first.as_deref() {
            Some("OPTIMIZE") => 1 + usize::from(is_word(t.get(1), "TABLE")),
            Some("ANALYZE") if is_word(t.get(1), "TABLE") => 2,
            Some("ALTER") if is_word(t.get(1), "TABLE") => 2,
            Some("DESCRIBE" | "DESC") => {
                let mut i = 1;
                while [
                    "TABLE",
                    "EXTENDED",
                    "FORMATTED",
                    "DETAIL",
                    "HISTORY",
                    "QUERY",
                ]
                .iter()
                .any(|w| is_word(t.get(i), w))
                {
                    i += 1;
                }
                i
            }
            _ => return false,
        };
        let Some((name, next)) = dotted(t, at) else {
            return matches!(first.as_deref(), Some("DESCRIBE" | "DESC"));
        };
        at = next;
        self.on(t[at - 1].span.start);
        let id = match self.place(&name, line) {
            Target::Stored(id) => id,
            Target::Unplaced(gap) => {
                let gap = Gap {
                    subject: text_of(t),
                    ..gap
                };
                self.b.gap(self.process, &gap, &text_up_to(t, usize::MAX));
                return true;
            }
            Target::Local(_) | Target::System => return true,
        };
        let rel = Relation::table(self.b, id);
        if first.as_deref() == Some("ALTER") {
            self.alter_table(&rel, id, t, at, t.len(), line);
            return true;
        }
        if matches!(first.as_deref(), Some("DESCRIBE" | "DESC")) {
            if matches!(t.get(at).map(|t| &t.token), Some(Token::Word(_))) {
                self.columns_in(&rel, &t[at..]);
            }
            return true;
        }
        while at < t.len() {
            if is_word(t.get(at), "WHERE") {
                self.condition(&rel, t, at + 1);
                at += 1;
            } else if is_word(t.get(at), "BY") || is_word(t.get(at), "COLUMNS") {
                if !is_word(at.checked_sub(1).and_then(|i| t.get(i)), "ALL") {
                    match self.list_at(&rel, t, at + 1) {
                        Some(next) => at = next,
                        None => {
                            self.columns_in(&rel, &t[at + 1..]);
                            at = t.len();
                        }
                    }
                }
                at += 1;
            } else {
                at += 1;
            }
        }
        true
    }

    /// `ALTER TABLE t …` from `at` to `end`.
    fn alter_table(
        &mut self,
        rel: &Relation,
        id: DatasetId,
        t: &[TokenWithSpan],
        at: usize,
        end: usize,
        line: u32,
    ) {
        let t = &t[..end];
        // `WITH CHECK ADD CONSTRAINT …`
        let mut at = at;
        while is_word(t.get(at), "WITH")
            || is_word(t.get(at), "CHECK")
            || is_word(t.get(at), "NOCHECK")
        {
            at += 1;
        }
        let verb = t.get(at).and_then(word).map(str::to_uppercase);
        let mut i = at + 1;
        let column = ["COLUMN", "COLUMNS"].iter().any(|w| is_word(t.get(i), w));
        i += usize::from(column);
        match verb.as_deref() {
            Some("ALTER" | "CHANGE" | "RENAME") if column || verb.as_deref() == Some("CHANGE") => {
                self.columns_in(rel, t.get(i..i + 1).unwrap_or_default());
                if let Some(e) = t.get(i + 1..) {
                    // The new name of a renamed column is not a reading.
                    let own: Vec<Name> = listed_names(e);
                    self.own_names(&own);
                }
            }
            Some("DROP") if column => {
                if is_word(t.get(i), "IF") {
                    i += 2;
                }
                if self.list_at(rel, t, i).is_none() {
                    let list = t.get(i..).unwrap_or_default();
                    let list = list
                        .iter()
                        .position(|t| t.token == Token::SemiColon)
                        .map_or(list, |s| &list[..s]);
                    self.columns_in(rel, list);
                }
            }
            Some("ADD") => {
                let body = t.get(i..).unwrap_or_default();
                let body = match (is_tok(body.first(), &Token::LParen), closing(body, 0)) {
                    (true, Some(close)) => &body[1..close],
                    _ => body,
                };
                let own = table_columns(body);
                self.own_names(&own);
                self.constraints(id, body, line);
            }
            Some("CLUSTER") => {
                self.list_at(rel, t, at + 2);
            }
            _ => {}
        }
    }

    /// `CREATE INDEX`, `CREATE STATISTICS`, `ALTER TABLE`, security policies
    /// and column grants: they name columns, and fail or stop holding without
    /// them.
    fn ddl(&mut self, t: &[TokenWithSpan], i: usize, line: u32) -> usize {
        let mut end = boundary(t, i + 1).max(i + 1);
        let first = t
            .get(i)
            .and_then(word)
            .map(str::to_uppercase)
            .unwrap_or_default();
        // `ALTER TABLE t ALTER COLUMN …` on two lines is one statement.
        if first == "ALTER" && is_word(t.get(i + 1), "TABLE") {
            if let Some((name, at)) = dotted(t, i + 2) {
                if end <= at + 1 {
                    end = boundary(t, at + 1).max(at + 1).min(t.len());
                }
                self.on(t[at - 1].span.start);
                if let Target::Stored(id) = self.place(&name, line) {
                    let rel = Relation::table(self.b, id);
                    self.alter_table(&rel, id, t, at, end, line);
                }
            }
            return end;
        }
        let words: Vec<String> = t[i..end]
            .iter()
            .take(6)
            .filter_map(|t| word(t).map(str::to_uppercase))
            .collect();
        let has = |w: &str| words.iter().any(|x| x == w);
        if has("SECURITY") && has("POLICY") {
            let mut j = i;
            while j < end {
                if is_word(t.get(j), "PREDICATE")
                    && let Some(on) = (j..end).find(|k| is_word(t.get(*k), "ON"))
                    && let Some((table, next)) = dotted(t, on + 1)
                {
                    self.on(t[next - 1].span.start);
                    let rel = self.source_relation(&table, line);
                    self.condition(&rel, &t[..on], j + 1);
                    j = on;
                }
                j += 1;
            }
            return end;
        }
        let grant = matches!(first.as_str(), "GRANT" | "DENY" | "REVOKE");
        if !grant && !(first == "CREATE" && (has("INDEX") || has("STATISTICS"))) {
            return end;
        }
        // `… ON [OBJECT::]dbo.orders (a, b)`
        let mut depth = 0usize;
        let on = (i..end).find(|j| {
            match t[*j].token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0 && is_word(t.get(*j), "ON")
        });
        let Some(on) = on else { return end };
        let mut at = on + 1;
        if is_tok(t.get(at + 1), &Token::DoubleColon) {
            if !is_word(t.get(at), "OBJECT") {
                return end;
            }
            at += 2;
        }
        let Some((table, mut at)) = dotted(t, at) else {
            return end;
        };
        self.on(t[at - 1].span.start);
        let lists: Vec<usize> = (i..on)
            .filter(|j| grant && is_tok(t.get(*j), &Token::LParen))
            .collect();
        if grant && lists.is_empty() && !is_tok(t.get(at), &Token::LParen) {
            // The whole table: no column is named.
            self.place(&table, line);
            return end;
        }
        let rel = match self.place(&table, line) {
            Target::Stored(id) => Relation::table(self.b, id),
            Target::Local(_) | Target::System => return end,
            Target::Unplaced(gap) => {
                self.b
                    .gap(self.process, &gap, &text_up_to(&t[i..end], usize::MAX));
                return end;
            }
        };
        for j in lists {
            self.list_at(&rel, t, j);
        }
        while at < end {
            if is_word(t.get(at), "WHERE") {
                self.condition(&rel, &t[..end], at + 1);
                break;
            }
            if is_word(t.get(at), "WITH") {
                break;
            }
            at = self.list_at(&rel, t, at).unwrap_or(at + 1);
        }
        end
    }

    fn clone_of(&mut self, source: &[String], line: u32) -> Relation {
        let rel = self.source_relation(source, line);
        let site = self.site(line);
        star(self.b, &[&rel], site)
    }

    /// A query's result becomes a new table.
    pub fn create_from(&mut self, name: &[String], rel: Relation, line: u32) {
        match self.place(name, line) {
            Target::Local(key) => {
                self.locals.insert(key, rel);
            }
            Target::Stored(id) => {
                let w = self.write(id, line);
                self.b.graph.made.insert(id);
                self.b.write_by_name(w, &rel);
            }
            Target::System => {}
            Target::Unplaced(gap) => {
                self.b.gap(self.process, &gap, "");
            }
        }
    }

    /// One statement for the SQL parser.
    fn sql_statement(&mut self, t: &[TokenWithSpan], i: usize, line: u32) -> usize {
        match parse_at(&MsSqlDialect {}, t, i, |p| p.parse_statement()) {
            Some((statement, next)) => {
                let mut end = next.max(i + 1);
                self.statement(&statement, line);
                if is_word(t.get(end), "OPTION")
                    && is_tok(t.get(end + 1), &Token::LParen)
                    && let Some(close) = closing(t, end + 1)
                {
                    end = close + 1;
                }
                end
            }
            None => {
                let end = boundary(t, i + 1);
                self.unread(UnknownReason::NotParsed, &t[i..end], line);
                end
            }
        }
    }

    // ---- statements ------------------------------------------------------

    /// Records what a value used on its own could not resolve.
    fn report(&mut self, f: &Field) {
        for gap in &f.gaps {
            self.b.gap(self.process, gap, "");
        }
    }

    fn report_relation(&mut self, rel: &Relation) {
        for f in &rel.fields {
            self.report(f);
        }
        for gap in &rel.row_gaps {
            self.b.gap(self.process, gap, "");
        }
        if let Some(gap) = &rel.opaque {
            self.b.gap(self.process, gap, "");
        }
    }

    pub fn statement(&mut self, s: &Statement, line: u32) -> Relation {
        match s {
            Statement::Query(q) => self.top_query(q, line),
            Statement::Insert(insert) => {
                self.insert(insert, line);
                Relation::quiet()
            }
            Statement::Update(update) => {
                self.update(update, line);
                Relation::quiet()
            }
            Statement::Delete(delete) => {
                self.delete(delete, line);
                Relation::quiet()
            }
            Statement::Merge(merge) => {
                self.merge(merge, line);
                Relation::quiet()
            }
            Statement::CreateTable(c) => {
                let name = ident(&c.name);
                if let Some(q) = &c.query {
                    let rel = self.query(q, None);
                    self.on(name_at(&c.name));
                    if c.temporary {
                        self.own_object(&c.name);
                        self.locals.insert(last(&c.name).to_lowercase(), rel);
                    } else {
                        self.create_from(&name, rel, line);
                    }
                } else if let Some(source) = c.clone.as_ref() {
                    self.on(name_at(source));
                    let rel = self.clone_of(&ident(source), line);
                    self.on(name_at(&c.name));
                    self.create_from(&name, rel, line);
                } else if !c.columns.is_empty()
                    && !matches!(c.like, Some(CreateTableLikeKind::Plain(_)))
                    && let Target::Stored(id) = {
                        self.on(name_at(&c.name));
                        self.place(&name, line)
                    }
                {
                    let columns: Vec<String> =
                        c.columns.iter().map(|c| c.name.value.clone()).collect();
                    self.b.set_known(id, &columns);
                }
                Relation::quiet()
            }
            Statement::CreateView(v) => {
                for c in &v.columns {
                    self.own_name(&c.name);
                }
                let names: Vec<String> = v.columns.iter().map(|c| c.name.value.clone()).collect();
                let rel = self.query(&v.query, None).rename_all(&names, line);
                if v.temporary {
                    self.own_object(&v.name);
                    self.locals.insert(last(&v.name).to_lowercase(), rel);
                } else {
                    let name = ident(&v.name);
                    self.on(name_at(&v.name));
                    if let Target::Stored(id) = self.place(&name, line) {
                        self.b.graph.datasets[id as usize].kind = DatasetKind::View;
                    }
                    self.create_from(&name, rel, line);
                }
                Relation::quiet()
            }
            Statement::Cache {
                table_name,
                query: Some(q),
                ..
            } => {
                let rel = self.query(q, None);
                self.own_object(table_name);
                self.locals.insert(last(table_name).to_lowercase(), rel);
                Relation::quiet()
            }
            Statement::CopyIntoSnowflake { .. } | Statement::LoadData { .. } => {
                let text = s.to_string();
                self.note(UnknownReason::OutsideSource, &text, &text, line);
                Relation::quiet()
            }
            Statement::CreateSchema { .. }
            | Statement::CreateDatabase { .. }
            | Statement::Drop { .. }
            | Statement::Truncate { .. }
            | Statement::UNCache { .. }
            | Statement::Comment { .. } => Relation::quiet(),
            _ => {
                let text = s.to_string();
                self.note(UnknownReason::NotFollowed, &text, &text, line);
                Relation::quiet()
            }
        }
    }

    fn top_query(&mut self, q: &Query, line: u32) -> Relation {
        let rel = self.query(q, None);
        if let SetExpr::Select(select) = q.body.as_ref()
            && let Some(into) = &select.into
            && let Some(name) = into.targets.first().and_then(expr_name)
        {
            self.create_from(&name, rel, line);
            return Relation::quiet();
        }
        // SELECT @x = col FROM …
        let assigns = rel.fields.iter().any(|f| f.name.starts_with('@'));
        if assigns {
            for f in &rel.fields {
                let mut f = f.clone();
                for (n, u) in &rel.rows {
                    super::relation::add_origin(&mut f.origins, *n, *u);
                }
                self.vars.insert(f.name.to_lowercase(), f);
            }
            return Relation::quiet();
        }
        self.report_relation(&rel);
        rel
    }

    fn insert(&mut self, insert: &Insert, line: u32) {
        let Some(source) = &insert.source else {
            return;
        };
        // INSERT … VALUES with only constants says nothing about lineage.
        let rel = self.query(source, None);
        let TableObject::TableName(name) = &insert.table else {
            self.note(
                UnknownReason::NotFollowed,
                &insert.table.to_string(),
                "",
                line,
            );
            return;
        };
        let columns: Vec<String> = insert.columns.iter().map(last).collect();
        let parts = ident(name);
        let at = self.on(name_at(name));
        let placed = self.place(&parts, at);
        let own = match &placed {
            Target::Stored(id) => Relation::table(self.b, *id),
            Target::Local(key) => self.locals.get(key).cloned().unwrap_or_default(),
            Target::System => Relation::quiet(),
            Target::Unplaced(gap) => Relation {
                opaque: Some(gap.clone()),
                ..Relation::default()
            },
        };
        for c in &insert.columns {
            // A target column that is gone fails the insert.
            let site = {
                let at = self.on(name_at(c));
                self.site(at)
            };
            find_in(self.b, &own, &last(c), site);
        }
        if columns.is_empty() && !insert.by_name {
            // By position: every column of the table has its place.
            for node in own
                .nodes()
                .filter(|_| own.base.is_some())
                .collect::<Vec<_>>()
            {
                self.b.column_use(node, self.process, line, false);
            }
        }
        if let Some(o) = &insert.output {
            self.output(o, &own, &Scope::default(), line);
        }
        match placed {
            Target::Local(key) => self.insert_local(&key, columns, rel, line),
            Target::Stored(id) => {
                let w = self.write(id, line);
                if insert.by_name {
                    self.b.write_by_name(w, &rel);
                } else {
                    self.b
                        .write_by_position(w, (!columns.is_empty()).then_some(columns), &rel);
                }
            }
            Target::System => {}
            Target::Unplaced(gap) => {
                self.b.gap(self.process, &gap, &columns.join(" "));
            }
        }
    }

    /// `OUTPUT inserted.a, deleted.b [INTO t (…)]`.
    fn output(&mut self, o: &OutputClause, own: &Relation, scope: &Scope<'_>, line: u32) {
        let (items, into) = match o {
            OutputClause::Output {
                select_items,
                into_table,
                ..
            } => (select_items, into_table.as_ref()),
            OutputClause::Returning { select_items, .. } => (select_items, None),
        };
        let mut sources = scope.sources.clone();
        for name in ["inserted", "deleted"] {
            let mut rel = own.clone();
            rel.rows.clear();
            rel.row_gaps.clear();
            sources.push(Source {
                alias: Some(name.into()),
                path: Vec::new(),
                rel,
                hidden: false,
            });
        }
        let scope = Scope {
            sources,
            ..Scope::default()
        };
        let mut rel = Relation::default();
        for item in items {
            // `$action` is not a column.
            if let SelectItem::UnnamedExpr(Expr::Identifier(i))
            | SelectItem::ExprWithAlias {
                expr: Expr::Identifier(i),
                ..
            } = item
                && i.value.starts_with('$')
            {
                rel.fields.push(Field::named(&i.value));
                continue;
            }
            self.select_item_in(item, &[], &scope, &mut rel);
        }
        self.report_relation(&rel);
        let Some(into) = into else { return };
        let target = into.targets.first().map(|e| match e {
            Expr::Function(f) => (
                Some(ident(&f.name)),
                function_args(f)
                    .iter()
                    .filter_map(arg_expr)
                    .filter_map(|e| match e {
                        Expr::Identifier(i) => Some(i.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            e => (expr_name(e), Vec::new()),
        });
        let Some((Some(name), list)) = target else {
            let text = o.to_string();
            self.note(UnknownReason::NotFollowed, &text, &text, line);
            return;
        };
        for i in &list {
            self.own_name(i);
        }
        let columns: Vec<String> = list.into_iter().map(|i| i.value).collect();
        match self.place(&name, line) {
            Target::Local(key) => self.insert_local(&key, columns, rel, line),
            Target::Stored(id) => {
                for c in &columns {
                    let node = self.b.column(id, c);
                    self.b.column_use(node, self.process, line, false);
                }
                let w = self.write(id, line);
                self.b
                    .write_by_position(w, (!columns.is_empty()).then_some(columns), &rel);
            }
            Target::System => {}
            Target::Unplaced(gap) => {
                self.b.gap(self.process, &gap, "");
            }
        }
    }

    fn insert_local(&mut self, key: &str, columns: Vec<String>, rel: Relation, line: u32) {
        let mut mine = self.locals.get(key).cloned().unwrap_or_default();
        let columns = if columns.is_empty() && mine.closed() {
            mine.fields.iter().map(|f| f.name.clone()).collect()
        } else {
            columns
        };
        if columns.is_empty() || !rel.closed() || columns.len() != rel.fields.len() {
            let mut gap = rel.opaque.clone().unwrap_or_else(|| {
                Gap::new(
                    UnknownReason::ColumnsNotKnown,
                    format!("INSERT INTO {key}"),
                    line,
                )
            });
            gap.over(&rel);
            gap.over(&mine);
            mine.opaque = Some(gap.clone());
            // What was listed may since hold rows from the unread insert.
            for f in &mut mine.fields {
                f.gaps.insert(gap.clone());
            }
        } else {
            for (name, field) in columns.iter().zip(&rel.fields) {
                let lower = name.to_lowercase();
                match mine
                    .fields
                    .iter_mut()
                    .find(|f| f.name.to_lowercase() == lower)
                {
                    Some(slot) => slot.absorb(field, Usage::Identity),
                    None => {
                        let mut f = Field::named(name.clone());
                        f.absorb(field, Usage::Identity);
                        mine.fields.push(f);
                    }
                }
            }
        }
        mine.absorb_rows_from(&rel.rows, &rel.row_gaps);
        mine.base = None;
        self.locals.insert(key.to_string(), mine);
    }

    /// `TRUNCATE` or an unfiltered `DELETE`: the temp table keeps its columns
    /// and holds nothing any more.
    fn empty_local(&mut self, key: &str) {
        if let Some(rel) = self.locals.get_mut(key)
            && rel.closed()
        {
            rel.rows.clear();
            rel.row_gaps.clear();
            for f in &mut rel.fields {
                f.origins.clear();
                f.gaps.clear();
                f.text.clear();
            }
        }
    }

    fn update(&mut self, update: &Update, line: u32) {
        let mut scope = Scope::default();
        let from = match &update.from {
            Some(UpdateTableFromKind::BeforeSet(f) | UpdateTableFromKind::AfterSet(f)) => {
                f.as_slice()
            }
            None => &[],
        };
        for twj in from {
            self.read_from(twj, &mut scope);
        }
        // `UPDATE t … FROM dbo.orders t`: the target is an alias in FROM.
        let parts = match &update.table.relation {
            TableFactor::Table { name, .. } => ident(name),
            other => {
                self.note(UnknownReason::NotFollowed, &other.to_string(), "", line);
                return;
            }
        };
        let aliased = if parts.len() == 1 {
            scope.by_alias(&parts[0]).map(|s| s.rel.clone())
        } else {
            scope.by_path(&parts).map(|s| s.rel.clone())
        };
        let from_names_target = aliased.is_some();
        let target_rel = match aliased {
            Some(rel) => rel,
            None => {
                self.read_from(&update.table, &mut scope);
                match scope.sources.last() {
                    Some(s) => s.rel.clone(),
                    None => return,
                }
            }
        };
        let local = if from_names_target {
            from.iter()
                .flat_map(|t| {
                    std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation))
                })
                .find_map(|f| match f {
                    TableFactor::Table {
                        name,
                        alias: Some(a),
                        ..
                    } if parts.len() == 1 && a.name.value.eq_ignore_ascii_case(&parts[0]) => {
                        Some(ident(name))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| parts.clone())
        } else {
            parts.clone()
        };
        let mut rows = Field::default();
        if let Some(w) = &update.selection {
            rows.absorb(&self.expr(w, &scope, Usage::Filter), Usage::Identity);
        }
        for s in &scope.sources {
            for (n, u) in &s.rel.rows {
                super::relation::add_origin(&mut rows.origins, *n, *u);
            }
            rows.gaps.extend(s.rel.row_gaps.iter().cloned());
        }
        let sets: Vec<(Vec<ObjectName>, Expr)> = update
            .assignments
            .iter()
            .map(|a| match &a.target {
                AssignmentTarget::ColumnName(n) => (vec![n.clone()], a.value.clone()),
                AssignmentTarget::Tuple(n) => (n.clone(), a.value.clone()),
            })
            .collect();
        for (targets, value) in sets {
            let mut f = self.expr(&value, &scope, Usage::Identity);
            f.text = expression_text(&value);
            f.absorb(&rows, Usage::Identity);
            for name in &targets {
                self.own_qualifier(name);
                let line = self.on(name_at(name));
                self.assign(&local, &target_rel, &last(name), f.clone(), line);
            }
        }
        if let Some(o) = &update.output {
            self.output(o, &target_rel, &scope, line);
        }
    }

    /// Writes one assigned column of an updated or merged target.
    fn assign(
        &mut self,
        target: &[String],
        target_rel: &Relation,
        column: &str,
        field: Field,
        line: u32,
    ) {
        if column.starts_with('@') {
            self.vars.insert(column.to_lowercase(), field);
            return;
        }
        let site = self.spot(line);
        self.b.saw(self.process, column, line, site);
        if let Some(id) = target_rel.base {
            let node = self.b.column(id, column);
            self.b.column_use(node, self.process, line, false);
            let w = self.write(id, line);
            self.b.write_field(w, column, &field);
            return;
        }
        if let [name] = target
            && let Some(mine) = self.locals.get_mut(&name.to_lowercase())
        {
            let lower = column.to_lowercase();
            if let Some(slot) = mine
                .fields
                .iter_mut()
                .find(|f| f.name.to_lowercase() == lower)
            {
                slot.absorb(&field, Usage::Identity);
            } else {
                mine.set(Field {
                    name: column.to_string(),
                    ..field
                });
            }
            return;
        }
        // An updatable CTE or derived table: the write lands on the one
        // stored column behind the name.
        let line_site = self.site(line);
        if let Lookup::One(own) = find_in(self.b, target_rel, column, line_site)
            && own.origins.len() == 1
            && let Some((node, Usage::Identity)) = own.origins.iter().next()
        {
            let n = self.b.graph.nodes[*node as usize].clone();
            let w = self.write(n.dataset, line);
            self.b.write_field(w, &n.name, &field);
            return;
        }
        self.note(UnknownReason::NotFollowed, column, &target.join("."), line);
    }

    fn delete(&mut self, delete: &Delete, line: u32) {
        let mut scope = Scope::default();
        let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = &delete.from;
        if let ([only], None, None) = (from.as_slice(), &delete.selection, &delete.limit)
            && let TableFactor::Table { name, .. } = &only.relation
            && only.joins.is_empty()
            && let Target::Local(key) = {
                self.on(name_at(name));
                self.place(&ident(name), line)
            }
        {
            self.empty_local(&key);
            return;
        }
        for twj in from.iter().chain(delete.using.iter().flatten()) {
            self.read_from(twj, &mut scope);
        }
        let mut rows = Relation::default();
        for s in &scope.sources {
            rows.absorb_rows_from(&s.rel.rows, &s.rel.row_gaps);
        }
        if let Some(w) = &delete.selection {
            let f = self.expr(w, &scope, Usage::Filter);
            rows.influence(&f, Usage::Filter);
        }
        let named = delete.tables.first().map(ident);
        let target = match &named {
            Some(parts) if parts.len() == 1 => scope.by_alias(&parts[0]).and_then(|s| s.rel.base),
            Some(parts) => scope.by_path(parts).and_then(|s| s.rel.base),
            None => scope.sources.first().and_then(|s| s.rel.base),
        };
        if let Some(o) = &delete.output {
            let own = match target {
                Some(id) => Relation::table(self.b, id),
                None => scope
                    .sources
                    .first()
                    .map(|s| s.rel.clone())
                    .unwrap_or_default(),
            };
            self.output(o, &own, &scope, line);
        }
        match target {
            Some(id) => {
                let w = self.write(id, line);
                self.b.write_rows(w, &rows);
            }
            None => {
                for gap in rows.row_gaps.clone() {
                    self.b.gap(self.process, &gap, "");
                }
            }
        }
    }

    fn merge(&mut self, m: &Merge, line: u32) {
        let mut scope = Scope::default();
        self.factor(&m.table, &mut scope, false);
        let Some(target) = scope.sources.first().cloned() else {
            return;
        };
        let target_name = match &m.table {
            TableFactor::Table { name, .. } => ident(name),
            _ => Vec::new(),
        };
        self.factor(&m.source, &mut scope, false);
        let Some(source) = scope.sources.last().map(|s| s.rel.clone()) else {
            return;
        };
        let on = self.expr(&m.on, &scope, Usage::Join);
        let mut rows = Relation::default();
        rows.influence(&on, Usage::Join);
        rows.absorb_rows_from(&source.rows, &source.row_gaps);
        // An insert may only name the source.
        let insert_scope = Scope {
            sources: scope.sources[1..].to_vec(),
            ..Scope::default()
        };
        for clause in &m.clauses {
            if let Some(p) = &clause.predicate {
                let f = self.expr(p, &scope, Usage::Filter);
                rows.influence(&f, Usage::Filter);
            }
            match &clause.action {
                MergeAction::Update(u) => match &u.kind {
                    MergeUpdateKind::Set(assignments) => {
                        for a in assignments {
                            let mut f = self.expr(&a.value, &scope, Usage::Identity);
                            f.text = expression_text(&a.value);
                            let names = match &a.target {
                                AssignmentTarget::ColumnName(n) => std::slice::from_ref(n),
                                AssignmentTarget::Tuple(n) => n.as_slice(),
                            };
                            for n in names {
                                self.own_qualifier(n);
                                let line = self.on(name_at(n));
                                self.assign(&target_name, &target.rel, &last(n), f.clone(), line);
                            }
                        }
                    }
                    MergeUpdateKind::Wildcard => {
                        self.merge_star(&target_name, &target.rel, &source, line);
                    }
                },
                MergeAction::Insert(i) => match &i.kind {
                    MergeInsertKind::Values(values) => {
                        let known = target
                            .rel
                            .closed()
                            .then(|| target.rel.fields.iter().map(|f| f.name.clone()).collect());
                        let columns: Option<Vec<(String, Option<Location>)>> = if i
                            .columns
                            .is_empty()
                        {
                            known.map(|k: Vec<String>| k.into_iter().map(|n| (n, None)).collect())
                        } else {
                            let at = |n| (last(n), Some(name_at(n)));
                            Some(i.columns.iter().map(at).collect())
                        };
                        let value_rows: Vec<&[Expr]> = values.rows.iter().map(|r| &r[..]).collect();
                        for row in value_rows {
                            match &columns {
                                Some(c) if c.len() == row.len() => {
                                    for ((name, at), e) in c.iter().zip(row) {
                                        let mut f = self.expr(e, &insert_scope, Usage::Identity);
                                        f.text = expression_text(e);
                                        let line = at.map_or(line, |at| self.on(at));
                                        self.assign(&target_name, &target.rel, name, f, line);
                                    }
                                }
                                _ => {
                                    let text = i.to_string();
                                    self.note(UnknownReason::ColumnsNotKnown, &text, &text, line);
                                }
                            }
                        }
                    }
                    MergeInsertKind::Row | MergeInsertKind::Wildcard => {
                        self.merge_star(&target_name, &target.rel, &source, line);
                    }
                },
                MergeAction::Delete { .. } | MergeAction::DoNothing { .. } => {}
            }
        }
        if let Some(o) = &m.output {
            self.output(o, &target.rel, &scope, line);
        }
        if let Some(id) = target.rel.base {
            let w = self.write(id, line);
            self.b.write_rows(w, &rows);
        } else {
            for gap in rows.row_gaps.clone() {
                self.b.gap(self.process, &gap, "");
            }
        }
    }

    /// Delta's `UPDATE SET *` and `INSERT *`: same names on both sides.
    fn merge_star(
        &mut self,
        target: &[String],
        target_rel: &Relation,
        source: &Relation,
        line: u32,
    ) {
        let site = self.site(line);
        let mut all = star(self.b, &[source], site);
        // A source column the target does not have is left out.
        if target_rel.closed() && !target_rel.fields.is_empty() {
            all.fields.retain(|f| {
                target_rel
                    .fields
                    .iter()
                    .any(|t| t.name.eq_ignore_ascii_case(&f.name))
            });
        }
        if let Some(id) = target_rel.base {
            let w = self.write(id, line);
            self.b.write_by_name(w, &all);
        } else {
            for f in all.fields {
                let name = f.name.clone();
                self.assign(target, target_rel, &name, f, line);
            }
        }
    }

    // ---- queries ---------------------------------------------------------

    pub fn query(&mut self, q: &Query, parent: Option<&Scope<'_>>) -> Relation {
        if self.depth > MAX_DEPTH {
            return Relation::opaque(UnknownReason::Limit, "nested query", self.here());
        }
        self.depth += 1;
        let pushed = q.with.is_some();
        if let Some(with) = &q.with {
            self.ctes.push(HashMap::new());
            for cte in &with.cte_tables {
                self.cte(&cte.alias, &cte.query, with.recursive);
            }
        }
        let mut rel = match q.body.as_ref() {
            SetExpr::Select(s) => self.select(s, q, parent),
            other => {
                let mut rel = self.set_expr(other, parent);
                if let Some(order) = &q.order_by
                    && let OrderByKind::Expressions(list) = &order.kind
                {
                    let scope = Scope {
                        aliases: rel.fields.clone(),
                        ..Scope::default()
                    };
                    if rel.closed() {
                        for o in list {
                            let f = self.expr(&o.expr, &scope, Usage::Sort);
                            rel.influence(&f, Usage::Sort);
                        }
                    }
                }
                rel
            }
        };
        if !q.pipe_operators.is_empty() {
            rel = Relation::opaque(
                UnknownReason::NotFollowed,
                q.pipe_operators
                    .iter()
                    .map(|p| format!("|> {p}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                self.here(),
            );
        }
        if pushed {
            self.ctes.pop();
        }
        self.depth -= 1;
        rel
    }

    fn alias_names(&mut self, alias: &TableAlias) {
        self.own_name(&alias.name);
        for c in &alias.columns {
            self.own_name(&c.name);
        }
    }

    fn cte(&mut self, alias: &TableAlias, q: &Query, recursive: bool) {
        let name = alias.name.value.to_lowercase();
        self.alias_names(alias);
        let columns: Vec<String> = alias.columns.iter().map(|c| c.name.value.clone()).collect();
        let line = self.on(alias.name.span.start);
        // A CTE that reads itself is anchored on its first branch.
        let own_reference = self.home.flavor == SqlFlavor::Tsql || recursive;
        let rel = match q.body.as_ref() {
            SetExpr::SetOperation {
                left,
                op: SetOperator::Union,
                right,
                ..
            } if own_reference && q.with.is_none() => {
                let anchor = self.set_expr(left, None).rename_all(&columns, line);
                self.bind_cte(&name, anchor.clone());
                let step = self.set_expr(right, None);
                anchor.union_by_position(step, line)
            }
            _ => self.query(q, None).rename_all(&columns, line),
        };
        self.bind_cte(&name, rel);
    }

    fn bind_cte(&mut self, name: &str, rel: Relation) {
        if let Some(top) = self.ctes.last_mut() {
            top.insert(name.to_string(), rel);
        }
    }

    fn set_expr(&mut self, e: &SetExpr, parent: Option<&Scope<'_>>) -> Relation {
        if self.depth > MAX_DEPTH {
            return Relation::opaque(UnknownReason::Limit, "nested query", self.here());
        }
        self.depth += 1;
        let line = self.here();
        let rel = match e {
            SetExpr::Select(s) => {
                let bare = Query {
                    with: None,
                    body: Box::new(SetExpr::Values(sqlparser::ast::Values {
                        explicit_row: false,
                        value_keyword: false,
                        rows: Vec::new(),
                    })),
                    order_by: None,
                    limit_clause: None,
                    fetch: None,
                    locks: Vec::new(),
                    for_clause: None,
                    settings: None,
                    format_clause: None,
                    pipe_operators: Vec::new(),
                };
                self.select(s, &bare, parent)
            }
            SetExpr::Query(q) => self.query(q, parent),
            SetExpr::SetOperation {
                left,
                op,
                right,
                set_quantifier,
            } => {
                let l = self.set_expr(left, parent);
                let r = self.set_expr(right, parent);
                let by_name = matches!(
                    set_quantifier,
                    SetQuantifier::ByName
                        | SetQuantifier::AllByName
                        | SetQuantifier::DistinctByName
                );
                match op {
                    SetOperator::Union if by_name => l.union_by_name(self.b, r, false),
                    SetOperator::Union => l.union_by_position(r, line),
                    // EXCEPT and INTERSECT return the left rows, chosen by
                    // the right side.
                    SetOperator::Except | SetOperator::Minus | SetOperator::Intersect => {
                        let mut l = l;
                        l.absorb_rows_from(&r.rows, &r.row_gaps);
                        for f in &r.fields {
                            l.influence(f, Usage::Filter);
                        }
                        l.base = None;
                        l
                    }
                }
            }
            SetExpr::Values(v) => {
                let scope = Scope::default();
                let mut rel = Relation::default();
                for row in &v.rows {
                    for (i, e) in row.iter().enumerate() {
                        let f = self.expr(e, &scope, Usage::Identity);
                        if rel.fields.len() <= i {
                            rel.fields.push(Field::named(format!("col{}", i + 1)));
                        }
                        rel.fields[i].absorb(&f, Usage::Identity);
                    }
                }
                rel
            }
            SetExpr::Insert(s) | SetExpr::Update(s) | SetExpr::Delete(s) | SetExpr::Merge(s) => {
                self.statement(s, line)
            }
            SetExpr::Table(t) => {
                let parts: Vec<String> = t
                    .schema_name
                    .iter()
                    .chain(t.table_name.iter())
                    .map(|i| i.value.clone())
                    .collect();
                self.clone_of(&parts, line)
            }
        };
        self.depth -= 1;
        rel
    }

    fn select(&mut self, s: &Select, q: &Query, parent: Option<&Scope<'_>>) -> Relation {
        let mut scope = Scope {
            parent,
            ..Scope::default()
        };
        for twj in &s.from {
            self.read_from(twj, &mut scope);
        }
        for lv in &s.lateral_views {
            let line = self.on(name_at(&lv.lateral_view_name));
            let f = self.expr(&lv.lateral_view, &scope, Usage::Transformation);
            for i in &lv.lateral_col_alias {
                self.own_name(i);
            }
            let names: Vec<String> = lv
                .lateral_col_alias
                .iter()
                .map(|i| i.value.clone())
                .collect();
            let rel = if names.is_empty() {
                Relation::opaque(
                    UnknownReason::ColumnsNotKnown,
                    lv.lateral_view.to_string(),
                    line,
                )
            } else {
                Relation {
                    fields: names
                        .into_iter()
                        .map(|n| Field {
                            name: n,
                            ..f.clone()
                        })
                        .collect(),
                    ..Relation::default()
                }
            };
            scope.sources.push(Source {
                alias: Some(last(&lv.lateral_view_name).to_lowercase()),
                path: Vec::new(),
                rel,
                hidden: false,
            });
        }

        let mut out = Relation::default();
        for item in &s.projection {
            self.select_item_in(item, &s.named_window, &scope, &mut out);
        }
        for src in &scope.sources {
            out.absorb_rows_from(&src.rel.rows, &src.rel.row_gaps);
        }
        for e in s.prewhere.iter().chain(&s.selection) {
            let f = self.expr(e, &scope, Usage::Filter);
            out.influence(&f, Usage::Filter);
        }
        let named: Vec<Field> = out
            .fields
            .iter()
            .filter(|f| !f.name.is_empty())
            .cloned()
            .collect();
        // Spark lets GROUP BY and HAVING name a select-list alias; T-SQL
        // only ORDER BY.
        if self.home.flavor == SqlFlavor::Spark {
            scope.aliases.clone_from(&named);
        }
        let mut group: Vec<&Expr> = Vec::new();
        if let GroupByExpr::Expressions(list, _) = &s.group_by {
            group.extend(list);
        }
        for e in group {
            // GROUP BY 1 names a select-list position.
            if let Some(ix) = ordinal(e) {
                if let Some(f) = out.fields.get(ix).cloned() {
                    out.influence(&f, Usage::GroupBy);
                }
                continue;
            }
            let f = self.expr(e, &scope, Usage::GroupBy);
            out.influence(&f, Usage::GroupBy);
        }
        if let GroupByExpr::All(_) = &s.group_by {
            for f in named
                .iter()
                .filter(|f| f.origins.values().all(|u| *u != Usage::Aggregation))
            {
                out.influence(f, Usage::GroupBy);
            }
        }
        if let Some(e) = &s.having {
            let f = self.expr(e, &scope, Usage::Filter);
            out.influence(&f, Usage::Filter);
        }
        if let Some(e) = &s.qualify {
            scope.aliases.clone_from(&named);
            let f = self.expr(e, &scope, Usage::Window);
            out.influence(&f, Usage::Window);
        }
        if let Some(order) = &q.order_by
            && let OrderByKind::Expressions(list) = &order.kind
        {
            scope.aliases.clone_from(&named);
            for o in list {
                if let Some(ix) = ordinal(&o.expr) {
                    if let Some(f) = out.fields.get(ix).cloned() {
                        out.influence(&f, Usage::Sort);
                    }
                    continue;
                }
                // A select-list name wins over a source column here.
                if let Expr::Identifier(i) = &o.expr
                    && let Some(f) = named.iter().find(|f| f.name.eq_ignore_ascii_case(&i.value))
                {
                    self.own_name(i);
                    out.influence(f, Usage::Sort);
                    continue;
                }
                let f = self.expr(&o.expr, &scope, Usage::Sort);
                out.influence(&f, Usage::Sort);
            }
        }
        out
    }

    fn select_item_in(
        &mut self,
        item: &SelectItem,
        windows: &[NamedWindowDefinition],
        scope: &Scope<'_>,
        out: &mut Relation,
    ) {
        match item {
            SelectItem::UnnamedExpr(e) => {
                let mut f = self.expr_in(e, scope, Usage::Identity, windows);
                f.name = implied_name(e);
                f.text = expression_text(e);
                out.fields.push(f);
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                let mut f = self.expr_in(expr, scope, Usage::Identity, windows);
                f.name.clone_from(&alias.value);
                f.text = expression_text(expr);
                self.own_name(alias);
                out.fields.push(f);
            }
            SelectItem::ExprWithAliases { expr, aliases } => {
                let f = self.expr_in(expr, scope, Usage::Transformation, windows);
                for a in aliases {
                    self.own_name(a);
                    out.fields.push(Field {
                        name: a.value.clone(),
                        ..f.clone()
                    });
                }
            }
            SelectItem::Wildcard(options) => {
                let rels: Vec<Relation> = scope
                    .sources
                    .iter()
                    .filter(|s| !s.hidden)
                    .map(|s| s.rel.clone())
                    .collect();
                self.wildcard(&rels, options, scope, out);
            }
            SelectItem::QualifiedWildcard(kind, options) => {
                let found = match kind {
                    SelectItemQualifiedWildcardKind::ObjectName(name) => {
                        self.own_object(name);
                        let parts = ident(name);
                        let src = if parts.len() == 1 {
                            scope.by_alias(&parts[0])
                        } else {
                            scope.by_path(&parts)
                        };
                        src.map(|s| s.rel.clone())
                    }
                    SelectItemQualifiedWildcardKind::Expr(_) => None,
                };
                let rel = found.unwrap_or_else(|| {
                    Relation::opaque(UnknownReason::NotFollowed, item.to_string(), self.here())
                });
                self.wildcard(&[rel], options, scope, out);
            }
        }
    }

    fn wildcard(
        &mut self,
        rels: &[Relation],
        options: &WildcardAdditionalOptions,
        scope: &Scope<'_>,
        out: &mut Relation,
    ) {
        let line = self.line(options.wildcard_token.0.span.start.line as u32);
        let refs: Vec<&Relation> = rels.iter().collect();
        let site = self.site(line);
        let mut all = star(self.b, &refs, site);
        // `USING (a, b)` gives one `a` and one `b`, first and in that order.
        for name in scope.merged.iter().rev() {
            let mut same: Vec<Field> = Vec::new();
            all.fields.retain(|f| {
                let hit = f.name.to_lowercase() == *name;
                if hit {
                    same.push(f.clone());
                }
                !hit
            });
            let mut hits = same.into_iter();
            if let Some(mut first) = hits.next() {
                for other in hits {
                    first.absorb(&other, Usage::Identity);
                }
                all.fields.insert(0, first);
            }
        }
        if let Some(except) = &options.opt_except {
            for i in std::iter::once(&except.first_element).chain(&except.additional_elements) {
                self.left_out(&all, i);
                all.remove(&i.value);
            }
        }
        match &options.opt_exclude {
            Some(ExcludeSelectItem::Single(n)) => {
                self.left_out_name(&all, n);
                all.remove(&last(n));
            }
            Some(ExcludeSelectItem::Multiple(list)) => {
                for n in list {
                    self.left_out_name(&all, n);
                    all.remove(&last(n));
                }
            }
            None => {}
        }
        if let Some(rename) = &options.opt_rename {
            let list = match rename {
                RenameSelectItem::Single(one) => std::slice::from_ref(one),
                RenameSelectItem::Multiple(many) => many.as_slice(),
            };
            for r in list {
                let site = self.site(line);
                let f = resolved(
                    find_in(self.b, &all, &r.ident.value, site),
                    &r.alias.value,
                    line,
                );
                self.own_name(&r.alias);
                all.remove(&r.ident.value);
                all.set(f);
            }
        }
        if let Some(replace) = &options.opt_replace {
            for r in &replace.items {
                let mut f = self.expr(&r.expr, scope, Usage::Identity);
                f.name.clone_from(&r.column_name.value);
                self.left_out(&all, &r.column_name);
                all.set(f);
            }
        }
        if options.opt_ilike.is_some() {
            all = Relation::opaque(UnknownReason::NotFollowed, "* ILIKE", line);
        }
        out.fields.extend(all.fields);
        out.open.extend(all.open);
        out.opaque = either(out.opaque.take(), all.opaque);
        out.quiet |= all.quiet;
    }

    /// `* EXCEPT (a)`: a column that is gone cannot be left out.
    fn left_out(&mut self, all: &Relation, i: &Ident) {
        let line = self.on(i.span.start);
        let site = self.site(line);
        find_in(self.b, all, &i.value, site);
    }

    fn left_out_name(&mut self, all: &Relation, n: &ObjectName) {
        let site = {
            let at = self.on(name_at(n));
            self.site(at)
        };
        find_in(self.b, all, &last(n), site);
    }

    // ---- FROM ------------------------------------------------------------

    fn read_from(&mut self, twj: &TableWithJoins, scope: &mut Scope<'_>) {
        self.factor(&twj.relation, scope, false);
        for join in &twj.joins {
            let apply = matches!(
                join.join_operator,
                JoinOperator::CrossApply | JoinOperator::OuterApply
            );
            let before = scope.sources.len();
            self.factor(&join.relation, scope, apply);
            let (constraint, one_sided) = match &join.join_operator {
                JoinOperator::Join(c)
                | JoinOperator::Inner(c)
                | JoinOperator::Left(c)
                | JoinOperator::LeftOuter(c)
                | JoinOperator::Right(c)
                | JoinOperator::RightOuter(c)
                | JoinOperator::FullOuter(c)
                | JoinOperator::CrossJoin(c)
                | JoinOperator::StraightJoin(c) => (Some(c), None),
                JoinOperator::Semi(c)
                | JoinOperator::LeftSemi(c)
                | JoinOperator::Anti(c)
                | JoinOperator::LeftAnti(c) => (Some(c), Some(before..usize::MAX)),
                JoinOperator::RightSemi(c) | JoinOperator::RightAnti(c) => {
                    (Some(c), Some(0..before))
                }
                JoinOperator::AsOf { constraint, .. } => (Some(constraint), None),
                _ => (None, None),
            };
            match constraint {
                Some(JoinConstraint::On(e)) => {
                    let f = self.expr(e, scope, Usage::Join);
                    self.join_influence(scope, &f);
                }
                Some(JoinConstraint::Using(names) | JoinConstraint::UsingAlias(names, _)) => {
                    // The names of the latest `USING` come first.
                    let own: Vec<String> = names.iter().map(|n| last(n).to_lowercase()).collect();
                    scope.merged.retain(|m| !own.contains(m));
                    scope.merged.splice(0..0, own);
                    for n in names {
                        let name = last(n);
                        let site = {
                            let at = self.on(name_at(n));
                            self.site(at)
                        };
                        let f = resolved(scope.bare(self.b, &name, site), &name, site.line);
                        self.join_influence(scope, &f);
                    }
                }
                Some(JoinConstraint::Natural) => {
                    // It joins on whatever names both sides share.
                    let mut gap = Gap::new(UnknownReason::NotFollowed, "NATURAL JOIN", self.here());
                    for s in &scope.sources {
                        gap.over(&s.rel);
                    }
                    let mut f = Field::default();
                    f.gaps.insert(gap);
                    self.join_influence(scope, &f);
                }
                _ => {}
            }
            if let Some(range) = one_sided {
                for (i, s) in scope.sources.iter_mut().enumerate() {
                    if range.contains(&i) {
                        s.hidden = true;
                    }
                }
            }
        }
    }

    /// Join keys decide the rows of the whole `FROM`.
    fn join_influence(&mut self, scope: &mut Scope<'_>, f: &Field) {
        if let Some(first) = scope.sources.first_mut() {
            first.rel.influence(f, Usage::Join);
        }
    }

    fn push_source(
        &mut self,
        scope: &mut Scope<'_>,
        alias: Option<&TableAlias>,
        path: Vec<String>,
        rel: Relation,
    ) {
        let (name, rel) = match alias {
            Some(a) => {
                self.alias_names(a);
                let columns: Vec<String> = a.columns.iter().map(|c| c.name.value.clone()).collect();
                let line = self.on(a.name.span.start);
                (
                    Some(a.name.value.to_lowercase()),
                    rel.rename_all(&columns, line),
                )
            }
            None => (path.last().map(|p| p.to_lowercase()), rel),
        };
        scope.sources.push(Source {
            alias: name,
            path: match alias {
                Some(_) => Vec::new(),
                None => path.iter().map(|p| p.to_lowercase()).collect(),
            },
            rel,
            hidden: false,
        });
    }

    fn factor(&mut self, f: &TableFactor, scope: &mut Scope<'_>, lateral: bool) {
        match f {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                let parts = ident(name);
                let line = self.on(name_at(name));
                let rel = match args {
                    Some(args) => self.table_function(&parts, &args.args, scope, line),
                    None => self.source_relation(&parts, line),
                };
                self.push_source(scope, alias.as_ref(), parts, rel);
            }
            TableFactor::Derived {
                lateral: own,
                subquery,
                alias,
                ..
            } => {
                let rel = if lateral || *own {
                    self.query(subquery, Some(scope))
                } else {
                    self.query(subquery, scope.parent)
                };
                self.push_source(scope, alias.as_ref(), Vec::new(), rel);
            }
            TableFactor::Function {
                name, args, alias, ..
            } => {
                let parts = ident(name);
                let line = self.on(name_at(name));
                let rel = self.table_function(&parts, args, scope, line);
                self.push_source(scope, alias.as_ref(), parts, rel);
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                if alias.is_none() {
                    self.read_from(table_with_joins, scope);
                } else {
                    let mut inner = Scope::default();
                    self.read_from(table_with_joins, &mut inner);
                    let mut rel = Relation::default();
                    for s in inner.sources {
                        rel = rel.beside(s.rel);
                    }
                    self.push_source(scope, alias.as_ref(), Vec::new(), rel);
                }
            }
            TableFactor::OpenJsonTable {
                json_expr,
                columns,
                alias,
                ..
            } => {
                let f = self.expr(json_expr, scope, Usage::Transformation);
                let names: Vec<String> = if columns.is_empty() {
                    ["key", "value", "type"].map(String::from).to_vec()
                } else {
                    columns.iter().for_each(|c| self.own_name(&c.name));
                    columns.iter().map(|c| c.name.value.clone()).collect()
                };
                let rel = each_from(&names, &f);
                self.push_source(scope, alias.as_ref(), Vec::new(), rel);
            }
            TableFactor::UNNEST {
                alias, array_exprs, ..
            } => {
                let mut f = Field::default();
                for e in array_exprs {
                    f.absorb(
                        &self.expr(e, scope, Usage::Transformation),
                        Usage::Transformation,
                    );
                }
                let names: Vec<String> = alias
                    .iter()
                    .flat_map(|a| a.columns.iter().map(|c| c.name.value.clone()))
                    .collect();
                let rel = each_from(&names, &f);
                let alias = alias.clone().map(|mut a| {
                    a.columns.clear();
                    a
                });
                self.push_source(scope, alias.as_ref(), Vec::new(), rel);
            }
            TableFactor::Pivot {
                table,
                aggregate_functions,
                value_column,
                value_source,
                alias,
                ..
            } => {
                let mut inner = Scope {
                    parent: scope.parent,
                    ..Scope::default()
                };
                self.factor(table, &mut inner, false);
                let rel = self.pivot(&inner, aggregate_functions, value_column, value_source);
                self.push_source(scope, alias.as_ref(), Vec::new(), rel);
            }
            TableFactor::Unpivot {
                table,
                value,
                name,
                columns,
                alias,
                ..
            } => {
                let mut inner = Scope {
                    parent: scope.parent,
                    ..Scope::default()
                };
                self.factor(table, &mut inner, false);
                let line = self.on(name.span.start);
                let mut rel = Relation::default();
                for s in &inner.sources {
                    rel = rel.beside(s.rel.clone());
                }
                let mut folded = Field::named(implied_name(value));
                for c in columns {
                    let f = self.expr(&c.expr, &inner, Usage::Identity);
                    folded.absorb(&f, Usage::Transformation);
                    rel.remove(&implied_name(&c.expr));
                }
                if folded.name.is_empty() {
                    folded.gaps.insert(Gap::new(
                        UnknownReason::NotFollowed,
                        value.to_string(),
                        line,
                    ));
                }
                if let Expr::Identifier(i) = value {
                    self.own_name(i);
                }
                self.own_name(name);
                rel.set(folded);
                rel.set(Field::named(name.value.clone()));
                self.push_source(scope, alias.as_ref(), Vec::new(), rel);
            }
            other => {
                let text = other.to_string();
                let rel = Relation::opaque(UnknownReason::NotFollowed, text, self.here());
                self.push_source(scope, None, Vec::new(), rel);
            }
        }
    }

    fn table_function(
        &mut self,
        parts: &[String],
        args: &[FunctionArg],
        scope: &Scope<'_>,
        line: u32,
    ) -> Relation {
        let mut f = Field::default();
        for a in args {
            if let Some(e) = arg_expr(a) {
                f.absorb(
                    &self.expr(e, scope, Usage::Transformation),
                    Usage::Transformation,
                );
            }
        }
        let own = parts.last().map(|p| p.to_lowercase()).unwrap_or_default();
        match own.as_str() {
            "string_split" => each_from(&["value".into(), "ordinal".into()], &f),
            "generate_series" => each_from(&["value".into()], &f),
            "explode" | "explode_outer" => each_from(&["col".into()], &f),
            "posexplode" | "posexplode_outer" => each_from(&["pos".into(), "col".into()], &f),
            "range" => each_from(&["id".into()], &f),
            _ => {
                // An inline table function that was read is a view with
                // parameters; the arguments choose its rows.
                if self.home.flavor == SqlFlavor::Tsql
                    && let Target::Stored(id) = self.place(parts, line)
                    && self.b.graph.datasets[id as usize].kind == DatasetKind::View
                {
                    let mut rel = Relation::table(self.b, id);
                    rel.influence(&f, Usage::Filter);
                    return rel;
                }
                let mut rel = Relation::opaque(
                    UnknownReason::NotFollowed,
                    format!("{}(…)", parts.join(".")),
                    line,
                );
                rel.influence(&f, Usage::Filter);
                rel
            }
        }
    }

    /// `PIVOT (SUM(x) FOR c IN ([a], [b]))`: each listed value becomes a
    /// column aggregated from `x`, chosen by `c`; the rest pass and group.
    fn pivot(
        &mut self,
        inner: &Scope<'_>,
        aggregates: &[sqlparser::ast::ExprWithAlias],
        value_column: &[Expr],
        source: &PivotValueSource,
    ) -> Relation {
        let line = self.here();
        let mut rel = Relation::default();
        for s in &inner.sources {
            rel = rel.beside(s.rel.clone());
        }
        // Names that are values of the column pivoted by, unless the code
        // gives another one.
        let mut pivot = Pivot {
            process: self.process,
            line,
            by: value_column.first().map(implied_name).unwrap_or_default(),
            of: Vec::new(),
            unsure: true,
            names: match source {
                PivotValueSource::List(values) => values
                    .iter()
                    .filter(|v| v.alias.is_none())
                    .map(|v| pivot_name(&v.expr))
                    .collect(),
                _ => Vec::new(),
            },
        };
        let (PivotValueSource::List(values), [aggregate], [by]) =
            (source, aggregates, value_column)
        else {
            self.b.pivot(pivot);
            return Relation::opaque(UnknownReason::NotFollowed, "PIVOT", line);
        };
        let mut made = self.expr(&aggregate.expr, inner, Usage::Identity);
        let chosen = self.expr(by, inner, Usage::Conditional);
        pivot.of = chosen.origins.keys().copied().collect();
        pivot.unsure = !chosen.gaps.is_empty() || chosen.origins.is_empty();
        self.b.pivot(pivot);
        made.absorb(&chosen, Usage::Conditional);
        if let Expr::Function(call) = &aggregate.expr {
            for a in function_args(call) {
                if let Some(e) = arg_expr(a) {
                    rel.remove(&implied_name(e));
                }
            }
        }
        rel.remove(&implied_name(by));
        for v in values {
            let name = match &v.alias {
                Some(a) => a.value.clone(),
                None => pivot_name(&v.expr),
            };
            rel.set(Field {
                name,
                ..made.clone()
            });
        }
        rel
    }

    // ---- expressions -----------------------------------------------------

    pub fn expr(&mut self, e: &Expr, scope: &Scope<'_>, usage: Usage) -> Field {
        self.expr_in(e, scope, usage, &[])
    }

    fn expr_in(
        &mut self,
        e: &Expr,
        scope: &Scope<'_>,
        usage: Usage,
        windows: &[NamedWindowDefinition],
    ) -> Field {
        let mut out = Field::default();
        self.walk(e, scope, usage, windows, &mut out);
        out
    }

    fn column(&mut self, i: &Ident, scope: &Scope<'_>, usage: Usage, out: &mut Field) {
        let line = self.on(i.span.start);
        let name = &i.value;
        if name.starts_with('@') {
            if let Some(f) = self.vars.get(&name.to_lowercase()).cloned() {
                out.absorb(&f, usage);
            }
            return;
        }
        // A double-quoted word is a string in Spark SQL.
        if self.home.flavor == SqlFlavor::Spark && i.quote_style == Some('"') {
            return;
        }
        let site = self.site(line);
        let f = resolved(scope.bare(self.b, name, site), name, line);
        out.absorb(&f, usage);
    }

    fn walk(
        &mut self,
        e: &Expr,
        scope: &Scope<'_>,
        usage: Usage,
        windows: &[NamedWindowDefinition],
        out: &mut Field,
    ) {
        if self.depth > MAX_DEPTH * 2 {
            out.gaps.insert(Gap::new(
                UnknownReason::Limit,
                "nested expression",
                self.here(),
            ));
            return;
        }
        self.depth += 1;
        let inner = usage.after(Usage::Transformation);
        let changed = if usage.is_direct() { inner } else { usage };
        match e {
            Expr::Identifier(i) => self.column(i, scope, usage, out),
            Expr::CompoundIdentifier(parts) => self.compound(parts, scope, usage, out),
            Expr::Nested(e) => self.walk(e, scope, usage, windows, out),
            Expr::Value(_) | Expr::TypedString(_) => {}
            Expr::BinaryOp { left, right, .. } => {
                // Long AND/OR/+ chains lean left: walk them in a loop.
                self.walk(right, scope, changed, windows, out);
                let mut at: &Expr = left;
                while let Expr::BinaryOp { left, right, .. } = at {
                    self.walk(right, scope, changed, windows, out);
                    at = left;
                }
                self.walk(at, scope, changed, windows, out);
            }
            Expr::Collate { expr, .. } => self.walk(expr, scope, usage, windows, out),
            Expr::UnaryOp { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Extract { expr, .. }
            | Expr::Ceil { expr, .. }
            | Expr::Floor { expr, .. }
            | Expr::IsFalse(expr)
            | Expr::IsNotFalse(expr)
            | Expr::IsTrue(expr)
            | Expr::IsNotTrue(expr)
            | Expr::IsNull(expr)
            | Expr::IsNotNull(expr)
            | Expr::IsUnknown(expr)
            | Expr::IsNotUnknown(expr)
            | Expr::IsJson { expr, .. }
            | Expr::IsNormalized { expr, .. }
            | Expr::Prefixed { value: expr, .. }
            | Expr::Named { expr, .. }
            | Expr::OuterJoin(expr)
            | Expr::Prior(expr) => self.walk(expr, scope, changed, windows, out),
            Expr::Convert { expr, styles, .. } => {
                self.walk(expr, scope, changed, windows, out);
                for s in styles {
                    self.walk(s, scope, changed, windows, out);
                }
            }
            Expr::IsDistinctFrom(a, b)
            | Expr::IsNotDistinctFrom(a, b)
            | Expr::AtTimeZone {
                timestamp: a,
                time_zone: b,
            }
            | Expr::Position { expr: a, r#in: b }
            | Expr::AnyOp {
                left: a, right: b, ..
            }
            | Expr::AllOp {
                left: a, right: b, ..
            } => {
                self.walk(a, scope, changed, windows, out);
                self.walk(b, scope, changed, windows, out);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                for e in [expr, low, high] {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::Like {
                expr,
                pattern,
                escape_char,
                ..
            }
            | Expr::ILike {
                expr,
                pattern,
                escape_char,
                ..
            }
            | Expr::SimilarTo {
                expr,
                pattern,
                escape_char,
                ..
            } => {
                for e in [Some(expr), Some(pattern), escape_char.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::RLike { expr, pattern, .. } => {
                self.walk(expr, scope, changed, windows, out);
                self.walk(pattern, scope, changed, windows, out);
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                for e in [Some(expr), substring_from.as_ref(), substring_for.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::Trim {
                expr,
                trim_what,
                trim_characters,
                ..
            } => {
                self.walk(expr, scope, changed, windows, out);
                for e in trim_what
                    .as_deref()
                    .into_iter()
                    .chain(trim_characters.iter().flatten())
                {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::Overlay {
                expr,
                overlay_what,
                overlay_from,
                overlay_for,
            } => {
                for e in [
                    Some(expr),
                    Some(overlay_what),
                    Some(overlay_from),
                    overlay_for.as_ref(),
                ]
                .into_iter()
                .flatten()
                {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let branch = if usage.is_direct() {
                    Usage::Conditional
                } else {
                    usage
                };
                if let Some(o) = operand {
                    self.walk(o, scope, branch, windows, out);
                }
                for c in conditions {
                    self.walk(&c.condition, scope, branch, windows, out);
                    self.walk(&c.result, scope, changed, windows, out);
                }
                if let Some(e) = else_result {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::In { expr, target, .. } => {
                self.walk(expr, scope, changed, windows, out);
                match target {
                    InTarget::List(list) => {
                        for e in list {
                            self.walk(e, scope, changed, windows, out);
                        }
                    }
                    InTarget::Subquery(q) => {
                        let rel = self.query(q, Some(scope));
                        self.take_subquery(&rel, changed, out);
                    }
                    InTarget::Unnest(e) => self.walk(e, scope, changed, windows, out),
                    InTarget::Table { name, .. } => {
                        let line = self.on(name_at(name));
                        let rel = self.source_relation(&ident(name), line);
                        self.take_subquery(&rel, changed, out);
                    }
                }
            }
            Expr::Exists { subquery, .. } => {
                let rel = self.query(subquery, Some(scope));
                let role = if usage.is_direct() {
                    Usage::Conditional
                } else {
                    usage
                };
                // The select list of EXISTS is never read; its rows are.
                for (n, u) in &rel.rows {
                    super::relation::add_origin(&mut out.origins, *n, role.after(*u));
                }
                out.gaps.extend(rel.row_gaps.iter().cloned());
            }
            Expr::Subquery(q) => {
                let rel = self.query(q, Some(scope));
                self.take_subquery(&rel, changed, out);
            }
            Expr::Function(f) => self.function(f, scope, usage, windows, out),
            // `struct(*)`, `struct(t.*)`
            Expr::Wildcard(_) => self.stars(None, scope, usage, out),
            Expr::QualifiedWildcard(name, _) => self.stars(Some(name), scope, usage, out),
            Expr::Tuple(list)
            | Expr::Struct { values: list, .. }
            | Expr::Array(sqlparser::ast::Array { elem: list, .. }) => {
                for e in list {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::GroupingSets(sets) | Expr::Cube(sets) | Expr::Rollup(sets) => {
                for e in sets.iter().flatten() {
                    self.walk(e, scope, changed, windows, out);
                }
            }
            Expr::Map(m) => {
                for entry in &m.entries {
                    self.walk(&entry.key, scope, changed, windows, out);
                    self.walk(&entry.value, scope, changed, windows, out);
                }
            }
            Expr::Interval(i) => self.walk(&i.value, scope, changed, windows, out),
            // `items[0].price` reads the column `items`.
            Expr::CompoundFieldAccess { root, .. } => {
                self.walk(root, scope, changed, windows, out);
            }
            Expr::JsonAccess { value, .. } => self.walk(value, scope, changed, windows, out),
            other => {
                out.gaps.insert(Gap::new(
                    UnknownReason::NotFollowed,
                    other.to_string(),
                    self.here(),
                ));
            }
        }
        self.depth -= 1;
    }

    /// The value of a subquery used as an expression: its first column, and
    /// the columns that choose its rows.
    fn take_subquery(&mut self, rel: &Relation, usage: Usage, out: &mut Field) {
        for f in &rel.fields {
            out.absorb(f, usage);
        }
        for (n, u) in &rel.rows {
            let role = if usage.is_direct() { *u } else { usage };
            super::relation::add_origin(&mut out.origins, *n, role);
        }
        out.gaps.extend(rel.row_gaps.iter().cloned());
        out.gaps.extend(rel.opaque.iter().cloned());
        if rel.fields.is_empty() && !rel.open.is_empty() {
            let mut gap = Gap::new(UnknownReason::ColumnsNotKnown, "(SELECT *)", self.here());
            gap.tables = rel.open_tables().collect();
            out.gaps.insert(gap);
        }
    }

    fn compound(&mut self, parts: &[Ident], scope: &Scope<'_>, usage: Usage, out: &mut Field) {
        let line = parts
            .first()
            .map_or(1, |p| self.line(p.span.start.line as u32));
        let names: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
        // alias.column, and in Spark alias.column.field.
        let by_alias = scope.by_alias(&names[0]).map(|s| s.rel.clone());
        if let Some(rel) = by_alias {
            self.own_name(&parts[0]);
            let at = self.on(parts[1].span.start);
            let site = self.site(at);
            let f = resolved(
                find_in(self.b, &rel, &names[1], site),
                &names.join("."),
                line,
            );
            out.absorb(
                &f,
                if names.len() > 2 {
                    usage.after(Usage::Transformation)
                } else {
                    usage
                },
            );
            return;
        }
        // schema.table.column
        let last = names.len() - 1;
        if names.len() >= 3
            && let Some(rel) = scope.by_path(&names[..last]).map(|s| s.rel.clone())
        {
            self.own_name(&parts[last - 1]);
            let at = self.on(parts[last].span.start);
            let site = self.site(at);
            let f = resolved(
                find_in(self.b, &rel, &names[last], site),
                &names.join("."),
                line,
            );
            out.absorb(&f, usage);
            return;
        }
        let at = self.on(parts[0].span.start);
        let site = self.site(at);
        // `address.city` on a struct column.
        if self.home.flavor == SqlFlavor::Spark {
            let f = resolved(scope.bare(self.b, &names[0], site), &names.join("."), line);
            out.absorb(&f, usage.after(Usage::Transformation));
            return;
        }
        // `inserted.id` in a trigger or OUTPUT, or an alias that is not here.
        out.gaps.insert(Gap::new(
            UnknownReason::ColumnNotFound,
            names.join("."),
            line,
        ));
    }

    /// A scalar function of the user's: it runs with the code that names it,
    /// and what it reads of its own is not part of the value's lineage.
    fn call_function(&mut self, name: &[String], out: &mut Field) {
        match self.routine(name) {
            Some(callee) => self.b.call(self.process, Callee::Process(callee)),
            None if name[name.len() - 2].eq_ignore_ascii_case("sys") => {}
            None => {
                let subject = format!("{}()", name.join("."));
                out.gaps
                    .insert(Gap::new(UnknownReason::NotFollowed, subject, self.here()));
            }
        }
    }

    fn function(
        &mut self,
        f: &Function,
        scope: &Scope<'_>,
        usage: Usage,
        windows: &[NamedWindowDefinition],
        out: &mut Field,
    ) {
        let name = ident(&f.name);
        let own = name.last().map(|n| n.to_lowercase()).unwrap_or_default();
        let role = match (usage.is_direct(), is_aggregate(&own)) {
            (true, true) => Usage::Aggregation,
            (true, false) => usage.after(Usage::Transformation),
            _ => usage,
        };
        if self.home.flavor == SqlFlavor::Tsql && name.len() > 1 {
            // `doc.value('…', 'int')` reads the column `doc`.
            if XML_METHODS.contains(&own.as_str()) {
                let parts: Vec<Ident> = f
                    .name
                    .0
                    .iter()
                    .filter_map(|p| p.as_ident().cloned())
                    .collect();
                match &parts[..parts.len().saturating_sub(1)] {
                    [one] => self.column(one, scope, role, out),
                    more => self.compound(more, scope, role, out),
                }
            } else {
                self.call_function(&name, out);
            }
        }
        let args: Vec<&FunctionArg> = function_args(f).iter().collect();
        let unit = UNIT_FIRST.contains(&own.as_str())
            && args.len() >= if own == "date_add" { 3 } else { 2 }
            && matches!(
                args.first().and_then(|a| arg_expr(a)),
                Some(Expr::Identifier(_))
            );
        // IIF(cond, a, b) and COALESCE-like shapes: only IIF has a condition.
        let conditional = matches!(own.as_str(), "iif" | "if");
        for (i, a) in args.iter().enumerate() {
            if unit && i == 0 {
                continue;
            }
            let Some(e) = arg_expr(a) else {
                // `CHECKSUM(*)` is made of every column; `COUNT(*)` only
                // counts rows.
                let distinct = matches!(&f.args, FunctionArguments::List(l)
                    if l.duplicate_treatment == Some(DuplicateTreatment::Distinct));
                if !matches!(own.as_str(), "count" | "count_big") || distinct {
                    self.every_column(a, scope, role, out);
                } else {
                    let tables: Vec<DatasetId> = scope
                        .sources
                        .iter()
                        .flat_map(|s| {
                            let of = s
                                .rel
                                .nodes()
                                .map(|n| self.b.graph.nodes[n as usize].dataset);
                            s.rel.open_tables().chain(of)
                        })
                        .collect();
                    self.b.settled(self.process, tables);
                }
                continue;
            };
            let role = if conditional && i == 0 && usage.is_direct() {
                Usage::Conditional
            } else {
                role
            };
            self.walk(e, scope, role, windows, out);
        }
        if let FunctionArguments::Subquery(q) = &f.args {
            let rel = self.query(q, Some(scope));
            self.take_subquery(&rel, role, out);
        }
        let side = |wanted: Usage| if usage.is_direct() { wanted } else { usage };
        if let FunctionArguments::List(list) = &f.args {
            for c in &list.clauses {
                match c {
                    FunctionArgumentClause::OrderBy(list) => {
                        for o in list {
                            self.walk(&o.expr, scope, side(Usage::Sort), windows, out);
                        }
                    }
                    FunctionArgumentClause::Where(e) => {
                        self.walk(e, scope, side(Usage::Conditional), windows, out);
                    }
                    _ => {}
                }
            }
        }
        for o in &f.within_group {
            self.walk(&o.expr, scope, side(Usage::Sort), windows, out);
        }
        if let Some(filter) = &f.filter {
            self.walk(filter, scope, side(Usage::Conditional), windows, out);
        }
        match &f.over {
            Some(WindowType::WindowSpec(spec)) => {
                self.window(spec, scope, side(Usage::Window), windows, out);
            }
            Some(WindowType::NamedWindow(i)) => {
                let spec = windows
                    .iter()
                    .find(|w| w.0.value.eq_ignore_ascii_case(&i.value));
                if let Some(NamedWindowDefinition(_, NamedWindowExpr::WindowSpec(spec))) = spec {
                    self.window(spec, scope, side(Usage::Window), windows, out);
                }
            }
            None => {}
        }
        // A user-defined function may read tables of its own.
        if self.home.flavor == SqlFlavor::Tsql && name.len() >= 2 {
            let line = self.on(name_at(&f.name));
            out.gaps.insert(Gap::new(
                UnknownReason::NotFollowed,
                format!("{}(…)", name.join(".")),
                line,
            ));
        }
    }

    /// `*` or `t.*` handed to a function.
    fn every_column(
        &mut self,
        arg: &FunctionArg,
        scope: &Scope<'_>,
        usage: Usage,
        out: &mut Field,
    ) {
        let (FunctionArg::Named { arg, .. }
        | FunctionArg::ExprNamed { arg, .. }
        | FunctionArg::Unnamed(arg)) = arg;
        let one = match arg {
            FunctionArgExpr::QualifiedWildcard(name) => Some(name),
            _ => None,
        };
        self.stars(one, scope, usage, out);
    }

    /// Every column in reach, or every column of `one`.
    fn stars(
        &mut self,
        one: Option<&ObjectName>,
        scope: &Scope<'_>,
        usage: Usage,
        out: &mut Field,
    ) {
        let one = one.map(|name| {
            self.own_object(name);
            let parts = ident(name);
            let source = if parts.len() == 1 {
                scope.by_alias(&parts[0])
            } else {
                scope.by_path(&parts)
            };
            source.map_or_else(
                || Relation::opaque(UnknownReason::NotFollowed, name.to_string(), self.here()),
                |s| s.rel.clone(),
            )
        });
        let site = self.site(self.here());
        let sources = match one {
            Some(rel) => vec![rel],
            None => scope
                .sources
                .iter()
                .filter(|s| !s.hidden)
                .map(|s| s.rel.clone())
                .collect(),
        };
        for rel in &sources {
            let f = whole(self.b, rel, site);
            out.absorb(&f, usage);
        }
    }

    fn window(
        &mut self,
        spec: &WindowSpec,
        scope: &Scope<'_>,
        usage: Usage,
        windows: &[NamedWindowDefinition],
        out: &mut Field,
    ) {
        for e in spec
            .partition_by
            .iter()
            .chain(spec.order_by.iter().map(|o| &o.expr))
        {
            self.walk(e, scope, usage, windows, out);
        }
    }
}

fn trim_semicolons(mut t: &[TokenWithSpan]) -> &[TokenWithSpan] {
    while let Some((last, rest)) = t.split_last() {
        if last.token != Token::SemiColon {
            break;
        }
        t = rest;
    }
    t
}

fn after_transaction(t: &[TokenWithSpan], mut i: usize) -> usize {
    while let Some(w) = t.get(i).and_then(word) {
        let part = ["TRAN", "TRANSACTION", "WORK", "DISTRIBUTED"]
            .iter()
            .any(|k| k.eq_ignore_ascii_case(w))
            || w.starts_with('@');
        if !part {
            break;
        }
        i += 1;
    }
    i
}

fn parse_tsql_expr(t: &[TokenWithSpan], from: usize, to: usize) -> Option<(Expr, usize)> {
    parse_at(&MsSqlDialect {}, t.get(..to)?, from, |p| p.parse_expr())
}

fn parse_spark_statement(piece: &[TokenWithSpan]) -> Result<Statement, String> {
    let run = |dialect: &dyn Dialect| {
        let mut p = Parser::new(dialect)
            .with_recursion_limit(MAX_DEPTH)
            .with_tokens_with_locations(piece.to_vec());
        let s = p.parse_statement().map_err(|e| e.to_string())?;
        if p.peek_token().token == Token::EOF {
            Ok(s)
        } else {
            Err("trailing text".to_string())
        }
    };
    run(&SparkSqlDialect {}).or_else(|_| run(&DatabricksDialect {}))
}

fn each_from(names: &[String], f: &Field) -> Relation {
    Relation {
        fields: names
            .iter()
            .map(|n| Field {
                name: n.clone(),
                ..f.clone()
            })
            .collect(),
        ..Relation::default()
    }
}

fn function_args(f: &Function) -> &[FunctionArg] {
    match &f.args {
        FunctionArguments::List(list) => &list.args,
        _ => &[],
    }
}

fn arg_expr(a: &FunctionArg) -> Option<&Expr> {
    let (FunctionArg::Named { arg, .. }
    | FunctionArg::ExprNamed { arg, .. }
    | FunctionArg::Unnamed(arg)) = a;
    match arg {
        FunctionArgExpr::Expr(e) => Some(e),
        _ => None,
    }
}

/// The column that a pivot makes of one listed value.
fn pivot_name(e: &Expr) -> String {
    match e {
        Expr::Value(v) => v
            .value
            .clone()
            .into_string()
            .unwrap_or_else(|| v.to_string()),
        e => implied_name(e),
    }
}

/// The name a bare select item gets: the column's own, or none.
fn implied_name(e: &Expr) -> String {
    match e {
        Expr::Identifier(i) => i.value.clone(),
        Expr::CompoundIdentifier(p) => p.last().map(|i| i.value.clone()).unwrap_or_default(),
        Expr::Nested(e) => implied_name(e),
        _ => String::new(),
    }
}

/// The code of a computed column; empty for a plain one, and for a chain so
/// long that printing it would only be noise.
fn expression_text(e: &Expr) -> String {
    if !implied_name(e).is_empty() {
        return String::new();
    }
    let mut at = e;
    let mut links = 0;
    while let Expr::BinaryOp { left, .. } = at {
        at = left;
        links += 1;
        if links > 64 {
            return String::new();
        }
    }
    super::graph::shorten(&e.to_string())
}

fn expr_name(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(p) => Some(p.iter().map(|i| i.value.clone()).collect()),
        _ => None,
    }
}

/// `1` in `GROUP BY 1`, as a zero-based position.
fn ordinal(e: &Expr) -> Option<usize> {
    let Expr::Value(v) = e else { return None };
    match &v.value {
        sqlparser::ast::Value::Number(n, _) => n.to_string().parse::<usize>().ok()?.checked_sub(1),
        _ => None,
    }
}

/// Orders modules so each comes after the ones it reads. `reads[i]` lists
/// the positions module `i` reads. A cycle keeps file order.
pub fn read_order(reads: &[Vec<usize>]) -> Vec<usize> {
    let mut order = Vec::with_capacity(reads.len());
    let mut started = vec![false; reads.len()];
    for start in 0..reads.len() {
        if started[start] {
            continue;
        }
        started[start] = true;
        // (module, next dependency to look at)
        let mut stack = vec![(start, 0usize)];
        while let Some((m, at)) = stack.pop() {
            match reads[m]
                .iter()
                .enumerate()
                .skip(at)
                .find(|(_, d)| !started[**d])
            {
                Some((i, dep)) => {
                    started[*dep] = true;
                    stack.push((m, i + 1));
                    stack.push((*dep, 0));
                }
                None => order.push(m),
            }
        }
    }
    order
}
