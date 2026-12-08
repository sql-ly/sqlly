//! Read a view's definition into the visual query builder's model.
//!
//! The reader is deliberately strict: anything the builder cannot hold
//! faithfully is reported as [`Unsupported`] rather than approximated, so
//! designing a view can never silently drop part of its definition.
//! Expressions the builder has no structured form for (calculated columns,
//! compound join conditions, complex filters, HAVING) are kept as written.

use sqlly_core::ObjectKind;
use sqlly_intel::intellisense::CompletionCatalog;
use sqlly_lang::sqllex::{NumberShape, StringShape, TokenKind};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use super::lex::{
    Tok, any_top_level, ident_value, is_name, is_word, join, lex, matching_paren, names_eq,
    split_commas, sql_equivalent, strip_parens, word_at,
};
use crate::grid_filter_builder::{BuilderOp, predicate_sql};
use crate::query_builder_model::{
    Aggregate, Condition, EXPRESSION_TABLE, Join, JoinKind, OrderBy, QueryBuilderState,
    SelectedColumn, SortDir, TableRef,
};

/// The parts of a stored `CREATE VIEW` statement around its SELECT, kept so
/// an ALTER can carry the view's options forward unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewDefinition {
    pub schema: Option<String>,
    pub name: Option<String>,
    /// Text between `CREATE [OR REPLACE]` and `VIEW` (MySQL `ALGORITHM=…
    /// DEFINER=… SQL SECURITY …`, SQLite `TEMP`).
    pub create_options: String,
    /// Text between the view name / column list and `AS` (SQL Server
    /// `WITH SCHEMABINDING`, PostgreSQL `WITH (security_barrier)`).
    pub with_options: String,
    /// An explicit `(col, …)` list after the view name.
    pub column_list: Vec<String>,
    /// The SELECT as stored (comments included), without a trailing `;`
    /// or check option.
    pub select_sql: String,
    /// `WITH [CASCADED | LOCAL] CHECK OPTION`, as written.
    pub check_option: Option<String>,
}

/// Why a view can't be opened in the designer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsupported {
    /// Not readable as one SELECT statement.
    Unreadable,
    /// The definition is something other than a SELECT.
    NotASelect,
    /// A SELECT with no FROM clause.
    NoFrom,
    /// A SQL construct the builder has no place for, named by its syntax
    /// (`UNION`, `WITH … AS (…)`, `CROSS APPLY`, …).
    Construct(String),
    /// Two sources share one alias (two unaliased tables with one name).
    DuplicateAlias(String),
    /// The view's explicit column list doesn't line up with its SELECT.
    ColumnListMismatch,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Unreadable => {
                crate::localization::text("query.builder.view.unsupported_unreadable")
            }
            Self::NotASelect => {
                crate::localization::text("query.builder.view.unsupported_not_select")
            }
            Self::NoFrom => crate::localization::text("query.builder.view.unsupported_no_from"),
            Self::Construct(construct) => crate::localization::format(
                "query.builder.view.unsupported_construct",
                &[("construct", construct)],
            ),
            Self::DuplicateAlias(alias) => crate::localization::format(
                "query.builder.view.unsupported_duplicate_alias",
                &[("alias", alias)],
            ),
            Self::ColumnListMismatch => {
                crate::localization::text("query.builder.view.unsupported_column_list")
            }
        };
        f.write_str(&text)
    }
}

/// A SELECT read into the builder's model.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedView {
    pub state: QueryBuilderState,
    /// The source had comments, which the designer does not keep.
    pub comments_dropped: bool,
}

fn construct(text: &str) -> Unsupported {
    Unsupported::Construct(text.to_string())
}

/// Lines that are only a `GO` batch separator, which a fetched SQL Server
/// definition may end with.
fn strip_go_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim().eq_ignore_ascii_case("GO"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Split a stored view definition (`CREATE VIEW … AS SELECT …`, or a bare
/// SELECT) into its parts.
pub fn split_view_definition(
    definition: &str,
    db: DatabaseType,
) -> Result<ViewDefinition, Unsupported> {
    let text = strip_go_lines(definition);
    // Lexical problems in the SELECT are caught when it is read; the
    // header may hold engine syntax the lexer doesn't know (MySQL's
    // DEFINER=`user`@`host`), which is only ever copied, never read.
    let lexed = lex(&text, db.family());
    let toks = &lexed.toks;
    let slice = |from: usize, to: usize| -> String {
        if from >= to {
            return String::new();
        }
        text[toks[from].start..toks[to - 1].end].trim().to_string()
    };
    let Some(create) = toks.iter().position(|t| is_word(t, "CREATE")) else {
        // A bare SELECT (or WITH …), the way some catalogs store a view.
        let end = top_level_semicolon(toks, 0).unwrap_or(toks.len());
        if end == 0 {
            return Err(Unsupported::Unreadable);
        }
        return Ok(ViewDefinition {
            select_sql: slice(0, end),
            ..Default::default()
        });
    };
    let mut i = create + 1;
    if word_at(toks, i, "OR") && (word_at(toks, i + 1, "REPLACE") || word_at(toks, i + 1, "ALTER"))
    {
        i += 2;
    }
    let options_start = i;
    while i < toks.len() && !is_word(&toks[i], "VIEW") {
        if is_word(&toks[i], "MATERIALIZED") {
            return Err(construct("MATERIALIZED VIEW"));
        }
        if is_word(&toks[i], "RECURSIVE") {
            return Err(construct("RECURSIVE VIEW"));
        }
        i += 1;
    }
    if i >= toks.len() {
        return Err(Unsupported::NotASelect);
    }
    let create_options = slice(options_start, i);
    i += 1;
    if word_at(toks, i, "IF") && word_at(toks, i + 1, "NOT") && word_at(toks, i + 2, "EXISTS") {
        i += 3;
    }
    let mut parts = Vec::new();
    while let Some(t) = toks.get(i)
        && is_name(t)
    {
        parts.push(ident_value(db, t));
        i += 1;
        if toks.get(i).is_some_and(|t| t.kind == TokenKind::Dot) {
            i += 1;
        } else {
            break;
        }
    }
    let Some(name) = parts.pop() else {
        return Err(Unsupported::Unreadable);
    };
    let schema = parts.pop();
    let mut column_list = Vec::new();
    if toks.get(i).is_some_and(|t| t.kind == TokenKind::LParen) {
        let close = matching_paren(toks, i).ok_or(Unsupported::Unreadable)?;
        for item in split_commas(&toks[i + 1..close]) {
            match item {
                [t] if is_name(t) => column_list.push(ident_value(db, t)),
                _ => return Err(Unsupported::Unreadable),
            }
        }
        i = close + 1;
    }
    let with_start = i;
    let mut depth = 0i32;
    while let Some(t) = toks.get(i) {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ if depth == 0 && is_word(t, "AS") => break,
            _ => {}
        }
        i += 1;
    }
    if i >= toks.len() {
        return Err(Unsupported::Unreadable);
    }
    let with_options = slice(with_start, i);
    let select_start = i + 1;
    let mut select_end = top_level_semicolon(toks, select_start).unwrap_or(toks.len());
    // Trailing WITH [CASCADED | LOCAL] CHECK OPTION.
    let mut check_option = None;
    if select_end >= select_start + 3
        && word_at(toks, select_end - 1, "OPTION")
        && word_at(toks, select_end - 2, "CHECK")
    {
        let mut with_at = select_end - 3;
        if word_at(toks, with_at, "CASCADED") || word_at(toks, with_at, "LOCAL") {
            with_at = with_at.saturating_sub(1);
        }
        if word_at(toks, with_at, "WITH") && with_at > select_start {
            check_option = Some(slice(with_at, select_end));
            select_end = with_at;
        }
    }
    if select_end <= select_start {
        return Err(Unsupported::Unreadable);
    }
    Ok(ViewDefinition {
        schema,
        name: Some(name),
        create_options,
        with_options,
        column_list,
        select_sql: slice(select_start, select_end),
        check_option,
    })
}

fn top_level_semicolon(toks: &[Tok<'_>], from: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(from) {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Semicolon if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// Split a definition and read its SELECT, applying an explicit view column
/// list as the select-list aliases.
pub fn parse_view_definition(
    definition: &str,
    db: DatabaseType,
    catalog: &CompletionCatalog,
) -> Result<(ViewDefinition, ParsedView), Unsupported> {
    let parts = split_view_definition(definition, db)?;
    let mut parsed = parse_select(&parts.select_sql, db, catalog)?;
    if !parts.column_list.is_empty() {
        let cols = &mut parsed.state.columns;
        let has_star = cols
            .iter()
            .any(|c| c.expression.as_deref().is_some_and(|e| e.ends_with('*')));
        if has_star || cols.len() != parts.column_list.len() {
            return Err(Unsupported::ColumnListMismatch);
        }
        for (col, name) in cols.iter_mut().zip(&parts.column_list) {
            col.alias = Some(name.clone());
        }
    }
    // Comments anywhere in the stored definition (a header block before
    // CREATE VIEW included) are not carried into the script the designer
    // writes.
    parsed.comments_dropped |= lex(definition, db.family()).had_comment;
    Ok((parts, parsed))
}

#[derive(Default)]
struct Clauses<'t, 'a> {
    select: &'t [Tok<'a>],
    from: Option<&'t [Tok<'a>]>,
    where_: Option<&'t [Tok<'a>]>,
    group_by: Option<&'t [Tok<'a>]>,
    having: Option<&'t [Tok<'a>]>,
    order_by: Option<&'t [Tok<'a>]>,
    limit: Option<&'t [Tok<'a>]>,
    fetch: Option<&'t [Tok<'a>]>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ClauseKind {
    Select,
    From,
    Where,
    GroupBy,
    Having,
    OrderBy,
    Limit,
    Fetch,
}

/// Split the tokens after SELECT into clauses at depth-0 clause keywords.
fn split_clauses<'t, 'a>(toks: &'t [Tok<'a>]) -> Result<Clauses<'t, 'a>, Unsupported> {
    let mut marks: Vec<(ClauseKind, usize, usize)> = vec![(ClauseKind::Select, 0, 0)];
    let mut depth = 0i32;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        let after_dot = i > 0 && toks[i - 1].kind == TokenKind::Dot;
        if depth != 0 || after_dot || !matches!(t.kind, TokenKind::Keyword | TokenKind::Ident(_)) {
            i += 1;
            continue;
        }
        let word = t.text.to_ascii_uppercase();
        let mut found = |kind: ClauseKind, len: usize| {
            marks.push((kind, i, i + len));
        };
        match word.as_str() {
            _ if super::lex::is_quoted(t) => {}
            "FROM" => found(ClauseKind::From, 1),
            "WHERE" => found(ClauseKind::Where, 1),
            "GROUP" if word_at(toks, i + 1, "BY") => found(ClauseKind::GroupBy, 2),
            "HAVING" => found(ClauseKind::Having, 1),
            "ORDER" if word_at(toks, i + 1, "BY") => found(ClauseKind::OrderBy, 2),
            "LIMIT" => found(ClauseKind::Limit, 1),
            "FETCH" => found(ClauseKind::Fetch, 1),
            "OFFSET" => return Err(construct("OFFSET")),
            "UNION" | "INTERSECT" | "EXCEPT" | "MINUS" => return Err(construct(&word)),
            "INTO" => return Err(construct("SELECT … INTO")),
            "FOR" => {
                let next = toks
                    .get(i + 1)
                    .map(|t| t.text.to_ascii_uppercase())
                    .unwrap_or_default();
                return Err(construct(format!("FOR {next}").trim_end()));
            }
            "OPTION" => return Err(construct("OPTION (…)")),
            "WINDOW" => return Err(construct("WINDOW")),
            "QUALIFY" => return Err(construct("QUALIFY")),
            "LOCK" => return Err(construct("LOCK IN SHARE MODE")),
            _ => {}
        }
        i += 1;
    }
    let mut clauses = Clauses::default();
    for (n, (kind, _, body_start)) in marks.iter().enumerate() {
        if n > 0 && marks[n - 1].0 >= *kind {
            // Out of order or repeated clause: not a shape we understand.
            return Err(Unsupported::Unreadable);
        }
        let end = marks.get(n + 1).map_or(toks.len(), |m| m.1);
        let body = &toks[*body_start..end];
        if body.is_empty() {
            return Err(Unsupported::Unreadable);
        }
        match kind {
            ClauseKind::Select => clauses.select = body,
            ClauseKind::From => clauses.from = Some(body),
            ClauseKind::Where => clauses.where_ = Some(body),
            ClauseKind::GroupBy => clauses.group_by = Some(body),
            ClauseKind::Having => clauses.having = Some(body),
            ClauseKind::OrderBy => clauses.order_by = Some(body),
            ClauseKind::Limit => clauses.limit = Some(body),
            ClauseKind::Fetch => clauses.fetch = Some(body),
        }
    }
    Ok(clauses)
}

struct Reader<'c> {
    db: DatabaseType,
    catalog: &'c CompletionCatalog,
    state: QueryBuilderState,
    /// Whether each table was given an alias in the source.
    explicit_alias: Vec<bool>,
    /// The catalog's column list for each table, when the catalog has it.
    known_columns: Vec<Option<Vec<String>>>,
    /// Columns the definition references on each table, for tables the
    /// catalog doesn't (yet) describe.
    referenced: Vec<Vec<String>>,
    /// Select-list aliases, which a bare name may refer to in GROUP BY and
    /// ORDER BY on some engines; such names are never resolved to columns.
    select_aliases: Vec<String>,
}

/// Read a SELECT into the builder's model. `catalog` lets bare column names
/// resolve to their table and fills each table card's column list; an empty
/// catalog still reads the view, leaving bare names as expressions.
pub fn parse_select(
    sql: &str,
    db: DatabaseType,
    catalog: &CompletionCatalog,
) -> Result<ParsedView, Unsupported> {
    let lexed = lex(sql, db.family());
    if lexed.error {
        return Err(Unsupported::Unreadable);
    }
    let mut toks: &[Tok<'_>] = &lexed.toks;
    while toks.last().is_some_and(|t| t.kind == TokenKind::Semicolon) {
        toks = &toks[..toks.len() - 1];
    }
    if toks.iter().any(|t| t.kind == TokenKind::Semicolon) {
        return Err(Unsupported::Unreadable);
    }
    let toks = strip_parens(toks);
    let Some(first) = toks.first() else {
        return Err(Unsupported::Unreadable);
    };
    if is_word(first, "WITH") {
        return Err(construct("WITH … AS (…)"));
    }
    if !is_word(first, "SELECT") {
        return Err(Unsupported::NotASelect);
    }
    let clauses = split_clauses(&toks[1..])?;
    let Some(from) = clauses.from else {
        return Err(Unsupported::NoFrom);
    };
    let mut reader = Reader {
        db,
        catalog,
        state: QueryBuilderState::default(),
        explicit_alias: Vec::new(),
        known_columns: Vec::new(),
        referenced: Vec::new(),
        select_aliases: Vec::new(),
    };
    let select_items = reader.read_select_head(clauses.select)?;
    reader.read_from(from)?;
    if reader.state.tables.is_empty() {
        return Err(Unsupported::NoFrom);
    }
    reader.read_select_list(select_items)?;
    if let Some(where_) = clauses.where_ {
        reader.read_where(where_);
    }
    if let Some(group_by) = clauses.group_by {
        reader.read_group_by(group_by)?;
    }
    if let Some(having) = clauses.having {
        reader.state.having = Some(join(having));
    }
    if let Some(order_by) = clauses.order_by {
        reader.read_order_by(order_by)?;
    }
    if let Some(limit) = clauses.limit {
        reader.read_limit(limit)?;
    }
    if let Some(fetch) = clauses.fetch {
        reader.read_fetch(fetch)?;
    }
    reader.finish_columns();
    Ok(ParsedView {
        state: reader.state,
        comments_dropped: lexed.had_comment,
    })
}

const AGGREGATES: [(&str, Aggregate); 5] = [
    ("COUNT", Aggregate::Count),
    ("SUM", Aggregate::Sum),
    ("AVG", Aggregate::Avg),
    ("MIN", Aggregate::Min),
    ("MAX", Aggregate::Max),
];

/// Words that end a table source instead of aliasing it.
const SOURCE_STOP_WORDS: &[&str] = &[
    "ON",
    "USING",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "NATURAL",
    "STRAIGHT_JOIN",
    "WITH",
    "USE",
    "FORCE",
    "IGNORE",
    "TABLESAMPLE",
    "PIVOT",
    "UNPIVOT",
    "FOR",
    "APPLY",
    "PARTITION",
];

fn is_number(t: &Tok<'_>) -> bool {
    matches!(
        t.kind,
        TokenKind::Number(NumberShape::Integer)
            | TokenKind::Number(NumberShape::Decimal)
            | TokenKind::Number(NumberShape::Scientific)
    )
}

fn integer_value(t: &Tok<'_>) -> Option<u64> {
    matches!(t.kind, TokenKind::Number(NumberShape::Integer))
        .then(|| t.text.parse().ok())
        .flatten()
}

/// The value of a plain or national string literal, if it has no escapes
/// beyond doubled quotes.
fn string_value(db: DatabaseType, t: &Tok<'_>) -> Option<String> {
    let body = match t.kind {
        TokenKind::StringLit(StringShape::Plain) => t.text,
        TokenKind::StringLit(StringShape::National) => t.text.get(1..)?,
        _ => return None,
    };
    let inner = body.strip_prefix('\'')?.strip_suffix('\'')?;
    if db.family() == Dialect::MySql && inner.contains('\\') {
        return None;
    }
    Some(inner.replace("''", "'"))
}

impl Reader<'_> {
    fn read_select_head<'t, 'a>(
        &mut self,
        toks: &'t [Tok<'a>],
    ) -> Result<&'t [Tok<'a>], Unsupported> {
        let mut i = 0;
        if word_at(toks, i, "ALL") {
            i += 1;
        } else if word_at(toks, i, "DISTINCT") || word_at(toks, i, "DISTINCTROW") {
            self.state.distinct = true;
            i += 1;
            if word_at(toks, i, "ON") {
                return Err(construct("DISTINCT ON (…)"));
            }
        }
        for modifier in [
            "HIGH_PRIORITY",
            "STRAIGHT_JOIN",
            "SQL_SMALL_RESULT",
            "SQL_BIG_RESULT",
            "SQL_BUFFER_RESULT",
            "SQL_NO_CACHE",
            "SQL_CACHE",
            "SQL_CALC_FOUND_ROWS",
        ] {
            if word_at(toks, i, modifier) {
                return Err(construct(modifier));
            }
        }
        if word_at(toks, i, "TOP") {
            i += 1;
            let n = match (toks.get(i), toks.get(i + 1), toks.get(i + 2)) {
                (Some(open), Some(num), Some(close))
                    if open.kind == TokenKind::LParen && close.kind == TokenKind::RParen =>
                {
                    i += 3;
                    integer_value(num)
                }
                (Some(num), _, _) => {
                    i += 1;
                    integer_value(num)
                }
                _ => None,
            };
            let Some(n) = n else {
                return Err(construct("TOP (expression)"));
            };
            if word_at(toks, i, "PERCENT") {
                return Err(construct("TOP … PERCENT"));
            }
            if word_at(toks, i, "WITH") && word_at(toks, i + 1, "TIES") {
                return Err(construct("TOP … WITH TIES"));
            }
            self.state.limit = Some(n);
        }
        let rest = &toks[i..];
        if rest.is_empty() {
            return Err(Unsupported::Unreadable);
        }
        Ok(rest)
    }

    // ── FROM ────────────────────────────────────────────────────────────

    fn read_from(&mut self, toks: &[Tok<'_>]) -> Result<(), Unsupported> {
        let mut i;
        if toks[0].kind == TokenKind::LParen {
            let close = matching_paren(toks, 0).ok_or(Unsupported::Unreadable)?;
            let inner = &toks[1..close];
            if inner
                .first()
                .is_some_and(|t| is_word(t, "SELECT") || is_word(t, "WITH") || is_word(t, "VALUES"))
            {
                return Err(construct("FROM (SELECT …)"));
            }
            if !self.state.tables.is_empty() || inner.is_empty() {
                return Err(construct("a JOIN (b JOIN c)"));
            }
            // A parenthesized join chain at the start of FROM (how MySQL and
            // PostgreSQL store joins) is the same chain without parentheses.
            self.read_from(inner)?;
            i = close + 1;
            if toks.get(i).is_some_and(|t| {
                is_word(t, "AS")
                    || (is_name(t)
                        && !self.join_keyword_at(toks, i)
                        && !SOURCE_STOP_WORDS.iter().any(|w| is_word(t, w)))
            }) {
                return Err(construct("(… JOIN …) AS alias"));
            }
        } else {
            i = self.read_table_source(toks, 0)?;
        }
        while i < toks.len() {
            let t = &toks[i];
            if t.kind == TokenKind::Comma {
                return Err(construct("FROM a, b"));
            }
            let (kind, after) = self.read_join_keyword(toks, i)?;
            i = after;
            let Some(source) = toks.get(i) else {
                return Err(Unsupported::Unreadable);
            };
            if source.kind == TokenKind::LParen {
                let derived = toks
                    .get(i + 1)
                    .is_some_and(|t| is_word(t, "SELECT") || is_word(t, "WITH"));
                return Err(construct(if derived {
                    "JOIN (SELECT …)"
                } else {
                    "a JOIN (b JOIN c)"
                }));
            }
            if is_word(source, "LATERAL") {
                return Err(construct("LATERAL"));
            }
            let joined_before = self.state.tables.len();
            i = self.read_table_source(toks, i)?;
            let joined = joined_before;
            if word_at(toks, i, "USING") {
                return Err(construct("JOIN … USING (…)"));
            }
            if !word_at(toks, i, "ON") {
                if i < toks.len() && self.join_keyword_at(toks, i) {
                    return Err(construct("JOIN … JOIN … ON … ON …"));
                }
                return Err(construct("CROSS JOIN"));
            }
            i += 1;
            let on_start = i;
            let mut depth = 0i32;
            while i < toks.len() {
                match toks[i].kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => depth -= 1,
                    TokenKind::Comma if depth == 0 => break,
                    _ if depth == 0 && self.join_keyword_at(toks, i) => break,
                    _ => {}
                }
                i += 1;
            }
            let on = &toks[on_start..i];
            if on.is_empty() {
                return Err(Unsupported::Unreadable);
            }
            let join = self.make_join(kind, joined, on);
            self.state.joins.push(join);
        }
        Ok(())
    }

    /// Whether a join keyword starts at `i` (`LEFT(` is a function call).
    fn join_keyword_at(&self, toks: &[Tok<'_>], i: usize) -> bool {
        let Some(t) = toks.get(i) else {
            return false;
        };
        let call = toks.get(i + 1).is_some_and(|n| n.kind == TokenKind::LParen);
        [
            "JOIN",
            "INNER",
            "CROSS",
            "NATURAL",
            "STRAIGHT_JOIN",
            "OUTER",
        ]
        .iter()
        .any(|w| is_word(t, w))
            || (["LEFT", "RIGHT", "FULL"].iter().any(|w| is_word(t, w)) && !call)
    }

    fn read_join_keyword(
        &self,
        toks: &[Tok<'_>],
        i: usize,
    ) -> Result<(JoinKind, usize), Unsupported> {
        let t = &toks[i];
        let outer_join = |at: usize| -> Option<usize> {
            if word_at(toks, at, "OUTER") && word_at(toks, at + 1, "JOIN") {
                Some(at + 2)
            } else if word_at(toks, at, "JOIN") {
                Some(at + 1)
            } else {
                None
            }
        };
        if is_word(t, "JOIN") {
            return Ok((JoinKind::Inner, i + 1));
        }
        if is_word(t, "INNER") && word_at(toks, i + 1, "JOIN") {
            return Ok((JoinKind::Inner, i + 2));
        }
        for (word, kind) in [
            ("LEFT", JoinKind::Left),
            ("RIGHT", JoinKind::Right),
            ("FULL", JoinKind::Full),
        ] {
            if is_word(t, word)
                && let Some(next) = outer_join(i + 1)
            {
                return Ok((kind, next));
            }
        }
        if is_word(t, "CROSS") {
            return Err(construct(if word_at(toks, i + 1, "APPLY") {
                "CROSS APPLY"
            } else {
                "CROSS JOIN"
            }));
        }
        if is_word(t, "OUTER") && word_at(toks, i + 1, "APPLY") {
            return Err(construct("OUTER APPLY"));
        }
        if is_word(t, "NATURAL") {
            return Err(construct("NATURAL JOIN"));
        }
        if is_word(t, "STRAIGHT_JOIN") {
            return Err(construct("STRAIGHT_JOIN"));
        }
        if is_word(t, "PIVOT") || is_word(t, "UNPIVOT") {
            return Err(construct(&t.text.to_ascii_uppercase()));
        }
        // A join hint (`INNER HASH JOIN`) or anything else unexpected.
        if ["INNER", "LEFT", "RIGHT", "FULL"]
            .iter()
            .any(|w| is_word(t, w))
        {
            return Err(construct("join hint"));
        }
        Err(Unsupported::Unreadable)
    }

    /// Read `name[.name…] [AS] [alias]` at `i`, add the table, return the
    /// index just past it.
    fn read_table_source(&mut self, toks: &[Tok<'_>], mut i: usize) -> Result<usize, Unsupported> {
        if word_at(toks, i, "ONLY") {
            return Err(construct("ONLY"));
        }
        if word_at(toks, i, "LATERAL") {
            return Err(construct("LATERAL"));
        }
        let mut parts = Vec::new();
        while let Some(t) = toks.get(i)
            && is_name(t)
        {
            parts.push(ident_value(self.db, t));
            i += 1;
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Dot) {
                i += 1;
            } else {
                break;
            }
        }
        if parts.is_empty() {
            return Err(Unsupported::Unreadable);
        }
        if toks.get(i).is_some_and(|t| t.kind == TokenKind::LParen) {
            return Err(construct(if self.db.family() == Dialect::SqlServer {
                "table-valued function or table hint"
            } else {
                "table function"
            }));
        }
        if parts.len() > 2 {
            return Err(construct("database.schema.table"));
        }
        let name = parts.pop().unwrap_or_default();
        let schema = parts.pop().unwrap_or_default();
        let mut alias = None;
        if word_at(toks, i, "AS") {
            let Some(t) = toks.get(i + 1).filter(|t| is_name(t)) else {
                return Err(Unsupported::Unreadable);
            };
            alias = Some(ident_value(self.db, t));
            i += 2;
        } else if let Some(t) = toks.get(i)
            && is_name(t)
            && (super::lex::is_quoted(t) || !SOURCE_STOP_WORDS.iter().any(|w| is_word(t, w)))
        {
            alias = Some(ident_value(self.db, t));
            i += 1;
        }
        if let Some(t) = toks.get(i) {
            if is_word(t, "WITH") || t.kind == TokenKind::LParen {
                return Err(construct("WITH (table hint)"));
            }
            for (word, label) in [
                ("USE", "USE INDEX"),
                ("FORCE", "FORCE INDEX"),
                ("IGNORE", "IGNORE INDEX"),
                ("TABLESAMPLE", "TABLESAMPLE"),
                ("FOR", "FOR SYSTEM_TIME"),
                ("PARTITION", "PARTITION (…)"),
                ("INDEXED", "INDEXED BY"),
                ("NOT", "NOT INDEXED"),
            ] {
                if is_word(t, word) {
                    return Err(construct(label));
                }
            }
        }
        let explicit = alias.is_some();
        let alias = alias.unwrap_or_else(|| name.clone());
        if self
            .state
            .tables
            .iter()
            .any(|t| names_eq(self.db, &t.alias, &alias))
        {
            return Err(Unsupported::DuplicateAlias(alias));
        }
        let known = self.catalog_columns(&schema, &name);
        let n = self.state.tables.len();
        self.state.tables.push(TableRef {
            schema,
            name,
            alias,
            columns: Vec::new(),
            position: ((n % 4) as f32 * 260.0, (n / 4) as f32 * 280.0),
        });
        self.explicit_alias.push(explicit);
        self.known_columns.push(known);
        self.referenced.push(Vec::new());
        Ok(i)
    }

    fn catalog_columns(&self, schema: &str, name: &str) -> Option<Vec<String>> {
        let db = self.db;
        let candidates: Vec<_> = self
            .catalog
            .objects
            .iter()
            .filter(|o| matches!(o.kind, ObjectKind::Table | ObjectKind::View))
            .filter(|o| names_eq(db, &o.name, name))
            .filter(|o| {
                schema.is_empty() || names_eq(db, o.schema.as_deref().unwrap_or(""), schema)
            })
            .collect();
        let pick = match candidates.as_slice() {
            [] => None,
            [one] => Some(*one),
            many => db.default_schema().and_then(|default| {
                many.iter()
                    .find(|o| names_eq(db, o.schema.as_deref().unwrap_or(""), default))
                    .copied()
            }),
        }?;
        (!pick.columns.is_empty()).then(|| pick.columns.clone())
    }

    fn make_join(&mut self, kind: JoinKind, joined: usize, on: &[Tok<'_>]) -> Join {
        let cond = strip_parens(on);
        // One column equality between the new table and an earlier one is
        // the builder's native join.
        if let Some(eq) = cond
            .iter()
            .position(|t| t.kind == TokenKind::Operator && t.text == "=")
            && let Some((left_t, left_c)) = self.column_ref(&cond[..eq], false)
            && let Some((right_t, right_c)) = self.column_ref(&cond[eq + 1..], false)
            && left_t != right_t
            && (left_t == joined || right_t == joined)
            && left_t <= joined
            && right_t <= joined
        {
            return Join {
                from: left_t,
                from_column: left_c,
                to: right_t,
                to_column: right_c,
                kind,
                from_fk: false,
                inferred: None,
                on_sql: None,
            };
        }
        // Anything else is kept as written; the line on the canvas goes to
        // the first earlier table the condition mentions.
        let other = self
            .referenced_tables(cond)
            .into_iter()
            .find(|t| *t < joined)
            .unwrap_or(0);
        Join {
            from: other,
            from_column: String::new(),
            to: joined,
            to_column: String::new(),
            kind,
            from_fk: false,
            inferred: None,
            on_sql: Some(join(cond)),
        }
    }

    /// Tables referenced by qualified names (`alias.col`) anywhere in `toks`.
    fn referenced_tables(&self, toks: &[Tok<'_>]) -> Vec<usize> {
        let mut out = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            if is_name(t)
                && toks.get(i + 1).is_some_and(|d| d.kind == TokenKind::Dot)
                && (i == 0 || toks[i - 1].kind != TokenKind::Dot)
                && let Some(idx) = self.table_for_alias(&ident_value(self.db, t))
                && !out.contains(&idx)
            {
                out.push(idx);
            }
        }
        out
    }

    fn table_for_alias(&self, alias: &str) -> Option<usize> {
        self.state
            .tables
            .iter()
            .position(|t| names_eq(self.db, &t.alias, alias))
    }

    /// Resolve `toks` as exactly one column reference (`col`, `alias.col`,
    /// `schema.table.col`) to `(table index, column name)`. A bare name only
    /// resolves when the catalog shows exactly one table with that column
    /// and no select-list alias shares the name (`allow_alias_clash` is for
    /// clauses that can't see aliases).
    fn column_ref(&mut self, toks: &[Tok<'_>], allow_alias_clash: bool) -> Option<(usize, String)> {
        let toks = strip_parens(toks);
        if toks.is_empty() || toks.len().is_multiple_of(2) {
            return None;
        }
        let mut parts = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            if i.is_multiple_of(2) {
                if !is_name(t) {
                    return None;
                }
                parts.push(ident_value(self.db, t));
            } else if t.kind != TokenKind::Dot {
                return None;
            }
        }
        let column = parts.pop()?;
        let db = self.db;
        let table = match parts.as_slice() {
            [] => {
                if !allow_alias_clash
                    && self.select_aliases.iter().any(|a| names_eq(db, a, &column))
                {
                    return None;
                }
                // Every table must be known, or a match could be a guess.
                if self.known_columns.iter().any(Option::is_none) {
                    return None;
                }
                let owners: Vec<usize> = self
                    .known_columns
                    .iter()
                    .enumerate()
                    .filter(|(_, cols)| {
                        cols.as_ref()
                            .is_some_and(|cols| cols.iter().any(|c| names_eq(db, c, &column)))
                    })
                    .map(|(i, _)| i)
                    .collect();
                match owners.as_slice() {
                    [one] => *one,
                    _ => return None,
                }
            }
            [alias] => self.table_for_alias(alias)?,
            [schema, name] => self.state.tables.iter().enumerate().position(|(i, t)| {
                !self.explicit_alias[i]
                    && names_eq(db, &t.name, name)
                    && names_eq(db, &t.schema, schema)
            })?,
            _ => return None,
        };
        // Use the catalog's spelling when it has the column, so the card's
        // checkbox lines up with the selection.
        let column = self.known_columns[table]
            .as_ref()
            .and_then(|cols| cols.iter().find(|c| names_eq(db, c, &column)).cloned())
            .unwrap_or(column);
        if !self.referenced[table].iter().any(|c| c == &column) {
            self.referenced[table].push(column.clone());
        }
        Some((table, column))
    }

    // ── SELECT list ─────────────────────────────────────────────────────

    fn read_select_list(&mut self, toks: &[Tok<'_>]) -> Result<(), Unsupported> {
        let items: Vec<_> = split_commas(toks)
            .into_iter()
            .map(|item| self.split_alias(item))
            .collect::<Result<_, _>>()?;
        self.select_aliases = items.iter().filter_map(|(_, a)| a.clone()).collect();
        for (expr, alias) in items {
            let column = self.select_item(expr, alias)?;
            self.state.columns.push(column);
        }
        Ok(())
    }

    /// Split a select item into its expression and alias.
    fn split_alias<'t, 'a>(
        &self,
        item: &'t [Tok<'a>],
    ) -> Result<(&'t [Tok<'a>], Option<String>), Unsupported> {
        let n = item.len();
        if n == 0 {
            return Err(Unsupported::Unreadable);
        }
        let alias_value = |t: &Tok<'_>| -> Option<String> {
            if is_name(t) {
                Some(ident_value(self.db, t))
            } else {
                string_value(self.db, t)
            }
        };
        if n >= 3
            && is_word(&item[n - 2], "AS")
            && let Some(alias) = alias_value(&item[n - 1])
        {
            return Ok((&item[..n - 2], Some(alias)));
        }
        // T-SQL `Alias = expression`.
        if self.db.family() == Dialect::SqlServer
            && n >= 3
            && matches!(item[0].kind, TokenKind::Ident(_))
            && item[1].kind == TokenKind::Operator
            && item[1].text == "="
        {
            return Ok((&item[2..], Some(ident_value(self.db, &item[0]))));
        }
        // `expression alias` with no AS: only a real identifier after
        // something that can end an expression.
        if n >= 2 && matches!(item[n - 1].kind, TokenKind::Ident(_)) {
            let prev = &item[n - 2];
            let ends_expr = matches!(
                prev.kind,
                TokenKind::RParen
                    | TokenKind::Ident(_)
                    | TokenKind::Number(_)
                    | TokenKind::StringLit(_)
            ) || ["END", "NULL", "TRUE", "FALSE"]
                .iter()
                .any(|w| is_word(prev, w));
            let ends_expr = ends_expr && !is_word(prev, "COLLATE");
            if ends_expr {
                return Ok((&item[..n - 1], Some(ident_value(self.db, &item[n - 1]))));
            }
        }
        Ok((item, None))
    }

    fn select_item(
        &mut self,
        expr: &[Tok<'_>],
        alias: Option<String>,
    ) -> Result<SelectedColumn, Unsupported> {
        if expr.is_empty() {
            return Err(Unsupported::Unreadable);
        }
        let expression = |alias: Option<String>| SelectedColumn {
            table: EXPRESSION_TABLE,
            column: String::new(),
            aggregate: Aggregate::None,
            alias,
            expression: Some(join(expr)),
        };
        if let Some((table, column)) = self.column_ref(expr, true) {
            return Ok(SelectedColumn {
                table,
                column,
                aggregate: Aggregate::None,
                alias,
                expression: None,
            });
        }
        // COUNT(*) / SUM(col) / … over one plain column.
        if expr.len() >= 4
            && expr[1].kind == TokenKind::LParen
            && matching_paren(expr, 1) == Some(expr.len() - 1)
            && !super::lex::is_quoted(&expr[0])
            && let Some((_, aggregate)) = AGGREGATES
                .iter()
                .find(|(name, _)| expr[0].text.eq_ignore_ascii_case(name))
        {
            let inner = &expr[2..expr.len() - 1];
            if *aggregate == Aggregate::Count
                && inner.len() == 1
                && inner[0].kind == TokenKind::Operator
                && inner[0].text == "*"
            {
                return Ok(SelectedColumn {
                    table: 0,
                    column: "*".to_string(),
                    aggregate: Aggregate::Count,
                    alias,
                    expression: None,
                });
            }
            if let Some((table, column)) = self.column_ref(inner, true) {
                return Ok(SelectedColumn {
                    table,
                    column,
                    aggregate: *aggregate,
                    alias,
                    expression: None,
                });
            }
        }
        Ok(expression(alias))
    }

    // ── WHERE ───────────────────────────────────────────────────────────

    fn read_where(&mut self, toks: &[Tok<'_>]) {
        let toks = strip_parens(toks);
        if any_top_level(toks, |t| is_word(t, "OR")) {
            self.state.where_raw.push(join(toks));
            return;
        }
        for conjunct in split_and(toks) {
            let conjunct = strip_parens(conjunct);
            match self.structured_condition(conjunct) {
                Some(cond) => self.state.conditions.push(cond),
                None => self.state.where_raw.push(join(conjunct)),
            }
        }
    }

    /// A filter row for `conjunct` when one renders to exactly the same
    /// condition; `None` keeps the condition as written.
    fn structured_condition(&mut self, conjunct: &[Tok<'_>]) -> Option<Condition> {
        // The column reference is the longest `name(.name)*` prefix.
        let mut k = 0;
        while k < conjunct.len() {
            let expect_name = k.is_multiple_of(2);
            let t = &conjunct[k];
            let continues = if expect_name {
                is_name(t) && !is_operator_word(t)
            } else {
                t.kind == TokenKind::Dot
            };
            if continues {
                k += 1;
            } else {
                break;
            }
        }
        if k.is_multiple_of(2) {
            return None;
        }
        let col_toks = &conjunct[..k];
        let rest = &conjunct[k..];
        let (op, a, b) = self.predicate_shape(rest)?;
        let col_sql = join(col_toks);
        let rendered = predicate_sql(self.db, &col_sql, op, &a, &b)?;
        if !sql_equivalent(self.db, &rendered, &join(conjunct)) {
            return None;
        }
        let (table, column) = self.column_ref(col_toks, true)?;
        Some(Condition {
            table,
            column,
            op,
            a,
            b,
        })
    }

    fn predicate_shape(&self, rest: &[Tok<'_>]) -> Option<(BuilderOp, String, String)> {
        let db = self.db;
        let number = |toks: &[Tok<'_>]| -> Option<(String, usize)> {
            match toks {
                [sign, n, ..]
                    if sign.kind == TokenKind::Operator && sign.text == "-" && is_number(n) =>
                {
                    Some((format!("-{}", n.text), 2))
                }
                [n, ..] if is_number(n) => Some((n.text.to_string(), 1)),
                _ => None,
            }
        };
        let words = |n: usize, list: &[&str]| -> bool {
            rest.len() >= n && list.iter().enumerate().all(|(i, w)| is_word(&rest[i], w))
        };
        if words(2, &["IS", "NULL"]) && rest.len() == 2 {
            return Some((BuilderOp::IsNull, String::new(), String::new()));
        }
        if words(3, &["IS", "NOT", "NULL"]) && rest.len() == 3 {
            return Some((BuilderOp::IsNotNull, String::new(), String::new()));
        }
        if words(1, &["BETWEEN"]) {
            let (a, used_a) = number(&rest[1..])?;
            if !is_word(rest.get(1 + used_a)?, "AND") {
                return None;
            }
            let (b, used_b) = number(&rest[2 + used_a..])?;
            return (rest.len() == 2 + used_a + used_b).then_some((BuilderOp::Between, a, b));
        }
        let (negated, after) = if words(1, &["NOT"]) {
            (true, 1)
        } else {
            (false, 0)
        };
        if rest.get(after).is_some_and(|t| is_word(t, "LIKE")) && rest.len() == after + 2 {
            let pattern = string_value(db, &rest[after + 1])?;
            let starts = pattern.starts_with('%');
            let ends = pattern.len() >= 2 && pattern.ends_with('%');
            let inner = &pattern[usize::from(starts)..pattern.len() - usize::from(ends)];
            if inner.contains('%') {
                return None;
            }
            let op = match (negated, starts, ends) {
                (false, true, true) => BuilderOp::Contains,
                (true, true, true) => BuilderOp::NotContains,
                (false, false, true) => BuilderOp::BeginsWith,
                (false, true, false) => BuilderOp::EndsWith,
                _ => return None,
            };
            return Some((op, inner.to_string(), String::new()));
        }
        if rest.get(after).is_some_and(|t| is_word(t, "IN"))
            && rest
                .get(after + 1)
                .is_some_and(|t| t.kind == TokenKind::LParen)
            && matching_paren(rest, after + 1) == Some(rest.len() - 1)
        {
            let mut values = Vec::new();
            for item in split_commas(&rest[after + 2..rest.len() - 1]) {
                match item {
                    [t] if string_value(db, t).is_some() => values.push(string_value(db, t)?),
                    _ => values.push(number(item).filter(|(_, used)| *used == item.len())?.0),
                }
            }
            let op = if negated {
                BuilderOp::NotIn
            } else {
                BuilderOp::In
            };
            return Some((op, values.join(", "), String::new()));
        }
        if negated {
            return None;
        }
        let [op_tok, value @ ..] = rest else {
            return None;
        };
        if op_tok.kind != TokenKind::Operator {
            return None;
        }
        if let [lit] = value
            && let Some(text) = string_value(db, lit)
        {
            let op = match op_tok.text {
                "=" => BuilderOp::Is,
                "<>" | "!=" => BuilderOp::IsNot,
                _ => return None,
            };
            return Some((op, text, String::new()));
        }
        let (n, used) = number(value)?;
        if used != value.len() {
            return None;
        }
        let op = match op_tok.text {
            "=" => BuilderOp::Eq,
            "<>" | "!=" => BuilderOp::Ne,
            ">" => BuilderOp::Gt,
            ">=" => BuilderOp::Ge,
            "<" => BuilderOp::Lt,
            "<=" => BuilderOp::Le,
            _ => return None,
        };
        Some((op, n, String::new()))
    }

    // ── GROUP BY / ORDER BY / LIMIT ─────────────────────────────────────

    fn read_group_by(&mut self, toks: &[Tok<'_>]) -> Result<(), Unsupported> {
        if word_at(toks, 0, "ALL") {
            return Err(construct("GROUP BY ALL"));
        }
        let n = toks.len();
        if n >= 2 && word_at(toks, n - 2, "WITH") {
            return Err(construct(&format!(
                "WITH {}",
                toks[n - 1].text.to_ascii_uppercase()
            )));
        }
        for item in split_commas(toks) {
            if let Some(first) = item.first()
                && ["ROLLUP", "CUBE", "GROUPING"]
                    .iter()
                    .any(|w| is_word(first, w))
            {
                return Err(construct(&first.text.to_ascii_uppercase()));
            }
            if item.is_empty() {
                return Err(Unsupported::Unreadable);
            }
            match self.column_ref(item, false) {
                Some(key) => {
                    if !self.state.group_by.contains(&key) {
                        self.state.group_by.push(key);
                    }
                }
                None => self.state.group_by_raw.push(join(item)),
            }
        }
        Ok(())
    }

    fn read_order_by(&mut self, toks: &[Tok<'_>]) -> Result<(), Unsupported> {
        for item in split_commas(toks) {
            if any_top_level(item, |t| is_word(t, "NULLS")) {
                return Err(construct("NULLS FIRST / NULLS LAST"));
            }
            let (expr, dir) = match item.last() {
                Some(t) if is_word(t, "DESC") => (&item[..item.len() - 1], SortDir::Desc),
                Some(t) if is_word(t, "ASC") => (&item[..item.len() - 1], SortDir::Asc),
                _ => (item, SortDir::Asc),
            };
            if expr.is_empty() {
                return Err(Unsupported::Unreadable);
            }
            let structured = self.column_ref(expr, false).filter(|(table, column)| {
                // The builder sorts by a selected column's alias; that is
                // only the same thing when that column isn't aggregated.
                !self.state.columns.iter().any(|c| {
                    c.expression.is_none()
                        && c.table == *table
                        && &c.column == column
                        && c.aggregate != Aggregate::None
                })
            });
            self.state.order_by.push(match structured {
                Some((table, column)) => OrderBy {
                    table,
                    column,
                    dir,
                    expression: None,
                },
                None => OrderBy {
                    table: EXPRESSION_TABLE,
                    column: String::new(),
                    dir,
                    expression: Some(join(expr)),
                },
            });
        }
        Ok(())
    }

    fn read_limit(&mut self, toks: &[Tok<'_>]) -> Result<(), Unsupported> {
        if self.state.limit.is_some() {
            return Err(Unsupported::Unreadable);
        }
        match toks {
            [n] => match integer_value(n) {
                Some(n) => self.state.limit = Some(n),
                None if is_word(n, "ALL") => {}
                None => return Err(construct("LIMIT (expression)")),
            },
            _ => return Err(construct("OFFSET")),
        }
        Ok(())
    }

    fn read_fetch(&mut self, toks: &[Tok<'_>]) -> Result<(), Unsupported> {
        // FETCH FIRST|NEXT n ROW|ROWS ONLY
        if self.state.limit.is_none()
            && toks.len() == 4
            && (is_word(&toks[0], "FIRST") || is_word(&toks[0], "NEXT"))
            && (is_word(&toks[2], "ROW") || is_word(&toks[2], "ROWS"))
            && is_word(&toks[3], "ONLY")
            && let Some(n) = integer_value(&toks[1])
        {
            self.state.limit = Some(n);
            return Ok(());
        }
        Err(construct("FETCH …"))
    }

    /// Give every table card its column list: the catalog's when known,
    /// otherwise the columns the definition itself references.
    fn finish_columns(&mut self) {
        for (i, table) in self.state.tables.iter_mut().enumerate() {
            table.columns = match &self.known_columns[i] {
                Some(cols) => cols.clone(),
                None => self.referenced[i].clone(),
            };
        }
    }
}

/// Words that can't start or continue a column reference in a condition.
fn is_operator_word(t: &Tok<'_>) -> bool {
    [
        "NOT", "IS", "IN", "LIKE", "BETWEEN", "AND", "OR", "EXISTS", "NULL", "CASE",
    ]
    .iter()
    .any(|w| is_word(t, w))
}

/// Split a condition at depth-0 ANDs, leaving `BETWEEN x AND y` whole.
fn split_and<'t, 'a>(toks: &'t [Tok<'a>]) -> Vec<&'t [Tok<'a>]> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let mut between = false;
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ if depth == 0 && is_word(t, "BETWEEN") => between = true,
            _ if depth == 0 && is_word(t, "AND") => {
                if between {
                    between = false;
                } else {
                    out.push(&toks[start..i]);
                    start = i + 1;
                }
            }
            _ => {}
        }
    }
    out.push(&toks[start..]);
    out.into_iter().filter(|c| !c.is_empty()).collect()
}
