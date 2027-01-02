//! Which names in one SQL text mean the table or column being renamed.
//!
//! One pass over the strict lexer's tokens with a scope per query. A name is
//! [`Certainty::Proven`] only when every place it could come from is known;
//! anything the walk does not reach or cannot decide is reported as unproven,
//! so a construct this file does not know can never cause a silent edit.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use sqlly_core::{ConnectionKind, DatabaseType};
use sqlly_lang::seclex::{ConstructKind, LexEngine, Piece, text_readings};
use sqlly_lang::sqllex::{
    CommentShape, IdentQuote, ParamStyle, StrictLexer, StringShape, Token, TokenKind,
};
use sqlly_lang::sqlmodel::{Dialect, IdentifierFold, Span};

/// Nested queries deeper than this are left unproven.
const MAX_DEPTH: usize = 120;

/// What is renamed, spelled the way the catalog stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub db: DatabaseType,
    pub database: String,
    pub schema: String,
    pub table: String,
    /// `None` renames the table itself.
    pub column: Option<String>,
    pub new_name: String,
}

impl Target {
    pub fn old_name(&self) -> &str {
        self.column.as_deref().unwrap_or(&self.table)
    }
}

/// How a name compares: unquoted names fold the way the engine folds them.
pub fn name_key(db: DatabaseType, spelling: &str, quoted: bool) -> String {
    match (db.unquoted_identifier_fold(), quoted) {
        (IdentifierFold::CaseInsensitive, _) | (IdentifierFold::Lower, false) => {
            spelling.to_lowercase()
        }
        (IdentifierFold::Upper, false) => spelling.to_uppercase(),
        _ => spelling.to_string(),
    }
}

/// A stored name's key: the catalog's spelling is exact, like a quoted name.
pub fn stored_key(db: DatabaseType, name: &str) -> String {
    name_key(db, name, true)
}

type Columns = Arc<HashSet<String>>;

/// Every table and view of the database with its columns.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    objects: HashMap<String, Vec<(String, Columns)>>,
    /// Objects that exist twice with names, or columns, that differ only in
    /// case. BigQuery, ClickHouse and MySQL on some file systems keep them
    /// apart while everything else here compares without case.
    twins: HashSet<String>,
    /// Schema and name of objects whose columns can change with the rename,
    /// and of synonyms, whose columns are those of something else.
    unclear: HashSet<(String, String)>,
    /// The schema an unqualified name is looked up in, when known.
    pub current_schema: Option<String>,
}

impl Catalog {
    /// Build from `(schema, object, column)` rows.
    pub fn new(
        db: DatabaseType,
        current_schema: Option<&str>,
        rows: impl IntoIterator<Item = (String, String, String)>,
    ) -> Self {
        /// The first spelling of a schema, an object and its columns.
        type Spelled = (String, String, HashMap<String, String>);
        let mut found: HashMap<(String, String), Spelled> = HashMap::new();
        let mut twins = HashSet::new();
        for (schema, object, column) in rows {
            let key = stored_key(db, &object);
            let (first_schema, first_object, columns) = found
                .entry((key.clone(), stored_key(db, &schema)))
                .or_insert_with(|| (schema.clone(), object.clone(), HashMap::new()));
            let first_column = columns
                .entry(stored_key(db, &column))
                .or_insert_with(|| column.clone());
            if *first_schema != schema || *first_object != object || *first_column != column {
                twins.insert(key);
            }
        }
        let mut objects: HashMap<String, Vec<(String, Columns)>> = HashMap::new();
        for ((object, schema), (_, _, columns)) in found {
            objects
                .entry(object)
                .or_default()
                .push((schema, Arc::new(columns.into_keys().collect())));
        }
        Self {
            objects,
            twins,
            unclear: HashSet::new(),
            current_schema: current_schema.map(|s| stored_key(db, s)),
        }
    }

    /// Prove nothing from the columns of this object.
    pub fn mark_unclear(&mut self, db: DatabaseType, schema: &str, object: &str) {
        self.unclear
            .insert((stored_key(db, schema), stored_key(db, object)));
    }

    pub fn columns(&self, db: DatabaseType, schema: &str, object: &str) -> Option<&Columns> {
        let schema = stored_key(db, schema);
        self.objects
            .get(&stored_key(db, object))?
            .iter()
            .find(|(s, _)| *s == schema)
            .map(|(_, columns)| columns)
    }
}

/// Why a match was not proven, or what the reader should know about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Why {
    /// Inside a comment.
    Comment,
    /// Inside a string: dynamic SQL, a label, or plain text.
    Text,
    /// Comes from a table, function or `*` whose columns are not known here.
    UnknownSource,
    /// More than one table in reach could own it.
    Ambiguous,
    /// No table in reach explains the name.
    Unresolved,
    /// A `USING` list needs the name on both sides.
    JoinUsing,
    /// The table is named without its schema, and the connection's default
    /// schema is another one.
    SchemaNotStated,
    /// The same routine declares a variable or parameter with this name.
    VariableWithSameName,
    /// The statement defines, alters or drops the object itself.
    Definition,
    /// The text could not be read as SQL from start to end.
    NotParsed,
    /// A `*` here returns the renamed column under its new name.
    Star,
    /// The new name already means something else here.
    NewNameTaken,
    /// This dbt model builds the table, so its own output must change.
    BuildsTable,
    /// The dbt target schema is not the schema of the table.
    OtherSchema,
    /// The tab does not say which database it runs on.
    DatabaseNotStated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Certainty {
    Proven,
    Unproven(Why),
}

/// One match. `replacement` is `None` when there is nothing to swap in and
/// the match is only worth knowing about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub span: Range<usize>,
    pub replacement: Option<String>,
    pub certainty: Certainty,
}

/// How to read one text.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reading<'a> {
    /// Keep the column names of the outermost query. Always on inside views,
    /// routines, nested queries and CTEs, whose readers use those names.
    pub keep_output: bool,
    /// The table a trigger function runs for (`schema`, `table`).
    pub trigger_table: Option<(&'a str, &'a str)>,
    /// Stand-in relation names (`dbt` calls) and what they stand for.
    pub stand_ins: &'a [(String, StandIn)],
    /// The schema of the SQL Server, Oracle or Snowflake object the text
    /// defines. Names without a schema are looked up there, whoever runs it.
    pub module_schema: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandIn {
    Relation { schema: String, table: String },
    Unknown,
}

/// Every match in `text`, in order.
pub fn find(text: &str, target: &Target, catalog: &Catalog, reading: Reading<'_>) -> Vec<Found> {
    let mut out = Vec::new();
    find_at(text, 0, target, catalog, reading, None, 0, &mut out);
    out.sort_by_key(|f| (f.span.start, f.span.end));
    out.dedup_by(|a, b| a.span == b.span);
    out
}

/// What a routine's body takes over from the text around it.
struct Outer {
    declared: bool,
    taken: bool,
    moved_schema: bool,
    moved_database: bool,
    temp: HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
fn find_at(
    text: &str,
    offset: usize,
    target: &Target,
    catalog: &Catalog,
    reading: Reading<'_>,
    outer: Option<&Outer>,
    level: usize,
    out: &mut Vec<Found>,
) {
    let (all, clear) = tokens(target.db, text);
    // A body inside a routine starts with what the header declared.
    let mut walk = Walk::new(&all, target, catalog, reading, outer.is_some());
    if let Some(outer) = outer {
        walk.declared = outer.declared;
        walk.taken = outer.taken;
        walk.moved_schema |= outer.moved_schema;
        walk.moved_database |= outer.moved_database;
        walk.temp.extend(outer.temp.iter().cloned());
    }
    walk.balanced &= clear;
    walk.run();
    walk.sweep(text, offset, level, out);
}

/// The tokens of `text`, and whether its strings, comments and quoted names
/// were read by the engine's own rules. BigQuery, Spanner, Databricks and
/// Snowflake borrow another engine's lexer, which cuts `'it\'s'`, `"text"`,
/// backticks or `// comments` in the wrong place.
fn tokens(db: DatabaseType, text: &str) -> (Vec<Token<'_>>, bool) {
    let engine = match db {
        // Both speak GoogleSQL.
        DatabaseType::BigQuery | DatabaseType::Spanner => LexEngine::BigQuery,
        DatabaseType::Databricks => LexEngine::Databricks,
        DatabaseType::Snowflake => LexEngine::Snowflake,
        _ => return (StrictLexer::tokenize(text, db.family()), true),
    };
    let (readings, overflowed) = text_readings(text, engine);
    let Some(reading) = readings.iter().find(|r| r.primary) else {
        return (StrictLexer::tokenize(text, db.family()), false);
    };
    let mut parts: Vec<(usize, usize, ConstructKind)> = Vec::new();
    let unclosed = reading.walk(text, |start, end, piece| {
        if let Piece::Construct(construct) = piece {
            parts.push((start, end, construct.kind));
        }
    });
    let mut next = 0;
    let mut missed = false;
    let all = StrictLexer::tokenize_with(text, db.family(), |at, out| {
        while parts.get(next).is_some_and(|part| part.0 < at) {
            next += 1;
            missed = true;
        }
        let &(start, end, kind) = parts.get(next)?;
        if start != at {
            return None;
        }
        let kind = match kind {
            ConstructKind::LineComment => TokenKind::Comment(CommentShape::Line),
            ConstructKind::BlockComment => TokenKind::Comment(CommentShape::Block),
            ConstructKind::Str { .. } => TokenKind::StringLit(StringShape::Plain),
            ConstructKind::DollarQuoted => TokenKind::StringLit(StringShape::DollarQuoted),
            ConstructKind::QuotedIdent { open: b'`' } => TokenKind::Ident(IdentQuote::Backtick),
            ConstructKind::QuotedIdent { open: b'"' } => TokenKind::Ident(IdentQuote::DoubleQuote),
            _ => return None,
        };
        out.push(Token {
            kind,
            span: Span::new(start, end),
            text: text.get(start..end)?,
        });
        next += 1;
        Some(end)
    });
    let quoted = all
        .iter()
        .filter(|t| {
            t.ident_quoted() || matches!(t.kind, TokenKind::Comment(_) | TokenKind::StringLit(_))
        })
        .count();
    // GoogleSQL escapes inside a quoted name are not undone here.
    let escaped = engine == LexEngine::BigQuery
        && all
            .iter()
            .any(|t| t.kind == TokenKind::Ident(IdentQuote::Backtick) && t.text.contains('\\'));
    let clear = readings.len() == 1
        && !overflowed
        && unclosed.is_none()
        && !missed
        && quoted == parts.len()
        && !escaped;
    (all, clear)
}

#[derive(Clone, Debug)]
enum Bind {
    Target,
    Known(Columns),
    Derived(Out),
    Unknown,
}

/// The column names a query returns, as far as the renamed column goes.
#[derive(Clone, Debug, Default)]
struct Out {
    /// A column with the old name that is not the renamed one.
    old: bool,
    /// The renamed column comes through a `*`, so its name changes too.
    flows: bool,
    /// A column with the new name.
    new: bool,
    /// Something here has names that are not known.
    unknown: bool,
}

#[derive(Clone, Debug)]
struct Source {
    /// The alias, or the table name without one.
    label: String,
    label_text: String,
    aliased: bool,
    bind: Bind,
    /// `NEW`, `inserted`, `EXCLUDED`: reached only with a prefix.
    prefixed_only: bool,
    /// Where a table without an alias comes from, as far as that is known.
    schema: Option<String>,
    database: Option<String>,
}

impl Source {
    /// Whether this source of a FROM clause is the table `first`, which has
    /// the same name and stands before the clause.
    fn is_same(&self, first: &Source) -> bool {
        self.aliased || (self.schema == first.schema && self.database == first.database)
    }
}

#[derive(Debug, Default)]
struct Scope {
    parent: Option<usize>,
    sources: Vec<Source>,
    /// The select list gives something else the old name.
    alias_old: bool,
}

struct Cte {
    /// Empty while the body is read, on engines where it cannot see itself.
    key: String,
    out: Out,
    /// The body is being read and may mean itself or a real table.
    doubt: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Yes,
    Other,
    Maybe,
    No,
}

enum Resolved {
    /// The renamed column; the prefix it needs so the new name stays clear.
    Hit(Option<String>),
    NotIt,
    Unsure(Why),
}

struct Walk<'a> {
    t: Vec<Token<'a>>,
    all: &'a [Token<'a>],
    /// The matching bracket of every `(`.
    close: Vec<usize>,
    balanced: bool,
    target: &'a Target,
    catalog: &'a Catalog,
    reading: Reading<'a>,
    old: String,
    new: String,
    table: String,
    scopes: Vec<Scope>,
    ctes: Vec<Cte>,
    /// Token index to finding.
    found: HashMap<usize, (Option<String>, Certainty)>,
    /// Columns inside an expression that is named after them: the last token
    /// of the expression, where the alias goes, and the name to keep.
    aliases: HashMap<usize, (usize, String)>,
    /// Tokens known to mean something else.
    cleared: HashSet<usize>,
    /// Tokens of statements that define objects.
    defining: Vec<Range<usize>>,
    /// Bare names proven inside a routine, revisited when a variable shares
    /// the name.
    bare: Vec<usize>,
    routine: bool,
    /// A variable or parameter carries the old or the new name.
    declared: bool,
    /// A variable or parameter carries the new name.
    taken: bool,
    depth: usize,
    /// Temporary tables this text creates; they hide a real one.
    temp: HashSet<String>,
    /// The text changes the default schema or database.
    moved_schema: bool,
    moved_database: bool,
    /// Function arguments that may name a date part.
    date_parts: HashSet<usize>,
    /// Something in this statement already answers to the new name.
    clash: bool,
}

const DATE_PARTS: &[&str] = &[
    "YEAR",
    "QUARTER",
    "MONTH",
    "WEEK",
    "DAY",
    "HOUR",
    "MINUTE",
    "SECOND",
    "MILLISECOND",
    "MICROSECOND",
    "NANOSECOND",
    "YEARS",
    "MONTHS",
    "WEEKS",
    "DAYS",
    "HOURS",
    "MINUTES",
    "SECONDS",
    "DATE",
    "TIME",
    "DAYOFYEAR",
    "DAYOFWEEK",
    "ISOWEEK",
    "ISOYEAR",
    "EPOCH",
];

/// Functions that take a date part as a bare word.
const DATE_FUNCTIONS: &[&str] = &[
    "DATEDIFF",
    "DATEADD",
    "DATEPART",
    "DATENAME",
    "DATE_TRUNC",
    "DATE_DIFF",
    "DATE_ADD",
    "DATE_SUB",
    "DATE_PART",
    "LAST_DAY",
    "TIMESTAMPDIFF",
    "TIMESTAMPADD",
    "TIMEDIFF",
    "TIMEADD",
    "DATETIME_DIFF",
    "DATETIME_TRUNC",
    "TIMESTAMP_DIFF",
    "TIMESTAMP_TRUNC",
    "TIME_DIFF",
    "TIME_TRUNC",
    "TRUNC",
];

/// More words that can stand right after a column.
const FOLLOWERS: &[&str] = &[
    "NULLS",
    "ISNULL",
    "NOTNULL",
    "ROWS",
    "RANGE",
    "GROUPS",
    "SEPARATOR",
    "OVERLAPS",
    "OPERATOR",
    "MEMBER",
    "SOUNDS",
    "MATCH",
    "CONTAINS",
    "PLACING",
    "PASSING",
    "PRECEDING",
    "FOLLOWING",
    "NULL",
    "ABSENT",
    "ELSIF",
    "ELSEIF",
    "RAISE",
    "PERFORM",
    "CONTINUE",
    "EXIT",
    "LEAVE",
    "CALL",
    "OPEN",
    "CLOSE",
    "TRY",
    "CATCH",
];

const CLAUSES: &[&str] = &[
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "WINDOW",
    "QUALIFY",
    "FOR",
    "OPTION",
    "SET",
    "RETURNING",
    "OUTPUT",
    "WHEN",
    "CONNECT",
    "START",
    "PREWHERE",
    "SETTINGS",
    "VALUES",
    "INTO",
    "FORMAT",
];

const JOIN_WORDS: &[&str] = &[
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "NATURAL",
    "APPLY",
    "STRAIGHT_JOIN",
    "ASOF",
    "GLOBAL",
    "SEMI",
    "ANTI",
    "ANY",
    "ALL",
    "POSITIONAL",
];

const NOT_ALIAS: &[&str] = &[
    "ON",
    "USING",
    "WITH",
    "TABLESAMPLE",
    "SAMPLE",
    "FINAL",
    "USE",
    "FORCE",
    "IGNORE",
    "PIVOT",
    "UNPIVOT",
    "PARTITION",
    "AS",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "MINUS",
    "SELECT",
    "LATERAL",
    "MATCH_RECOGNIZE",
    "CHANGES",
    "AT",
    "BEFORE",
    "DEFAULT",
    "DO",
    "LOOP",
    "THEN",
    "BEGIN",
    "END",
    "GO",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "IF",
    "WHILE",
    "RETURN",
    "DECLARE",
    "EXEC",
    "EXECUTE",
    "PRINT",
    "OVERRIDING",
    "INDEXED",
    "NOT",
    "COMMIT",
    "ROLLBACK",
];

/// Words an operand follows, so the next name is not an alias.
const OPERATOR_WORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "IS",
    "IN",
    "LIKE",
    "ILIKE",
    "RLIKE",
    "REGEXP",
    "GLOB",
    "SIMILAR",
    "BETWEEN",
    "ESCAPE",
    "COLLATE",
    "PRIOR",
    "DISTINCT",
    "FROM",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "TO",
    "ZONE",
    "TIME",
    "AT",
    "DIV",
    "MOD",
    "XOR",
    "BINARY",
    "ANY",
    "ALL",
    "SOME",
    "EXISTS",
    "OVER",
    "INTERVAL",
    "CONNECT_BY_ROOT",
    "ROW",
    "NEW",
    "VALUE",
    "FOR",
];

/// Words that follow a value; a type after a name declares a variable.
const AFTER_OPERAND: &[&str] = &[
    "IS", "LIKE", "NOT", "AND", "OR", "BETWEEN", "THEN", "FROM", "AS", "ASC", "DESC", "LOOP",
    "ELSE", "END", "WHEN", "INTO", "WHERE", "GROUP", "ORDER", "HAVING", "ON", "SET", "COLLATE",
];

/// Words that start a statement in T-SQL, where `;` is optional.
const TSQL_STARTS: &[&str] = &[
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "DECLARE",
    "SET",
    "EXEC",
    "EXECUTE",
    "IF",
    "WHILE",
    "RETURN",
    "PRINT",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "RAISERROR",
    "THROW",
    "FETCH",
    "DEALLOCATE",
    "WITH",
    "GRANT",
    "REVOKE",
    "DENY",
    "USE",
    "WAITFOR",
    "GOTO",
];

impl<'a> Walk<'a> {
    fn new(
        all: &'a [Token<'a>],
        target: &'a Target,
        catalog: &'a Catalog,
        reading: Reading<'a>,
        routine: bool,
    ) -> Self {
        let t: Vec<Token<'a>> = all.iter().filter(|t| !t.is_trivia()).copied().collect();
        let mut close = vec![0; t.len()];
        let mut open = Vec::new();
        let mut balanced = true;
        for (i, token) in t.iter().enumerate() {
            match token.kind {
                TokenKind::LParen => open.push(i),
                TokenKind::RParen => match open.pop() {
                    Some(start) => close[start] = i,
                    None => balanced = false,
                },
                TokenKind::Error(_) => balanced = false,
                _ => {}
            }
        }
        balanced &= open.is_empty();
        for start in open {
            close[start] = t.len();
        }
        let db = target.db;
        let mut walk = Self {
            all,
            close,
            balanced,
            target,
            catalog,
            reading,
            old: stored_key(db, target.old_name()),
            new: stored_key(db, &target.new_name),
            table: stored_key(db, &target.table),
            scopes: Vec::new(),
            ctes: Vec::new(),
            found: HashMap::new(),
            aliases: HashMap::new(),
            cleared: HashSet::new(),
            defining: Vec::new(),
            bare: Vec::new(),
            routine,
            declared: false,
            taken: false,
            depth: 0,
            temp: HashSet::new(),
            moved_schema: false,
            moved_database: false,
            date_parts: HashSet::new(),
            clash: false,
            t,
        };
        walk.settings();
        walk
    }

    /// Find what changes the meaning of a plain table name anywhere in the
    /// text: `USE`, a new search path, and temporary tables.
    fn settings(&mut self) {
        let db = self.target.db;
        let family = db.family();
        let len = self.t.len();
        for i in 0..len {
            // Oracle then looks names up in the schema of whoever calls it.
            self.moved_schema |= self.kw(i, "AUTHID") && self.kw(i + 1, "CURRENT_USER");
            // A Snowflake procedure can run in the schema of the session.
            self.moved_schema |= db == DatabaseType::Snowflake
                && self.kw(i, "CREATE")
                && (i + 1..i + 6).any(|k| self.kw(k, "PROCEDURE"));
            let before = i.wrapping_sub(1);
            let first = i == 0
                || self.is(before, TokenKind::Semicolon)
                || self.kw(before, "GO")
                || family == Dialect::SqlServer;
            if self.kw(i, "USE")
                && first
                && !self.kw_any(
                    i + 1,
                    &["INDEX", "KEY", "HINT", "PLAN", "ROLE", "WAREHOUSE"],
                )
            {
                let schema = self.kw(i + 1, "SCHEMA");
                let database = self.kw_any(i + 1, &["DATABASE", "CATALOG"]);
                let at = i + 1 + usize::from((schema || database) && self.name(i + 2));
                let (parts, _) = self.chain(at, len);
                let Some(&last) = parts.last() else {
                    continue;
                };
                let database = database
                    || (!schema
                        && parts.len() == 1
                        && (family == Dialect::SqlServer || db == DatabaseType::Snowflake));
                let named = if database { last } else { parts[0] };
                if (database || parts.len() > 1)
                    && self.key(named) != stored_key(db, &self.target.database)
                {
                    self.moved_database = true;
                    self.moved_schema = true;
                }
                if !database && Some(self.key(last)) != self.catalog.current_schema {
                    self.moved_schema = true;
                }
            } else if self.kw(i, "SET") {
                let mut j = i + 1;
                while self.kw_any(j, &["SESSION", "LOCAL", "CURRENT"]) {
                    j += 1;
                }
                if !(self.kw_any(j, &["SEARCH_PATH", "CURRENT_SCHEMA"])
                    || (self.kw(j, "SCHEMA") && !self.op(j + 1, "=")))
                {
                    continue;
                }
                j += 1;
                if self.op(j, "=") || self.kw(j, "TO") {
                    j += 1;
                }
                let value = |w: &Self, j: usize| match w.t.get(j) {
                    Some(t) if matches!(t.kind, TokenKind::StringLit(_)) => {
                        stored_key(db, t.text.trim_matches('\''))
                    }
                    _ => w.key(j),
                };
                while matches!(value(self, j).as_str(), "$user" | "pg_catalog")
                    && self.is(j + 1, TokenKind::Comma)
                {
                    j += 2;
                }
                self.moved_schema |= Some(value(self, j)) != self.catalog.current_schema;
            } else if self.kw_any(i, &["TEMP", "TEMPORARY"])
                && (self.kw_any(before, &["CREATE", "REPLACE", "LOCAL", "INTO"])
                    // Oracle keeps a global temporary table in the schema.
                    || (self.kw(before, "GLOBAL") && family != Dialect::Oracle))
            {
                let mut j = i + 1;
                while self.kw_any(j, &["TABLE", "VIEW", "IF", "NOT", "EXISTS"]) {
                    j += 1;
                }
                let (parts, _) = self.chain(j, len);
                if let Some(&last) = parts.last() {
                    self.temp.insert(self.key(last));
                }
            }
        }
    }

    // Tokens ---------------------------------------------------------------

    fn kw(&self, i: usize, word: &str) -> bool {
        self.t.get(i).is_some_and(|t| {
            matches!(
                t.kind,
                TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
            ) && t.text.eq_ignore_ascii_case(word)
        })
    }

    fn kw_any(&self, i: usize, words: &[&str]) -> bool {
        words.iter().any(|w| self.kw(i, w))
    }

    fn is(&self, i: usize, kind: TokenKind) -> bool {
        self.t.get(i).is_some_and(|t| t.kind == kind)
    }

    fn op(&self, i: usize, text: &str) -> bool {
        self.t
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Operator && t.text == text)
    }

    /// MySQL (unless the server is told otherwise), Spanner and Databricks read
    /// `"x"` as text.
    fn double_quotes_text(&self) -> bool {
        let db = self.target.db;
        db.family() == Dialect::MySql
            || matches!(db, DatabaseType::Spanner | DatabaseType::Databricks)
    }

    /// A name token; double-quoted text is never one.
    fn name(&self, i: usize) -> bool {
        self.t.get(i).is_some_and(|t| {
            t.is_word()
                && !(t.kind == TokenKind::Ident(IdentQuote::DoubleQuote)
                    && self.double_quotes_text())
        })
    }

    fn key(&self, i: usize) -> String {
        self.t.get(i).map_or_else(String::new, |t| {
            name_key(self.target.db, &t.ident_text(), t.ident_quoted())
        })
    }

    fn renames_table(&self) -> bool {
        self.target.column.is_none()
    }

    /// The end of the bracket group at `i`, or `i` itself.
    fn past(&self, i: usize) -> usize {
        if self.is(i, TokenKind::LParen) {
            (self.close[i] + 1).min(self.t.len())
        } else {
            i + 1
        }
    }

    /// The first token in `range` outside brackets that `stop` accepts.
    fn seek(&self, range: Range<usize>, mut stop: impl FnMut(&Self, usize) -> bool) -> usize {
        let mut i = range.start;
        while i < range.end {
            if stop(self, i) {
                return i;
            }
            i = self.past(i);
        }
        range.end
    }

    /// A word standing where a keyword can, not used as a name.
    fn free_word(&self, i: usize) -> bool {
        let named = i > 0
            && (self.is(i - 1, TokenKind::Dot)
                || self.is(i - 1, TokenKind::Comma)
                || self.kw(i - 1, "AS"));
        !named && !self.is(i + 1, TokenKind::Dot) && !self.is(i + 1, TokenKind::Comma)
    }

    /// Where the statement or query that starts before `from` ends.
    fn statement_end(&self, from: usize, limit: usize) -> usize {
        let tsql = self.target.db.family() == Dialect::SqlServer;
        let mut cases = 0usize;
        self.seek(from..limit, |w, i| {
            if w.is(i, TokenKind::Semicolon) || w.is(i, TokenKind::RParen) {
                return true;
            }
            if w.kw(i, "CASE") {
                cases += 1;
                return false;
            }
            if w.kw(i, "END") && cases > 0 {
                cases -= 1;
                return false;
            }
            if cases > 0 || !w.free_word(i) {
                return false;
            }
            if w.kw_any(i, &["LOOP", "THEN", "END", "ELSE", "GO"]) {
                return !w.is(i + 1, TokenKind::LParen);
            }
            tsql && w.kw_any(i, TSQL_STARTS)
                && !(w.kw(i, "WITH") && w.is(i + 1, TokenKind::LParen))
                && !(w.kw(i, "SET") && w.kw(i + 1, "NULL"))
                && !(w.kw(i, "UPDATE") && w.kw(i.wrapping_sub(1), "FOR"))
                && !(w.kw(i, "FETCH")
                    && w.kw_any(i + 1, &["NEXT", "FIRST"])
                    && w.kw_any(i.wrapping_sub(1), &["ROWS", "ROW"]))
        })
    }

    // Recording -------------------------------------------------------------

    /// The new name written the way token `i` was: quoted stays quoted.
    fn spelled(&self, i: usize) -> String {
        let new = &self.target.new_name;
        match self.t[i].kind {
            TokenKind::Ident(IdentQuote::Bracket) => format!("[{}]", new.replace(']', "]]")),
            TokenKind::Ident(IdentQuote::DoubleQuote) => {
                format!("\"{}\"", new.replace('"', "\"\""))
            }
            TokenKind::Ident(IdentQuote::Backtick) => match self.target.db {
                db
                @ (DatabaseType::BigQuery | DatabaseType::Spanner | DatabaseType::ClickHouse) => {
                    db.quote_identifier(new)
                }
                _ => format!("`{}`", new.replace('`', "``")),
            },
            _ => self.target.db.quote_identifier_if_needed(new).into_owned(),
        }
    }

    fn hit(&mut self, i: usize, prefix: Option<&str>) {
        let mut text = self.spelled(i);
        if let Some(prefix) = prefix {
            text = format!("{prefix}.{text}");
        }
        self.found.insert(i, (Some(text), Certainty::Proven));
    }

    fn unsure(&mut self, i: usize, why: Why) {
        let text = self.spelled(i);
        self.found.insert(i, (Some(text), Certainty::Unproven(why)));
    }

    fn note(&mut self, i: usize, why: Why) {
        self.found
            .entry(i)
            .or_insert((None, Certainty::Unproven(why)));
    }

    /// Take back the proof of every match without a prefix in `range`.
    fn demote(&mut self, range: Range<usize>, why: Why) {
        for i in range {
            if self.is(i.wrapping_sub(1), TokenKind::Dot) {
                continue;
            }
            if let Some((_, certainty @ Certainty::Proven)) = self.found.get_mut(&i) {
                *certainty = Certainty::Unproven(why);
            }
        }
    }

    fn clear(&mut self, i: usize) {
        self.cleared.insert(i);
    }

    // Relations -------------------------------------------------------------

    /// The name chain at `i`: its name tokens and the token after it. A T-SQL
    /// `db..table` leaves the schema out.
    fn chain(&self, i: usize, end: usize) -> (Vec<usize>, usize) {
        let mut parts = Vec::new();
        let mut j = i;
        while j < end && self.name(j) {
            parts.push(j);
            j += 1;
            if j < end && self.is(j, TokenKind::Dot) {
                j += 1;
                if self.is(j, TokenKind::Dot) {
                    j += 1;
                }
            } else {
                break;
            }
        }
        (parts, j)
    }

    fn stand_in(&self, i: usize) -> Option<&'a StandIn> {
        let text = self.t.get(i)?.text;
        self.reading
            .stand_ins
            .iter()
            .find(|(name, _)| name == text)
            .map(|(_, stand_in)| stand_in)
    }

    fn named(&self, schema: &str, table: &str) -> Bind {
        let db = self.target.db;
        if self.catalog.twins.contains(&stored_key(db, table)) {
            return Bind::Unknown;
        }
        if stored_key(db, schema) == stored_key(db, &self.target.schema)
            && stored_key(db, table) == self.table
        {
            return Bind::Target;
        }
        self.known(&stored_key(db, schema), &stored_key(db, table))
            .unwrap_or(Bind::Unknown)
    }

    /// What the catalog says about an object other than the target.
    fn known(&self, schema: &str, name: &str) -> Option<Bind> {
        let key = (schema.to_string(), name.to_string());
        if self.catalog.unclear.contains(&key) {
            return Some(Bind::Unknown);
        }
        let owners = self.catalog.objects.get(name)?;
        let (_, columns) = owners.iter().find(|(s, _)| s == schema)?;
        Some(Bind::Known(columns.clone()))
    }

    /// Where a database object looks up a name without a schema, in order.
    fn module_schemas(&self) -> Option<Vec<String>> {
        let db = self.target.db;
        let own = self.reading.module_schema.filter(|s| !s.is_empty())?;
        let mut schemas = vec![stored_key(db, own)];
        if db.connection_kind() == ConnectionKind::Tds {
            schemas.push(stored_key(db, "dbo"));
        }
        Some(schemas)
    }

    /// What a relation name means. Records the table's own rename.
    fn relation(&mut self, parts: &[usize]) -> Bind {
        let Some(&last) = parts.last() else {
            return Bind::Unknown;
        };
        for &part in parts {
            if part != last || !self.renames_table() {
                self.clear(part);
            }
        }
        if parts.len() == 1
            && let Some(stand_in) = self.stand_in(last)
        {
            return match stand_in {
                StandIn::Relation { schema, table } => self.named(schema, table),
                StandIn::Unknown => Bind::Unknown,
            };
        }
        let name = self.key(last);
        let is_table = name == self.table;
        if parts.len() == 1
            && let Some(cte) = self.ctes.iter().rev().find(|c| c.key == name)
        {
            if cte.doubt && is_table {
                if self.renames_table() {
                    self.unsure(last, Why::Ambiguous);
                }
                return Bind::Unknown;
            }
            let out = cte.out.clone();
            self.clear(last);
            return Bind::Derived(out);
        }
        let gap = self.gap(parts);
        let target_schema = stored_key(self.target.db, &self.target.schema);
        // The connection names no database, so this may be another one.
        let any_database = self.target.database.is_empty()
            && is_table
            && (gap || (parts.len() == 3 && self.key(parts[1]) == target_schema));
        let doubt = if self.catalog.twins.contains(&name)
            || (parts.len() == 1 && self.temp.contains(&name))
        {
            Some(Why::Ambiguous)
        } else if (parts.len() == 1 && self.moved_schema)
            || (parts.len() == 2 && !gap && self.moved_database)
        {
            Some(Why::SchemaNotStated)
        } else if parts.len() > 3
            || (parts.len() == 3 && gap)
            || (self.target.db.family() == Dialect::Oracle
                && self.is(last + 1, TokenKind::ParamMarker(ParamStyle::AtName)))
        {
            // A linked server or a database link.
            Some(Why::UnknownSource)
        } else if any_database {
            Some(Why::DatabaseNotStated)
        } else {
            None
        };
        if let Some(why) = doubt {
            if self.renames_table() && is_table {
                self.unsure(last, why);
            }
            return Bind::Unknown;
        }
        let bind = match parts.len() {
            1 => {
                if self.key(last).starts_with(['#', '@']) {
                    return Bind::Unknown;
                }
                if let Some(schemas) = self.module_schemas() {
                    let found = schemas.iter().find_map(|schema| {
                        if is_table && *schema == target_schema {
                            Some(Bind::Target)
                        } else {
                            self.known(schema, &name)
                        }
                    });
                    // Otherwise a public synonym may explain it.
                    found.or((!is_table).then_some(Bind::Unknown))
                } else {
                    let current = self.catalog.current_schema.as_deref();
                    match current.and_then(|schema| self.known(schema, &name)) {
                        _ if is_table && current == Some(target_schema.as_str()) => {
                            Some(Bind::Target)
                        }
                        Some(bind) => Some(bind),
                        None if is_table => None,
                        None => match self.catalog.objects.get(&name) {
                            Some(owners) if owners.len() == 1 => self.known(&owners[0].0, &name),
                            _ => Some(Bind::Unknown),
                        },
                    }
                }
            }
            n => {
                let schema = self.key(parts[n - 2]);
                let here = n == 2
                    || self.key(parts[n - 3]) == stored_key(self.target.db, &self.target.database);
                // `db..table` names the default schema.
                if gap {
                    let here = schema == stored_key(self.target.db, &self.target.database);
                    if here && is_table && self.catalog.current_schema == Some(target_schema) {
                        Some(Bind::Target)
                    } else {
                        Some(Bind::Unknown)
                    }
                } else if !here {
                    Some(Bind::Unknown)
                } else if is_table && schema == target_schema {
                    Some(Bind::Target)
                } else {
                    self.known(&schema, &name).or(Some(Bind::Unknown))
                }
            }
        };
        match bind {
            None => {
                if self.renames_table() {
                    self.unsure(last, Why::SchemaNotStated);
                }
                Bind::Unknown
            }
            Some(bind) => {
                if self.renames_table() && is_table {
                    if matches!(bind, Bind::Target) {
                        self.hit(last, None);
                        if parts.len() == 1 && self.ctes.iter().any(|c| c.key == self.new) {
                            self.unsure(last, Why::NewNameTaken);
                        }
                    } else {
                        self.clear(last);
                    }
                }
                bind
            }
        }
    }

    /// `db..table` leaves the schema out.
    fn gap(&self, parts: &[usize]) -> bool {
        parts.len() > 1
            && parts.last().is_some_and(|&last| {
                self.is(last - 1, TokenKind::Dot) && self.is(last - 2, TokenKind::Dot)
            })
    }

    /// The schema and database a table was read from, where they are known.
    fn place(&self, parts: &[usize], bind: &Bind) -> (Option<String>, Option<String>) {
        let db = self.target.db;
        let own = Some(&self.target.database)
            .filter(|d| !d.is_empty())
            .map(|d| stored_key(db, d));
        match bind {
            Bind::Target => (Some(stored_key(db, &self.target.schema)), own),
            Bind::Known(columns) => {
                let name = parts.last().map(|&i| self.key(i)).unwrap_or_default();
                let owner = self
                    .catalog
                    .objects
                    .get(&name)
                    .and_then(|owners| owners.iter().find(|(_, c)| Arc::ptr_eq(c, columns)));
                (owner.map(|(schema, _)| schema.clone()), own)
            }
            _ => match *parts {
                [database, _] if self.gap(parts) => (None, Some(self.key(database))),
                [schema, _] => (Some(self.key(schema)), None),
                [database, schema, _] if !self.gap(parts) => {
                    (Some(self.key(schema)), Some(self.key(database)))
                }
                _ => (None, None),
            },
        }
    }

    fn scope(&mut self, parent: Option<usize>) -> usize {
        self.scopes.push(Scope {
            parent,
            sources: Vec::new(),
            alias_old: false,
        });
        self.scopes.len() - 1
    }

    fn add(&mut self, scope: usize, label: Option<usize>, aliased: bool, bind: Bind) {
        let db = self.target.db;
        let (key, text) = label.map_or_else(Default::default, |i| match self.stand_in(i) {
            // `{{ ref('customers') }}` answers to `customers`.
            Some(StandIn::Relation { table, .. }) if !aliased => (
                stored_key(db, table),
                db.quote_identifier_if_needed(table).into_owned(),
            ),
            _ => (self.key(i), self.t[i].text.to_string()),
        });
        if let Some(i) = label {
            // An alias spelled like the old name is not the old name.
            if aliased {
                self.clear(i);
            }
        }
        if self.renames_table() {
            // Once renamed, the table answers to the new name too.
            let plain = |s: &Source| !s.aliased && matches!(s.bind, Bind::Target);
            let sources = &self.scopes[scope].sources;
            let is_target = matches!(bind, Bind::Target);
            self.clash |= (key == self.new && (!is_target || sources.iter().any(plain)))
                || (is_target && !aliased && sources.iter().any(|s| s.label == self.new));
        }
        self.scopes[scope].sources.push(Source {
            label: key,
            label_text: text,
            aliased,
            bind,
            prefixed_only: false,
            schema: None,
            database: None,
        });
    }

    /// Add a table that is reached by its own name.
    fn add_table(&mut self, scope: usize, parts: &[usize], bind: Bind) {
        let (schema, database) = self.place(parts, &bind);
        self.add(scope, parts.last().copied(), false, bind);
        if let Some(source) = self.scopes[scope].sources.last_mut() {
            source.schema = schema;
            source.database = database;
        }
    }

    fn pseudo(&mut self, scope: usize, names: &[&str], bind: Bind) {
        for name in names {
            self.scopes[scope].sources.push(Source {
                label: name_key(self.target.db, name, false),
                label_text: (*name).to_string(),
                aliased: true,
                bind: bind.clone(),
                prefixed_only: true,
                schema: None,
                database: None,
            });
        }
    }

    // FROM -----------------------------------------------------------------

    /// Read table factors from `i`, and return where the clause ends. `ON`
    /// conditions are walked once every table is known.
    fn from(&mut self, mut i: usize, end: usize, scope: usize) -> usize {
        let mut conditions = Vec::new();
        let mut natural = None;
        let mut lateral = false;
        let mut expect = true;
        while i < end {
            if self.kw_any(i, &["LATERAL", "APPLY"]) {
                lateral = true;
                expect = true;
                i += 1;
            } else if self.is(i, TokenKind::Comma) || self.kw_any(i, JOIN_WORDS) {
                if self.kw(i, "NATURAL") {
                    natural = Some(i);
                }
                expect = true;
                i += 1;
            } else if self.kw(i, "ON") {
                let mut cases = 0usize;
                let stop = self.seek(i + 1..end, |w, j| {
                    if w.kw(j, "CASE") {
                        cases += 1;
                    } else if cases > 0 {
                        cases -= usize::from(w.kw(j, "END"));
                        return false;
                    }
                    w.is(j, TokenKind::Comma)
                        || (w.free_word(j)
                            && !w.is(j + 1, TokenKind::LParen)
                            && w.kw_any(j, JOIN_WORDS)
                            && !w.op(j.wrapping_sub(1), "="))
                        || (w.free_word(j)
                            && w.kw_any(j, CLAUSES)
                            && !(w.kw(j, "FORMAT") && w.is(j + 1, TokenKind::LParen)))
                });
                conditions.push(i + 1..stop);
                expect = false;
                i = stop;
            } else if self.kw(i, "USING") && self.is(i + 1, TokenKind::LParen) {
                for j in i + 2..self.close[i + 1].min(end) {
                    if !self.renames_table() && self.name(j) && self.key(j) == self.old {
                        self.unsure(j, Why::JoinUsing);
                    }
                }
                i = self.past(i + 1);
            } else if self.kw_any(i, &["PIVOT", "UNPIVOT", "MATCH_RECOGNIZE"]) {
                // The clause renames columns in its own way.
                self.add(scope, None, false, Bind::Unknown);
                i += 1;
            } else if !expect && self.kw_any(i, CLAUSES) {
                break;
            } else if expect {
                i = self.factor(i, end, scope, lateral);
                lateral = false;
                expect = false;
            } else {
                // Hints, samples and the like.
                if self.is(i, TokenKind::LParen) {
                    self.exprs(i + 1..self.close[i].min(end), scope);
                }
                i = self.past(i);
            }
        }
        // A join further on means the clause was cut short.
        let missed = self.seek(i..end, |w, j| w.kw(j, "JOIN") && w.free_word(j));
        if missed < end {
            self.add(scope, None, false, Bind::Unknown);
        }
        for range in conditions {
            self.exprs(range, scope);
        }
        if let Some(natural) = natural
            && !self.renames_table()
            && self.scopes[scope]
                .sources
                .iter()
                .any(|s| self.owns_old(&s.bind) == Verdict::Yes)
        {
            self.note(natural, Why::JoinUsing);
            // It would then also join on the new name.
            self.clash |= self.scopes[scope]
                .sources
                .iter()
                .any(|s| self.owns_new(&s.bind) || self.owns_old(&s.bind) == Verdict::Maybe);
        }
        i
    }

    fn factor(&mut self, mut i: usize, end: usize, scope: usize, lateral: bool) -> usize {
        while self.kw_any(i, &["ONLY", "TABLE"]) && !self.is(i + 1, TokenKind::Dot) {
            i += 1;
        }
        let parent = if lateral {
            Some(scope)
        } else {
            self.scopes[scope].parent
        };
        if self.is(i, TokenKind::LParen) {
            let close = self.close[i].min(end);
            if self.starts_query(i + 1) {
                let out = self.query(i + 1..close, parent, true);
                return self.alias(close + 1, end, scope, &[], Bind::Derived(out));
            }
            if self.kw(i + 1, "VALUES") {
                self.exprs(i + 2..close, scope);
                return self.alias(close + 1, end, scope, &[], Bind::Unknown);
            }
            if self.depth < MAX_DEPTH {
                self.depth += 1;
                self.from(i + 1, close, scope);
                self.depth -= 1;
            }
            return close + 1;
        }
        if !self.name(i) {
            // A table variable or a parameter.
            return self.alias((i + 1).min(end), end, scope, &[], Bind::Unknown);
        }
        let (parts, next) = self.chain(i, end);
        let old_hint = self.is(next, TokenKind::LParen)
            && self.kw_any(
                next + 1,
                &["NOLOCK", "UPDLOCK", "ROWLOCK", "HOLDLOCK", "READPAST"],
            );
        if self.is(next, TokenKind::LParen) && !old_hint {
            self.called(&parts);
            // `JSON_TABLE(… COLUMNS (…))` names columns of its own.
            let close = self.close[next].min(end);
            let stop = self.seek(next + 1..close, |w, k| w.kw(k, "COLUMNS") && w.free_word(k));
            self.exprs(next + 1..stop, scope);
            return self.alias(self.past(next), end, scope, &[], Bind::Unknown);
        }
        let bind = self.relation(&parts);
        let next = if old_hint { self.past(next) } else { next };
        self.alias(next, end, scope, &parts, bind)
    }

    /// A name before a bracket is a function, but `COPY customers (…)` is not:
    /// the table's own name stays listed.
    fn called(&mut self, parts: &[usize]) {
        for (n, &part) in parts.iter().enumerate() {
            let own = self.renames_table() && n + 1 == parts.len() && self.key(part) == self.table;
            if !own {
                self.clear(part);
            }
        }
    }

    /// Read `[AS] alias [(columns)]` and add the source.
    fn alias(
        &mut self,
        mut i: usize,
        end: usize,
        scope: usize,
        table: &[usize],
        mut bind: Bind,
    ) -> usize {
        let stated = i < end && self.kw(i, "AS");
        if stated {
            i += 1;
        }
        let is_alias = i < end
            && self.name(i)
            && (stated
                || self.t[i].ident_quoted()
                || !(self.kw_any(i, NOT_ALIAS)
                    || self.kw_any(i, CLAUSES)
                    || self.kw_any(i, JOIN_WORDS)));
        if !is_alias {
            self.add_table(scope, table, bind);
            return i;
        }
        let label = i;
        i += 1;
        if i < end && self.is(i, TokenKind::LParen) && !self.kw_any(i + 1, &["NOLOCK"]) {
            // The alias renames the columns by position, so no name inside
            // is the renamed column any more.
            let close = self.close[i].min(end);
            let mut out = Out::default();
            for j in i + 1..close {
                if self.name(j) && (j == i + 1 || self.is(j - 1, TokenKind::Comma)) {
                    out.old |= self.key(j) == self.old;
                    out.new |= self.key(j) == self.new;
                    self.clear(j);
                }
            }
            bind = Bind::Derived(out);
            i = close + 1;
        }
        self.add(scope, Some(label), true, bind);
        i
    }

    // Columns ----------------------------------------------------------------

    fn owns_old(&self, bind: &Bind) -> Verdict {
        match bind {
            Bind::Target => Verdict::Yes,
            Bind::Known(columns) if columns.contains(&self.old) => Verdict::Other,
            Bind::Known(_) => Verdict::No,
            Bind::Derived(out) if out.flows => Verdict::Yes,
            Bind::Derived(out) if out.old => Verdict::Other,
            Bind::Derived(out) if out.unknown => Verdict::Maybe,
            Bind::Derived(_) => Verdict::No,
            Bind::Unknown => Verdict::Maybe,
        }
    }

    fn owns_new(&self, bind: &Bind) -> bool {
        match bind {
            Bind::Known(columns) => columns.contains(&self.new),
            Bind::Derived(out) => out.new,
            Bind::Target | Bind::Unknown => false,
        }
    }

    /// A bare column name, looked up from `scope` outwards.
    fn bare_column(&self, scope: usize) -> Resolved {
        let mut at = Some(scope);
        let mut crowded = false;
        while let Some(s) = at {
            let sources = self.scopes[s].sources.iter().filter(|x| !x.prefixed_only);
            let (mut yes, mut other, mut maybe) = (None, 0, 0);
            let mut twice = false;
            for source in sources {
                crowded |= self.owns_new(&source.bind);
                match self.owns_old(&source.bind) {
                    Verdict::Yes => {
                        twice |= yes.is_some();
                        yes = Some(source);
                    }
                    Verdict::Other => other += 1,
                    Verdict::Maybe => maybe += 1,
                    Verdict::No => {}
                }
            }
            match yes {
                Some(_) if twice || other > 0 || maybe > 0 => {
                    return Resolved::Unsure(Why::Ambiguous);
                }
                Some(source) if crowded => {
                    let shared = |x: &&Source| x.label == source.label;
                    let clear = self
                        .source_named(scope, &source.label)
                        .is_some_and(|x| std::ptr::eq(x, source))
                        && self.scopes[s].sources.iter().filter(shared).count() == 1;
                    return if source.label_text.is_empty() || !clear {
                        Resolved::Unsure(Why::NewNameTaken)
                    } else {
                        Resolved::Hit(Some(source.label_text.clone()))
                    };
                }
                Some(_) => return Resolved::Hit(None),
                None if other > 0 => return Resolved::NotIt,
                None if maybe > 0 => return Resolved::Unsure(Why::UnknownSource),
                None if self.scopes[s].alias_old => return Resolved::Unsure(Why::Ambiguous),
                None => {}
            }
            at = self.scopes[s].parent;
        }
        Resolved::Unsure(Why::Unresolved)
    }

    fn source_named(&self, scope: usize, key: &str) -> Option<&Source> {
        let mut at = Some(scope);
        while let Some(s) = at {
            if let Some(source) = self.scopes[s].sources.iter().find(|x| x.label == key) {
                return Some(source);
            }
            at = self.scopes[s].parent;
        }
        None
    }

    /// Whether `prefix`, as written, means this source of the same name.
    /// `None` when that cannot be told.
    fn placed(&self, prefix: &[usize], source: &Source) -> Option<bool> {
        let n = prefix.len();
        if n == 1 {
            return Some(true);
        }
        if source.aliased {
            return Some(false);
        }
        if n > 3 || self.gap(prefix) {
            return None;
        }
        if *source.schema.as_ref()? != self.key(prefix[n - 2]) {
            return Some(false);
        }
        Some(n == 2 || *source.database.as_ref()? == self.key(prefix[0]))
    }

    /// The source a prefix means, and why that is not certain.
    fn owner(&self, scope: usize, prefix: &[usize]) -> Option<(&Source, Option<Why>)> {
        let key = self.key(*prefix.last()?);
        let mut at = Some(scope);
        while let Some(s) = at {
            let (mut sure, mut open, mut count) = (None, None, 0);
            for source in self.scopes[s].sources.iter().filter(|x| x.label == key) {
                match self.placed(prefix, source) {
                    Some(true) => {
                        count += usize::from(!source.prefixed_only);
                        sure = sure.or(Some(source));
                    }
                    None => open = open.or(Some(source)),
                    Some(false) => {}
                }
            }
            if let Some(source) = sure.or(open) {
                let why = if count > 1 {
                    Some(Why::Ambiguous)
                } else {
                    open.map(|_| Why::SchemaNotStated)
                };
                return Some((source, why));
            }
            at = self.scopes[s].parent;
        }
        None
    }

    /// `a.b.c` in an expression.
    fn reference(&mut self, parts: &[usize], scope: usize) {
        let n = parts.len();
        if n == 1 {
            let i = parts[0];
            if self.renames_table() {
                return;
            }
            if self.key(i) == self.new && self.key(i) != self.old {
                if matches!(self.new_bare(scope), Verdict::Yes) {
                    self.note(i, Why::NewNameTaken);
                    self.clash = true;
                }
                return;
            }
            if self.key(i) != self.old {
                // `row_to_json(c)`: the whole row carries its column names.
                let row = self.target.db.family() == Dialect::Postgres
                    || self.target.db == DatabaseType::BigQuery;
                if row
                    && !self.is(i.wrapping_sub(1), TokenKind::Dot)
                    && let Some(source) = self.source_named(scope, &self.key(i))
                    && !source.prefixed_only
                    && self.owns_old(&source.bind) == Verdict::Yes
                {
                    self.note(i, Why::Star);
                }
                return;
            }
            match self.bare_column(scope) {
                Resolved::Hit(prefix) => {
                    self.bare.push(i);
                    self.hit(i, prefix.as_deref());
                }
                Resolved::NotIt => self.clear(i),
                Resolved::Unsure(why) => self.unsure(i, why),
            }
            return;
        }
        // The prefix is an alias, a table, or a qualified table; the rest may
        // be fields inside the column.
        for k in (1..n).rev() {
            let prefix = &parts[..k];
            let key = self.key(prefix[k - 1]);
            let Some((source, doubt)) = self.owner(scope, prefix) else {
                continue;
            };
            let verdict = self.owns_old(&source.bind);
            let is_target = matches!(source.bind, Bind::Target);
            let is_unknown = matches!(source.bind, Bind::Unknown);
            let aliased = source.aliased;
            if self.renames_table() {
                for &part in parts {
                    self.clear(part);
                }
                if key == self.table {
                    if let Some(why) = doubt {
                        self.unsure(prefix[k - 1], why);
                    } else if is_target && !aliased {
                        self.hit(prefix[k - 1], None);
                    } else if is_unknown && !aliased {
                        self.unsure(prefix[k - 1], Why::SchemaNotStated);
                    }
                }
                return;
            }
            for &part in prefix {
                self.clear(part);
            }
            let column = parts[k];
            if self.key(column) == self.old {
                match (doubt, verdict) {
                    (Some(why), _) => self.unsure(column, why),
                    (None, Verdict::Yes) => self.hit(column, None),
                    (None, Verdict::Other) => self.clear(column),
                    (None, Verdict::Maybe) => self.unsure(column, Why::UnknownSource),
                    (None, Verdict::No) => self.unsure(column, Why::Unresolved),
                }
            }
            return;
        }
        // No alias matches: a package, a record variable, or a sequence.
    }

    /// Whether a bare use of the new name would now also mean the target.
    fn new_bare(&self, scope: usize) -> Verdict {
        let mut at = Some(scope);
        while let Some(s) = at {
            let sources = &self.scopes[s].sources;
            if sources
                .iter()
                .any(|x| !x.prefixed_only && self.owns_old(&x.bind) == Verdict::Yes)
            {
                return Verdict::Yes;
            }
            if sources.iter().any(|x| self.owns_new(&x.bind)) {
                return Verdict::Other;
            }
            at = self.scopes[s].parent;
        }
        Verdict::No
    }

    /// Walk an expression: nested queries, then every name chain.
    fn exprs(&mut self, range: Range<usize>, scope: usize) {
        let mut i = range.start;
        while i < range.end {
            i = self.expr_step(i, range.end, scope);
        }
    }

    /// The grammar reads the word at `i` as something other than a column: a
    /// type, a field, a date part, a keyword.
    fn misplaced(&self, i: usize, end: usize) -> bool {
        let before = i.wrapping_sub(1);
        if self.is(before, TokenKind::Dot) || self.op(before, "::") {
            return true;
        }
        if self.t[i].ident_quoted() {
            return false;
        }
        if self.date_parts.contains(&i)
            || self.kw_any(before, &["NULLS", "CURRENT", "UNBOUNDED", "FETCH"])
            || (self.kw(i, "TIME") && self.kw(before, "AT"))
            || (self.kw(i, "ZONE") && self.kw(before, "TIME"))
        {
            return true;
        }
        let after_value = self.kw(before, "TO")
            || self.t.get(before).is_some_and(|t| {
                matches!(
                    t.kind,
                    TokenKind::RParen
                        | TokenKind::Number(_)
                        | TokenKind::StringLit(_)
                        | TokenKind::ParamMarker(_)
                )
            });
        if after_value && self.kw_any(i, DATE_PARTS) {
            return true;
        }
        i + 1 < end
            && self.name(i + 1)
            && !self.t[i + 1].ident_quoted()
            && ![
                FOLLOWERS,
                AFTER_OPERAND,
                OPERATOR_WORDS,
                NOT_ALIAS,
                CLAUSES,
                JOIN_WORDS,
                TSQL_STARTS,
                DATE_PARTS,
            ]
            .iter()
            .any(|words| self.kw_any(i + 1, words))
    }

    fn expr_step(&mut self, i: usize, end: usize, scope: usize) -> usize {
        if self.is(i, TokenKind::LParen) && self.starts_query(i + 1) {
            let close = self.close[i].min(end);
            self.query(i + 1..close, Some(scope), false);
            return close + 1;
        }
        // Oracle's `:new.col` arrives as a parameter and a chain.
        if self.is(i, TokenKind::ParamMarker(ParamStyle::ColonName))
            && self.is(i + 1, TokenKind::Dot)
            && self.name(i + 2)
        {
            if self.target.db.family() != Dialect::Oracle {
                // Snowflake's `source:customer.email` is a path in JSON.
                return self.chain(i + 2, end).1.max(i + 3);
            }
            let label = name_key(
                self.target.db,
                self.t[i].text.trim_start_matches(':'),
                false,
            );
            if !self.renames_table()
                && self.key(i + 2) == self.old
                && let Some(source) = self.source_named(scope, &label)
            {
                match self.owns_old(&source.bind) {
                    Verdict::Yes => self.hit(i + 2, None),
                    Verdict::Other => self.clear(i + 2),
                    _ => {}
                }
            }
            return i + 3;
        }
        if !self.name(i) {
            return i + 1;
        }
        let (parts, next) = self.chain(i, end);
        // `table.column%TYPE`, `table%ROWTYPE`
        if self.op(next, "%") && self.kw_any(next + 1, &["TYPE", "ROWTYPE"]) {
            self.anchored(&parts, self.kw(next + 1, "TYPE"));
            return next + 2;
        }
        if next > i + 1 && self.is(next - 1, TokenKind::Dot) {
            // `t.*` as an argument.
            if next < end && self.renames_table() {
                self.reference(&[parts, vec![next]].concat(), scope);
            }
            return next;
        }
        let after_as = i > 0 && self.kw(i - 1, "AS");
        if after_as && parts.len() == 1 {
            self.clear(i);
            return next;
        }
        if self.is(next, TokenKind::LParen) {
            // A function. `COUNT(*)` and the arguments follow in the loop.
            self.called(&parts);
            if self.kw_any(i, DATE_FUNCTIONS) {
                if self.target.db.family() == Dialect::SqlServer
                    && self.name(next + 1)
                    && self.is(next + 2, TokenKind::Comma)
                {
                    self.clear(next + 1);
                    return next + 3;
                }
                // Elsewhere the part may come last, or be a real column.
                let close = self.close[next].min(end);
                let mut start = next + 1;
                while start < close {
                    let stop = self.seek(start..close, |w, k| w.is(k, TokenKind::Comma));
                    if stop == start + 1 && self.kw_any(start, DATE_PARTS) {
                        self.date_parts.insert(start);
                    }
                    start = stop + 1;
                }
            }
            return next;
        }
        let named_argument = self.op(next, "=>") || self.op(next, ":=");
        let literal_prefix = matches!(
            self.t.get(next).map(|t| t.kind),
            Some(TokenKind::StringLit(_))
        );
        // `EXTRACT(year FROM …)`
        let field = self.kw(next, "FROM") && i > 0 && self.is(i - 1, TokenKind::LParen);
        if parts.len() == 1 && (named_argument || literal_prefix || field) {
            return next;
        }
        if parts.len() == 1
            && !self.renames_table()
            && self.key(i) == self.old
            && self.misplaced(i, end)
        {
            return next;
        }
        // In `total::money` a type has the new name, which hides nothing.
        if parts.len() == 1 && self.key(i) == self.new && self.op(i.wrapping_sub(1), "::") {
            return next;
        }
        self.reference(&parts, scope);
        next.max(i + 1)
    }

    /// `customers.email%TYPE` names the table directly.
    fn anchored(&mut self, parts: &[usize], column: bool) {
        let (table, field) = if column && parts.len() > 1 {
            (&parts[..parts.len() - 1], parts.last().copied())
        } else {
            (parts, None)
        };
        let bind = self.relation(table);
        if let Some(field) = field
            && !self.renames_table()
            && self.key(field) == self.old
        {
            match self.owns_old(&bind) {
                Verdict::Yes => self.hit(field, None),
                Verdict::Other => self.clear(field),
                _ => self.unsure(field, Why::UnknownSource),
            }
        }
    }

    // Queries ----------------------------------------------------------------

    fn starts_query(&self, mut i: usize) -> bool {
        while self.is(i, TokenKind::LParen) {
            i += 1;
        }
        self.kw_any(i, &["SELECT", "WITH"])
    }

    /// Read a whole query (`WITH`, set operations, brackets). `keep` says its
    /// column names are read by something else.
    fn query(&mut self, range: Range<usize>, parent: Option<usize>, keep: bool) -> Out {
        let ctes = self.ctes.len();
        let mut i = range.start;
        if self.kw(i, "WITH") {
            i = self.with(i + 1, range.end, parent);
        }
        let out = self.set_operation(i..range.end, parent, keep, None);
        self.ctes.truncate(ctes);
        out
    }

    /// Read `name [(columns)] AS (query), …`; the names stay in reach.
    fn with(&mut self, mut i: usize, end: usize, parent: Option<usize>) -> usize {
        let recursive = self.kw(i, "RECURSIVE");
        i += usize::from(recursive);
        // These let a CTE read itself without the word.
        let implied = matches!(
            self.target.db.family(),
            Dialect::SqlServer | Dialect::Oracle | Dialect::Sqlite
        ) || self.target.db == DatabaseType::Snowflake;
        loop {
            if !self.name(i) {
                return i;
            }
            let name = i;
            i += 1;
            let mut columns = None;
            if self.is(i, TokenKind::LParen) {
                let mut out = Out::default();
                for j in i + 1..self.close[i].min(end) {
                    if self.name(j) {
                        out.old |= self.key(j) == self.old;
                        out.new |= self.key(j) == self.new;
                        self.clear(j);
                    }
                }
                columns = Some(out);
                i = self.past(i);
            }
            if !self.kw(i, "AS") {
                return name;
            }
            i += 1;
            while self.kw_any(i, &["NOT", "MATERIALIZED"]) {
                i += 1;
            }
            if !self.is(i, TokenKind::LParen) {
                return name;
            }
            let close = self.close[i].min(end);
            self.clear(name);
            let slot = self.ctes.len();
            if self.renames_table() && self.key(name) == self.new {
                self.clash = true;
            }
            self.ctes.push(Cte {
                key: if recursive || implied {
                    self.key(name)
                } else {
                    String::new()
                },
                doubt: !recursive,
                out: columns.clone().unwrap_or(Out {
                    unknown: true,
                    ..Out::default()
                }),
            });
            let out = if self.starts_query(i + 1) {
                let depth = self.ctes.len();
                let mut j = i + 1;
                if self.kw(j, "WITH") && self.depth < MAX_DEPTH {
                    self.depth += 1;
                    j = self.with(j + 1, close, parent);
                    self.depth -= 1;
                }
                let own = columns.is_none().then_some(slot);
                let out = self.set_operation(j..close, parent, true, own);
                self.ctes.truncate(depth);
                out
            } else {
                let root = self.scope(parent);
                self.statements(i + 1..close, root);
                Out {
                    unknown: true,
                    ..Out::default()
                }
            };
            self.ctes[slot] = Cte {
                key: self.key(name),
                out: columns.unwrap_or(out),
                doubt: false,
            };
            i = close + 1;
            if !self.is(i, TokenKind::Comma) {
                return i;
            }
            i += 1;
        }
    }

    fn set_word(&self, i: usize) -> bool {
        self.kw_any(i, &["UNION", "EXCEPT", "INTERSECT", "MINUS"])
            && self.free_word(i)
            // `SELECT * EXCEPT (…)`
            && !(self.is(i + 1, TokenKind::LParen) && self.op(i.wrapping_sub(1), "*"))
    }

    fn set_operation(
        &mut self,
        range: Range<usize>,
        parent: Option<usize>,
        keep: bool,
        recursive: Option<usize>,
    ) -> Out {
        if self.depth >= MAX_DEPTH {
            return Out {
                unknown: true,
                ..Out::default()
            };
        }
        self.depth += 1;
        let mut first: Option<Out> = None;
        let mut i = range.start;
        while i < range.end {
            let stop = self.seek(i..range.end, Self::set_word);
            let last = stop >= range.end;
            let out = if self.is(i, TokenKind::LParen) {
                let close = self.close[i].min(stop);
                let out = self.query(i + 1..close, parent, keep);
                let scope = self.scope(parent);
                if close + 1 < stop {
                    self.order_by(close + 1..stop, scope, first.as_ref().unwrap_or(&out), true);
                }
                out
            } else {
                let outer = if last { first.clone() } else { None };
                self.select(i..stop, parent, keep, outer)
            };
            if first.is_none() {
                if let Some(slot) = recursive {
                    self.ctes[slot].out = out.clone();
                }
                first = Some(out);
            }
            i = stop + 1;
            while self.kw_any(i, &["ALL", "DISTINCT", "CORRESPONDING"]) {
                i += 1;
            }
        }
        self.depth -= 1;
        first.unwrap_or_default()
    }

    /// One `SELECT`. `combined` is the first branch's output when this is the
    /// last branch of a set operation, whose `ORDER BY` reads those names.
    fn select(
        &mut self,
        range: Range<usize>,
        parent: Option<usize>,
        keep: bool,
        combined: Option<Out>,
    ) -> Out {
        let scope = self.scope(parent);
        if !self.kw(range.start, "SELECT") {
            self.exprs(range, scope);
            return Out {
                unknown: true,
                ..Out::default()
            };
        }
        let end = range.end;
        let items_end = self.seek(range.start + 1..end, |w, i| {
            (w.kw(i, "FROM")
                && !w.kw(i.wrapping_sub(1), "DISTINCT")
                && !w.is(i - 1, TokenKind::Dot))
                || (w.free_word(i)
                    && i > range.start + 1
                    && w.kw_any(
                        i,
                        &["INTO", "BULK", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT"],
                    ))
        });
        let mut rest = items_end;
        if self.kw_any(rest, &["INTO", "BULK"]) {
            rest = self.seek(rest..end, |w, i| w.kw(i, "FROM"));
        }
        if self.kw(rest, "FROM") {
            rest = self.from(rest + 1, end, scope);
        }
        let out = self.items(range.start + 1..items_end, scope, keep);
        let order = self.seek(rest..end, |w, i| w.kw(i, "ORDER") && w.kw(i + 1, "BY"));
        self.exprs(rest..order, scope);
        if self.scopes[scope].alias_old && !self.renames_table() {
            // ClickHouse reads an alias before a column everywhere, and MySQL
            // may in HAVING.
            if self.target.db == DatabaseType::ClickHouse {
                self.demote(range.start..order, Why::Ambiguous);
            } else if self.target.db.family() == Dialect::MySql {
                let having = self.seek(rest..order, |w, i| w.kw(i, "HAVING"));
                self.demote(having..order, Why::Ambiguous);
            }
        }
        let names = combined.as_ref().unwrap_or(&out);
        self.order_by(order..end, scope, names, combined.is_some());
        out
    }

    /// `ORDER BY` reads output names before columns when an item is one name.
    /// Inside an expression PostgreSQL and SQL Server read columns; the others
    /// differ. After a set operation (`combined`) only output names exist.
    fn order_by(&mut self, range: Range<usize>, scope: usize, out: &Out, combined: bool) {
        if self.renames_table() {
            self.exprs(range, scope);
            return;
        }
        let columns_inside = !combined
            && matches!(
                self.target.db.family(),
                Dialect::Postgres | Dialect::SqlServer
            );
        let mut start = range.start;
        while start < range.end {
            let stop = self.seek(start..range.end, |w, i| w.is(i, TokenKind::Comma));
            let by = self.kw(start, "ORDER") && self.kw(start + 1, "BY");
            let at = if by { start + 2 } else { start };
            let alone = at < stop
                && self.name(at)
                && (at + 1 == stop
                    || self.kw_any(at + 1, &["ASC", "DESC", "NULLS", "COLLATE", "WITH"])
                    || self.kw_any(at + 1, CLAUSES));
            let mut rest = start;
            if alone && out.new && self.key(at) == self.new && self.new != self.old {
                // It keeps meaning the output column.
                rest = at + 1;
            } else if alone && self.key(at) == self.old {
                let other = out.old && !out.flows;
                if other {
                    self.clear(at);
                } else if out.old {
                    self.unsure(at, Why::Ambiguous);
                } else if combined && out.flows {
                    self.bare.push(at);
                    self.hit(at, None);
                } else if combined {
                    self.unsure(at, Why::UnknownSource);
                } else {
                    self.reference(&[at], scope);
                }
                if out.new {
                    // The new name would now mean another output column.
                    let plain = self
                        .found
                        .get(&at)
                        .and_then(|(text, _)| text.as_deref())
                        .is_some_and(|text| text == self.spelled(at));
                    if plain {
                        self.demote(at..at + 1, Why::NewNameTaken);
                    }
                }
                rest = at + 1;
            }
            self.exprs(rest..stop, scope);
            if combined || (self.scopes[scope].alias_old && !columns_inside) {
                self.demote(rest..stop, Why::Ambiguous);
            }
            start = stop + 1;
        }
    }

    /// The select list. A plain renamed column keeps its output name through
    /// an alias when something else reads that name.
    fn items(&mut self, range: Range<usize>, scope: usize, keep: bool) -> Out {
        let mut out = Out::default();
        let mut start = range.start;
        while self.kw_any(start, &["DISTINCT", "ALL", "STRAIGHT_JOIN"])
            || (start + 1 < range.end && self.free_word(start) && self.select_option(start))
        {
            start += 1;
            if self.kw(start, "ON") && self.is(start + 1, TokenKind::LParen) {
                self.exprs(start + 2..self.close[start + 1].min(range.end), scope);
                start = self.past(start + 1);
            }
        }
        let mut keep = keep;
        if self.kw(start, "AS") && self.kw_any(start + 1, &["STRUCT", "VALUE"]) {
            // The names become the fields of the struct.
            keep |= self.kw(start + 1, "STRUCT");
            start += 2;
        }
        if self.kw(start, "TOP") && !self.is(start + 1, TokenKind::Comma) {
            let from = start + 1;
            start = self.past(from);
            self.exprs(from..start.min(range.end), scope);
            if self.kw(start, "PERCENT") {
                start += 1;
            }
            if self.kw(start, "WITH") && self.kw(start + 1, "TIES") {
                start += 2;
            }
        }
        while start < range.end {
            let stop = self.seek(start..range.end, |w, i| w.is(i, TokenKind::Comma));
            self.item(start..stop, scope, keep, &mut out);
            start = stop + 1;
        }
        // The renamed column would come out next to one of the same name.
        self.clash |= keep && out.flows && out.new && !self.renames_table();
        out
    }

    /// More words that can stand between `SELECT` and the first column.
    fn select_option(&self, i: usize) -> bool {
        match self.target.db.connection_kind() {
            ConnectionKind::MySqlWire => self.kw_any(
                i,
                &[
                    "DISTINCTROW",
                    "HIGH_PRIORITY",
                    "SQL_SMALL_RESULT",
                    "SQL_BIG_RESULT",
                    "SQL_BUFFER_RESULT",
                    "SQL_CACHE",
                    "SQL_NO_CACHE",
                    "SQL_CALC_FOUND_ROWS",
                ],
            ),
            ConnectionKind::OracleNet => self.kw(i, "UNIQUE"),
            _ => false,
        }
    }

    /// PostgreSQL and Redshift name some expressions after a column in them.
    fn names_expressions(&self) -> bool {
        matches!(
            self.target.db.connection_kind(),
            ConnectionKind::PostgresWire | ConnectionKind::RedshiftWire
        )
    }

    /// The column that names the expression `r`: `(email)`, `email::text`,
    /// `CAST(email AS text)`, `email COLLATE "C"`, `CASE … ELSE email END`.
    fn named_by(&self, mut r: Range<usize>) -> Option<usize> {
        while !r.is_empty() {
            let last = r.end - 1;
            if self.is(r.start, TokenKind::LParen) && self.close[r.start] == last {
                r = r.start + 1..last;
                continue;
            }
            if self.kw(r.start, "CAST")
                && self.is(r.start + 1, TokenKind::LParen)
                && self.close[r.start + 1] == last
            {
                let stop = self.seek(r.start + 2..last, |w, i| w.kw(i, "AS"));
                r = r.start + 2..stop;
                continue;
            }
            if self.kw(r.start, "CASE") && self.kw(last, "END") {
                let mut cases = 0usize;
                let other = self.seek(r.start + 1..last, |w, i| {
                    if w.kw(i, "CASE") {
                        cases += 1;
                    } else if w.kw(i, "END") {
                        cases = cases.saturating_sub(1);
                    }
                    cases == 0 && w.kw(i, "ELSE")
                });
                r = (other + 1).min(last)..last;
                continue;
            }
            let cut = self.seek(r.clone(), |w, i| w.op(i, "::") || w.kw(i, "COLLATE"));
            if cut < r.end && cut > r.start {
                // Only a type or a collation may follow, or the cast is just
                // one side of an operator.
                let more = self.seek(cut..r.end, |w, i| {
                    let part = w.is(i, TokenKind::LParen)
                        || w.is(i, TokenKind::Dot)
                        || matches!(w.t[i].kind, TokenKind::Number(_))
                        || ["::", "[", "]", "[]"].iter().any(|op| w.op(i, op))
                        || w.kw_any(i, &["COLLATE", "TIME", "ZONE"])
                        || (w.name(i)
                            && !w.kw_any(i, OPERATOR_WORDS)
                            && !w.kw_any(i, &["ISNULL", "NOTNULL"]));
                    !part
                });
                if more < r.end {
                    return None;
                }
                r = r.start..cut;
                continue;
            }
            let (parts, next) = self.chain(r.start, r.end);
            return parts.last().copied().filter(|_| next == r.end);
        }
        None
    }

    fn item(&mut self, range: Range<usize>, scope: usize, keep: bool, out: &mut Out) {
        if range.is_empty() {
            return;
        }
        let last = range.end - 1;
        let (parts, next) = self.chain(range.start, range.end);
        // `*`, `t.*`
        if self.op(last, "*") && (last == range.start || self.is(last - 1, TokenKind::Dot)) {
            let binds: Vec<Bind> = if let Some(&label) = parts.last() {
                if self.renames_table() {
                    self.reference(&[parts.clone(), vec![last]].concat(), scope);
                }
                let bind = match self.owner(scope, &parts) {
                    Some((source, None)) => Some(source.bind.clone()),
                    _ => None,
                };
                if bind.is_none() && !self.renames_table() && self.key(label) == self.table {
                    self.note(last, Why::Star);
                }
                vec![bind.unwrap_or(Bind::Unknown)]
            } else {
                let sources = &self.scopes[scope].sources;
                sources
                    .iter()
                    .filter(|s| !s.prefixed_only)
                    .map(|s| s.bind.clone())
                    .collect()
            };
            for bind in &binds {
                match self.owns_old(bind) {
                    Verdict::Yes => {
                        out.flows = true;
                        if !self.renames_table() {
                            self.note(last, Why::Star);
                        }
                    }
                    Verdict::Other => out.old = true,
                    Verdict::Maybe => out.unknown = true,
                    Verdict::No => {}
                }
                out.new |= self.owns_new(bind);
            }
            return;
        }
        if self.op(range.start, "*")
            || (!parts.is_empty() && self.op(next, "*") && self.is(next - 1, TokenKind::Dot))
        {
            // `* EXCEPT (…)`, `* REPLACE (…)`
            out.unknown = true;
        }
        // T-SQL `alias = expression`
        if self.target.db.family() == Dialect::SqlServer
            && self.name(range.start)
            && self.op(range.start + 1, "=")
        {
            self.clear(range.start);
            out.old |= self.key(range.start) == self.old;
            out.new |= self.key(range.start) == self.new;
            self.exprs(range.start + 2..range.end, scope);
            self.scopes[scope].alias_old |= self.key(range.start) == self.old;
            return;
        }
        if !parts.is_empty() && next == range.end {
            // A plain column.
            let column = parts[parts.len() - 1];
            self.reference(&parts, scope);
            let is_old = self.key(column) == self.old;
            out.new |= self.key(column) == self.new;
            if is_old && !self.renames_table() {
                let hit = matches!(self.found.get(&column), Some((Some(_), _)));
                if hit && keep {
                    let own = self.t[column].text;
                    if let Some((Some(text), _)) = self.found.get_mut(&column) {
                        *text = format!("{text} AS {own}");
                    }
                    out.old = true;
                } else if hit {
                    out.flows = true;
                } else {
                    out.old = true;
                }
            }
            return;
        }
        // `(SELECT email …)` takes its name from the query.
        if self.names_expressions()
            && self.is(range.start, TokenKind::LParen)
            && self.close[range.start] == last
            && self.starts_query(range.start + 1)
        {
            let inner = self.query(range.start + 1..last, Some(scope), keep);
            out.old |= inner.old;
            out.flows |= inner.flows;
            out.new |= inner.new;
            out.unknown |= inner.unknown;
            return;
        }
        let two_word_type = self.names_expressions()
            && [
                ("DOUBLE", "PRECISION"),
                ("CHARACTER", "VARYING"),
                ("BIT", "VARYING"),
                ("TIME", "ZONE"),
            ]
            .iter()
            .any(|(first, second)| self.kw(last, second) && self.kw(last.wrapping_sub(1), first));
        let implicit = range.len() > 1
            && !two_word_type
            && self.name(last)
            && !self.is(last - 1, TokenKind::Dot)
            && !self.kw(last, "END")
            && (matches!(
                self.t[last - 1].kind,
                TokenKind::RParen | TokenKind::Number(_) | TokenKind::StringLit(_)
            ) || (self.name(last - 1) && !self.kw_any(last - 1, OPERATOR_WORDS)));
        if self.kw(last - usize::from(range.len() > 1), "AS") || implicit {
            self.clear(last);
            out.old |= self.key(last) == self.old;
            out.new |= self.key(last) == self.new;
            self.exprs(range.start..last, scope);
            self.scopes[scope].alias_old |= self.key(last) == self.old;
        } else {
            let column = if self.names_expressions() && !self.renames_table() {
                self.named_by(range.clone())
            } else {
                None
            };
            self.exprs(range, scope);
            let Some(column) = column else {
                return;
            };
            out.new |= self.key(column) == self.new;
            if self.key(column) == self.old {
                let hit = matches!(self.found.get(&column), Some((Some(_), _)));
                if hit && keep {
                    let own = self.t[column].text.to_string();
                    self.aliases.insert(column, (last, own));
                }
                if hit && !keep {
                    out.flows = true;
                } else {
                    out.old = true;
                }
            }
        }
    }

    // Statements --------------------------------------------------------------

    fn run(&mut self) {
        let root = self.scope(None);
        if let Some((schema, table)) = self.reading.trigger_table {
            let bind = self.named(schema, table);
            self.pseudo(root, &["NEW", "OLD"], bind);
        }
        self.statements(0..self.t.len(), root);
        self.settle_variables();
    }

    fn keep(&self) -> bool {
        self.reading.keep_output || self.routine
    }

    fn statements(&mut self, range: Range<usize>, root: usize) {
        let mut i = range.start;
        while i < range.end {
            let start = i;
            i = self.statement(i, range.end, root).max(i + 1);
            if std::mem::take(&mut self.clash) {
                for k in start..i {
                    if let Some((_, certainty @ Certainty::Proven)) = self.found.get_mut(&k) {
                        *certainty = Certainty::Unproven(Why::NewNameTaken);
                    }
                }
            }
        }
    }

    /// Read one statement, or step over one token of anything else.
    fn statement(&mut self, i: usize, limit: usize, root: usize) -> usize {
        let named = [i.wrapping_sub(1), i + 1]
            .iter()
            .any(|&n| self.is(n, TokenKind::Dot) || self.is(n, TokenKind::Comma));
        if named {
            return self.expr_step(i, limit, root);
        }
        if self.kw(i, "WITH") && self.name(i + 1) {
            let ctes = self.ctes.len();
            let next = self.with(i + 1, limit, Some(root));
            let end = if next > i + 1 {
                self.statement(next, limit, root)
            } else {
                i + 1
            };
            self.ctes.truncate(ctes);
            return end;
        }
        if self.kw(i, "SELECT") || (self.is(i, TokenKind::LParen) && self.starts_query(i)) {
            let end = self.query_end(i, limit);
            let keep = self.keep();
            self.query(i..end, Some(root), keep);
            return end;
        }
        let call = self.is(i + 1, TokenKind::LParen);
        let replace = self.kw(i, "REPLACE") && self.kw(i + 1, "INTO");
        if (self.kw(i, "INSERT") && !call) || replace {
            return self.insert(i, limit, root);
        }
        if self.kw(i, "UPDATE") && !call {
            return self.update(i, limit, root);
        }
        if self.kw(i, "UPDATE") && call && self.name(i + 2) {
            // T-SQL `IF UPDATE(column)` in a trigger.
            if !self.renames_table()
                && self.key(i + 2) == self.old
                && let Some(source) = self.source_named(root, &self.key_of("INSERTED"))
                && matches!(source.bind, Bind::Target)
            {
                self.hit(i + 2, None);
            }
            return self.past(i + 1);
        }
        if self.kw(i, "DELETE") && !call {
            return self.delete(i, limit, root);
        }
        if self.kw(i, "MERGE") && !call {
            return self.merge(i, limit, root);
        }
        if self.kw(i, "TRUNCATE") {
            let at = i + 1 + usize::from(self.kw(i + 1, "TABLE"));
            let (parts, next) = self.chain(at, limit);
            self.relation(&parts);
            return next.max(at);
        }
        if self.kw_any(i, &["CREATE", "ALTER"]) {
            return self.create(i, limit, root);
        }
        if self.kw_any(i, &["DROP", "GRANT", "REVOKE", "DENY", "COMMENT", "RENAME"]) && !call {
            let end = self.statement_end(i + 1, limit);
            self.defining.push(i..end);
            return end;
        }
        self.expr_step(i, limit, root)
    }

    fn key_of(&self, word: &str) -> String {
        name_key(self.target.db, word, false)
    }

    fn query_end(&self, i: usize, limit: usize) -> usize {
        let mut from = self.past(i);
        // T-SQL treats the next SELECT as a new statement unless a set
        // operation joins them.
        loop {
            let end = self.statement_end(from, limit);
            let joined = self.kw(end, "SELECT")
                && (self.kw_any(end.wrapping_sub(1), &["UNION", "EXCEPT", "INTERSECT"])
                    || (self.kw(end.wrapping_sub(1), "ALL")
                        && self.kw(end.wrapping_sub(2), "UNION")));
            if end >= limit || !joined {
                return end;
            }
            from = end + 1;
        }
    }

    /// Mark the bare names of a column list that belongs to `bind`.
    fn column_list(&mut self, range: Range<usize>, bind: &Bind) {
        if self.renames_table() {
            return;
        }
        for j in range {
            if self.name(j) && self.key(j) == self.old && !self.is(j + 1, TokenKind::Dot) {
                match self.owns_old(bind) {
                    Verdict::Yes => self.hit(j, None),
                    Verdict::Other => self.clear(j),
                    Verdict::Maybe => self.unsure(j, Why::UnknownSource),
                    Verdict::No => self.unsure(j, Why::Unresolved),
                }
            }
        }
    }

    /// `column = expression, …`. The left side is a column of the changed
    /// table whatever else is in reach.
    fn assignments(&mut self, range: Range<usize>, scope: usize, bind: Option<&Bind>) {
        let mut start = range.start;
        while start < range.end {
            let stop = self.seek(start..range.end, |w, i| w.is(i, TokenKind::Comma));
            let mut from = start;
            if let Some(bind) = bind {
                if self.name(start) && self.op(start + 1, "=") {
                    self.column_list(start..start + 1, bind);
                    from = start + 2;
                } else if self.is(start, TokenKind::LParen) && self.op(self.past(start), "=") {
                    let close = self.close[start].min(range.end);
                    self.column_list(start + 1..close, bind);
                    from = close + 2;
                }
            }
            self.exprs(from.min(stop)..stop, scope);
            start = stop + 1;
        }
    }

    /// `RETURNING` and `OUTPUT` lists, then the rest of the statement.
    fn tail(&mut self, range: Range<usize>, scope: usize) {
        let at = self.seek(range.clone(), |w, i| w.kw_any(i, &["RETURNING", "OUTPUT"]));
        self.exprs(range.start..at, scope);
        if at < range.end {
            let stop = self.seek(at + 1..range.end, |w, i| {
                w.kw_any(i, &["INTO", "FROM", "WHERE", "VALUES", "SELECT"])
            });
            // Oracle's list goes into variables and takes no aliases.
            let keep = self.keep() && self.target.db.family() != Dialect::Oracle;
            self.items(at + 1..stop, scope, keep);
            self.exprs(stop..range.end, scope);
        }
    }

    /// `AFTER INSERT AS`, `BEFORE UPDATE ON`: the word names an event.
    fn trigger_event(&self, next: usize) -> bool {
        self.kw_any(
            next,
            &["AS", "ON", "OR", "FOR", "STATISTICS", "NOT", "WHEN"],
        )
    }

    fn insert(&mut self, i: usize, limit: usize, root: usize) -> usize {
        let mut j = i + 1;
        if self.kw(j, "OR") && self.kw(j + 2, "INTO") {
            // SQLite: `INSERT OR IGNORE INTO`
            j += 2;
        }
        while self.kw_any(
            j,
            &[
                "INTO",
                "OVERWRITE",
                "IGNORE",
                "LOW_PRIORITY",
                "HIGH_PRIORITY",
                "DELAYED",
                "TABLE",
            ],
        ) {
            j += 1;
        }
        let (parts, next) = self.chain(j, limit);
        if parts.is_empty() || self.trigger_event(j) {
            return j;
        }
        let bind = self.relation(&parts);
        let scope = self.scope(Some(root));
        j = next;
        if self.kw(j, "AS") && self.name(j + 1) {
            self.add(scope, Some(j + 1), true, bind.clone());
            j += 2;
        } else {
            self.add_table(scope, &parts, bind.clone());
        }
        self.pseudo(scope, &["EXCLUDED", "INSERTED"], bind.clone());
        if self.is(j, TokenKind::LParen) && !self.starts_query(j) {
            self.column_list(j + 1..self.close[j].min(limit), &bind);
            j = self.past(j);
        }
        // The row source: a query, VALUES, EXEC, SET or DEFAULT VALUES.
        let source = self.seek(j..limit, |w, k| {
            w.is(k, TokenKind::Semicolon)
                || w.kw_any(
                    k,
                    &[
                        "SELECT", "WITH", "VALUES", "SET", "DEFAULT", "EXEC", "EXECUTE",
                    ],
                )
                || (w.is(k, TokenKind::LParen) && w.starts_query(k))
        });
        self.tail(j..source, scope);
        let after = |w: &Self, k: usize| {
            w.kw(k, "RETURNING") || (w.kw(k, "ON") && w.kw_any(k + 1, &["CONFLICT", "DUPLICATE"]))
        };
        let end;
        let rest;
        if self.kw_any(source, &["SELECT", "WITH"]) || self.is(source, TokenKind::LParen) {
            // A leading WITH hides the SELECT that ends a T-SQL statement.
            end = self.query_end(self.main_select(source, limit), limit);
            rest = self.seek(source..end, after);
            self.query(source..rest, Some(root), false);
        } else {
            end = self.statement_end((source + 1).min(limit), limit);
            rest = self.seek(source..end, after);
            if self.kw(source, "SET") {
                self.assignments(source + 1..rest, scope, Some(&bind));
            } else {
                self.exprs(source..rest, root);
            }
        }
        // ON CONFLICT (…) DO UPDATE SET …, ON DUPLICATE KEY UPDATE …
        let returning = self.seek(rest..end, |w, k| w.kw(k, "RETURNING"));
        let set = self.seek(rest..returning, |w, k| {
            w.kw(k, "SET") || (w.kw(k, "UPDATE") && w.kw(k.wrapping_sub(1), "KEY"))
        });
        self.exprs(rest..set, scope);
        if set < returning {
            let stop = self.seek(set + 1..returning, |w, k| w.kw(k, "WHERE"));
            self.assignments(set + 1..stop, scope, Some(&bind));
            self.exprs(stop..returning, scope);
        }
        self.tail(returning..end, scope);
        end
    }

    /// Where an UPDATE or DELETE ends; T-SQL's own `SET` and `FROM` belong.
    fn change_end(&self, i: usize, limit: usize) -> usize {
        let set = self.seek(i..limit, |w, k| {
            w.kw(k, "SET") || w.is(k, TokenKind::Semicolon)
        });
        self.statement_end((set + 1).min(limit), limit)
    }

    /// Drop a first table that only names a source of the FROM clause. `true`
    /// when that clause has another table of the same name instead.
    fn merge_sources(&mut self, scope: usize, first: usize) -> bool {
        let sources = &mut self.scopes[scope].sources;
        let later = sources.split_off(first);
        let mut apart = false;
        sources.retain(|s| {
            let named = |l: &&Source| l.label == s.label;
            if s.aliased || !later.iter().any(|l| named(&l)) {
                return true;
            }
            let same = later.iter().filter(named).any(|l| l.is_same(s));
            apart |= !same;
            !same
        });
        sources.extend(later);
        apart
    }

    fn update(&mut self, i: usize, limit: usize, root: usize) -> usize {
        let mut j = i + 1;
        if self.kw(j, "TOP") {
            j = self.past(j + 1);
        }
        while self.kw_any(j, &["ONLY", "IGNORE", "LOW_PRIORITY"]) {
            j += 1;
        }
        if (!self.name(j) && !self.is(j, TokenKind::LParen)) || self.trigger_event(j) {
            return j;
        }
        let set = self.seek(j..limit, |w, k| {
            w.kw(k, "SET") || w.is(k, TokenKind::Semicolon) || w.is(k, TokenKind::RParen)
        });
        if !self.kw(set, "SET") {
            return j;
        }
        let end = self.change_end(i + 1, limit);
        let scope = self.scope(Some(root));
        let label = {
            let (parts, _) = self.chain(j, set);
            parts.last().map(|&p| self.key(p))
        };
        self.from(j, set, scope);
        let first = self.scopes[scope].sources.len();
        let changed = self.scopes[scope].sources.first().map(|s| s.bind.clone());
        let from = self.seek(set + 1..end, |w, k| {
            w.kw(k, "FROM") && !w.kw(k.wrapping_sub(1), "DISTINCT")
        });
        let mut rest = self.seek(set + 1..end, |w, k| {
            w.kw_any(
                k,
                &["FROM", "WHERE", "RETURNING", "OUTPUT", "ORDER", "LIMIT"],
            )
        });
        let set_end = rest;
        let mut bind = changed;
        if from < end {
            rest = self.from(from + 1, end, scope);
            // `UPDATE c SET … FROM customers c` changes the aliased table.
            let sources = &self.scopes[scope].sources;
            if let Some(label) = label
                && let Some(source) = sources[first..].iter().find(|s| {
                    s.label == label && sources.first().is_some_and(|table| s.is_same(table))
                })
            {
                bind = Some(source.bind.clone());
            }
            if self.merge_sources(scope, first) {
                // The changed table may be either of the two.
                self.demote(j..set, Why::Ambiguous);
                bind = Some(Bind::Unknown);
            }
        }
        if let Some(bind) = &bind {
            self.pseudo(scope, &["INSERTED", "DELETED"], bind.clone());
        }
        let one_table = first == 1;
        self.assignments(set + 1..set_end, scope, bind.as_ref().filter(|_| one_table));
        if set_end < from {
            self.tail(set_end..from.min(end), scope);
        }
        if from < end {
            self.tail(rest..end, scope);
        }
        end
    }

    fn delete(&mut self, i: usize, limit: usize, root: usize) -> usize {
        let mut j = i + 1;
        if self.kw(j, "TOP") {
            j = self.past(j + 1);
        }
        if self.kw(j, "FROM") {
            j += 1;
        }
        if !self.name(j) || self.trigger_event(j) {
            return j;
        }
        let end = self.statement_end(j, limit);
        let scope = self.scope(Some(root));
        let again = self.seek(j..end, |w, k| {
            w.kw(k, "FROM") || (w.kw(k, "USING") && !w.is(k + 1, TokenKind::LParen))
        });
        let mut rest = self.from(j, again, scope);
        let first = self.scopes[scope].sources.len();
        let bind = self.scopes[scope].sources.first().map(|s| s.bind.clone());
        if again < end {
            self.pseudo_for_delete(scope, bind);
            self.tail(rest..again, scope);
            rest = self.from(again + 1, end, scope);
            if self.merge_sources(scope, first) {
                self.demote(j..again, Why::Ambiguous);
            }
        } else {
            self.pseudo_for_delete(scope, bind);
        }
        self.tail(rest..end, scope);
        end
    }

    fn pseudo_for_delete(&mut self, scope: usize, bind: Option<Bind>) {
        if let Some(bind) = bind {
            self.pseudo(scope, &["DELETED"], bind);
        }
    }

    fn merge(&mut self, i: usize, limit: usize, root: usize) -> usize {
        let mut j = i + 1;
        if self.kw(j, "INTO") {
            j += 1;
        }
        let end = self.seek(j..limit, |w, k| {
            w.is(k, TokenKind::Semicolon) || w.kw(k, "GO") && w.free_word(k)
        });
        let using = self.seek(j..end, |w, k| w.kw(k, "USING"));
        if using == end || !self.name(j) {
            return j;
        }
        let scope = self.scope(Some(root));
        self.from(j, using, scope);
        let Some(bind) = self.scopes[scope].sources.first().map(|s| s.bind.clone()) else {
            return end;
        };
        let mut k = self.from(using + 1, end, scope);
        self.pseudo(scope, &["INSERTED", "DELETED"], bind.clone());
        while k < end {
            if self.kw(k, "INSERT") && self.is(k + 1, TokenKind::LParen) {
                self.column_list(k + 2..self.close[k + 1].min(end), &bind);
                k = self.past(k + 1);
            } else if self.kw(k, "SET") {
                let stop = self.seek(k + 1..end, |w, n| {
                    w.free_word(n)
                        && w.kw_any(n, &["WHEN", "WHERE", "DELETE", "OUTPUT", "RETURNING"])
                });
                self.assignments(k + 1..stop, scope, Some(&bind));
                k = stop;
            } else if self.kw_any(k, &["OUTPUT", "RETURNING"]) {
                self.tail(k..end, scope);
                k = end;
            } else {
                k = self.expr_step(k, end, scope);
            }
        }
        end
    }

    fn create(&mut self, i: usize, limit: usize, root: usize) -> usize {
        const KINDS: &[&str] = &[
            "VIEW",
            "TRIGGER",
            "PROCEDURE",
            "PROC",
            "FUNCTION",
            "PACKAGE",
            "TABLE",
            "INDEX",
            "TYPE",
            "SCHEMA",
            "SEQUENCE",
            "SYNONYM",
            "STATISTICS",
            "POLICY",
            "RULE",
            "USER",
            "ROLE",
            "EVENT",
            "DATABASE",
        ];
        let kind = self.seek(i + 1..limit.min(i + 14), |w, k| {
            w.kw_any(k, KINDS) || w.is(k, TokenKind::Semicolon)
        });
        if !self.kw_any(kind, KINDS) {
            return i + 1;
        }
        if self.kw(kind, "VIEW") {
            let start = self.seek(kind + 1..limit, |w, k| {
                (w.kw(k, "AS") && w.starts_query(k + 1)) || w.is(k, TokenKind::Semicolon)
            });
            // `CREATE VIEW v (email)`: the list names the view's own columns.
            for k in kind + 1..start {
                self.clear(k);
            }
            if !self.kw(start, "AS") {
                return start;
            }
            let end = self.query_end(self.main_select(start + 1, limit), limit);
            self.query(start + 1..end, None, true);
            return end;
        }
        if self.kw(kind, "TABLE") {
            let end = self.statement_end(kind + 1, limit);
            let start = self.seek(kind + 1..end, |w, k| w.kw(k, "AS") && w.starts_query(k + 1));
            if start < end {
                self.defining.push(i..start);
                let end = self.query_end(self.main_select(start + 1, limit), limit);
                self.query(start + 1..end, None, true);
                return end;
            }
            self.defining.push(i..end);
            return end;
        }
        if self.kw(kind, "TRIGGER") {
            self.routine = true;
            let on = self.seek(kind + 1..limit, |w, k| {
                w.kw(k, "ON") || w.is(k, TokenKind::Semicolon) || w.kw(k, "BEGIN")
            });
            if !self.kw(on, "ON") {
                return kind + 1;
            }
            let (parts, next) = self.chain(on + 1, limit);
            let bind = self.relation(&parts);
            self.scopes[root].sources.retain(|s| !s.prefixed_only);
            self.pseudo(root, &["NEW", "OLD", "INSERTED", "DELETED"], bind.clone());
            let of = self.seek(kind + 1..on, |w, k| w.kw(k, "OF"));
            self.column_list(of..on, &bind);
            // SQLite and Oracle put `UPDATE OF` words before ON; what follows
            // is the condition and the body.
            return next.max(on + 1);
        }
        if self.kw_any(kind, &["PROCEDURE", "PROC", "FUNCTION", "PACKAGE", "EVENT"]) {
            self.routine = true;
            let (parts, next) = self.chain(kind + 1, limit);
            for part in parts {
                self.clear(part);
            }
            return next.max(kind + 1);
        }
        let end = self.statement_end(kind + 1, limit);
        self.defining.push(i..end);
        end
    }

    /// The first SELECT of a query that may start with `WITH` or a bracket.
    fn main_select(&self, i: usize, limit: usize) -> usize {
        if self.kw(i, "WITH") {
            self.seek(i..limit, |w, k| w.kw(k, "SELECT"))
        } else {
            i
        }
    }

    /// A routine that declares the old name as a variable makes every bare
    /// use of it uncertain. One that declares the new name may use it anywhere,
    /// so nothing in it is certain.
    fn settle_variables(&mut self) {
        if self.renames_table() {
            return;
        }
        self.taken |= self.routine && self.new != self.old && self.declares(&self.new);
        self.declared |= self.taken || (self.routine && self.declares(&self.old));
        if self.taken {
            for (_, certainty) in self.found.values_mut() {
                if *certainty == Certainty::Proven {
                    *certainty = Certainty::Unproven(Why::VariableWithSameName);
                }
            }
        }
        if self.declared {
            for i in std::mem::take(&mut self.bare) {
                if let Some((_, certainty)) = self.found.get_mut(&i) {
                    *certainty = Certainty::Unproven(Why::VariableWithSameName);
                }
            }
        }
    }

    /// Whether the text looks like it declares `name`.
    fn declares(&self, name: &str) -> bool {
        // Variables start with `@` there.
        if self.target.db.family() == Dialect::SqlServer {
            return false;
        }
        // `p IN varchar2` is a parameter, `p IN (…)` a test.
        let tested = |i: usize| self.kw(i, "IN") && self.is(i + 1, TokenKind::LParen);
        (0..self.t.len()).any(|i| {
            self.name(i)
                && self.key(i) == name
                && !self.cleared.contains(&i)
                && matches!(
                    self.found.get(&i),
                    None | Some((_, Certainty::Unproven(Why::Unresolved)))
                )
                && !self.is(i.wrapping_sub(1), TokenKind::Dot)
                && ((self.name(i + 1) && !self.kw_any(i + 1, AFTER_OPERAND) && !tested(i + 1))
                    || self.declared_in_list(i))
        })
    }

    /// MySQL's `DECLARE email, phone VARCHAR(50)`.
    fn declared_in_list(&self, mut i: usize) -> bool {
        while i >= 2 && self.is(i - 1, TokenKind::Comma) && self.name(i - 2) {
            i -= 2;
        }
        i > 0 && self.kw(i - 1, "DECLARE")
    }

    // The rest ----------------------------------------------------------------

    /// Turn the walk into findings, and list every other place the old name
    /// appears: names nothing explained, strings and comments.
    fn sweep(self, text: &str, offset: usize, level: usize, out: &mut Vec<Found>) {
        let shift = |t: &Token<'_>| t.span.start + offset..t.span.end + offset;
        for (i, token) in self.t.iter().enumerate() {
            if let Some((replacement, certainty)) = self.found.get(&i) {
                let certainty = if self.balanced {
                    *certainty
                } else {
                    Certainty::Unproven(Why::NotParsed)
                };
                let mut span = shift(token);
                let mut replacement = replacement.clone();
                if let Some((last, own)) = self.aliases.get(&i)
                    && let Some(new) = &mut replacement
                {
                    let end = self.t[*last].span.end;
                    new.push_str(&text[token.span.end..end]);
                    new.push_str(&format!(" AS {own}"));
                    span.end = end + offset;
                }
                out.push(Found {
                    span,
                    replacement,
                    certainty,
                });
            } else if self.name(i) && self.key(i) == self.old && !self.cleared.contains(&i) {
                let why = if self.defining.iter().any(|r| r.contains(&i)) {
                    Why::Definition
                } else {
                    Why::Unresolved
                };
                out.push(Found {
                    span: shift(token),
                    replacement: Some(self.spelled(i)),
                    certainty: Certainty::Unproven(why),
                });
            }
        }
        // Text and comments only count where the table is spoken of: a column
        // called `name` would otherwise list every sentence.
        let relevant = self.renames_table()
            || !self.found.is_empty()
            || !word_spans(text, &self.target.table).is_empty();
        let sql_body = self.t.windows(2).any(|w| {
            w[0].text.eq_ignore_ascii_case("LANGUAGE")
                && ["sql", "plpgsql"]
                    .iter()
                    .any(|l| w[1].ident_text().trim_matches('\'').eq_ignore_ascii_case(l))
        });
        let outer = Outer {
            declared: self.declared,
            taken: self.taken,
            moved_schema: self.moved_schema,
            moved_database: self.moved_database,
            temp: self.temp.clone(),
        };
        for token in self.all {
            let why = match token.kind {
                TokenKind::Comment(_) => Why::Comment,
                TokenKind::StringLit(StringShape::DollarQuoted)
                    if sql_body && level < 3 && self.balanced =>
                {
                    if let Some(body) = dollar_body(token.text) {
                        let at = offset + token.span.start + body.start;
                        find_at(
                            &token.text[body],
                            at,
                            self.target,
                            self.catalog,
                            self.reading,
                            Some(&outer),
                            level + 1,
                            out,
                        );
                    }
                    continue;
                }
                TokenKind::StringLit(_) | TokenKind::Ident(IdentQuote::DoubleQuote) => Why::Text,
                // BigQuery quotes a whole path: `project.dataset.table`.
                TokenKind::Ident(IdentQuote::Backtick) if token.text.contains('.') => Why::Text,
                _ => continue,
            };
            let path = token.kind == TokenKind::Ident(IdentQuote::Backtick);
            if !relevant || (why == Why::Text && !path && self.is_name_token(token)) {
                continue;
            }
            for span in word_spans(token.text, self.target.old_name()) {
                let mut new = self.target.new_name.clone();
                if why == Why::Text && !path {
                    new = new.replace('\'', "''");
                }
                out.push(Found {
                    span: offset + token.span.start + span.start
                        ..offset + token.span.start + span.end,
                    replacement: Some(new),
                    certainty: Certainty::Unproven(why),
                });
            }
        }
    }

    /// Whether a double-quoted token is a name here.
    fn is_name_token(&self, token: &Token<'_>) -> bool {
        token.is_word() && !self.double_quotes_text()
    }
}

/// The text between the tags of a dollar-quoted string.
fn dollar_body(text: &str) -> Option<Range<usize>> {
    let tag = text.get(1..)?.find('$')? + 2;
    (text.len() >= tag * 2).then(|| tag..text.len() - tag)
}

/// Whole-word matches of `word` in `text`, without case.
pub fn word_spans(text: &str, word: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if word.is_empty() {
        return out;
    }
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let mut before: Option<char> = None;
    let mut skip = 0;
    for (at, c) in text.char_indices() {
        if at >= skip
            && !before.is_some_and(part)
            && let Some(slice) = text.get(at..at + word.len())
            && slice.eq_ignore_ascii_case(word)
            && !text[at + word.len()..].chars().next().is_some_and(part)
        {
            out.push(at..at + word.len());
            skip = at + word.len();
        }
        before = Some(c);
    }
    out
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
