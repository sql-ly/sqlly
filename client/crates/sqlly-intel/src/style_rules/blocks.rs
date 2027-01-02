//! Splits a script into its queries: the select list, the tables read, the
//! clauses, and the names given to subqueries. Only what the rules ask
//! about is kept; anything unusual is left out rather than guessed at.

use std::collections::HashSet;

use sqlly_lang::sqlformat::SqlDialect;
use sqlly_lang::sqllex::{IdentQuote, TokenKind};

use super::script::{NONE, Script, Tag};

/// Words that end a query when they stand where a clause could.
const END_WORDS: &[&str] = &[
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "MINUS",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "CREATE",
    "ALTER",
    "DROP",
    "EXEC",
    "EXECUTE",
    "DECLARE",
    "IF",
    "ELSE",
    "ELSIF",
    "BEGIN",
    "END",
    "RETURN",
    "RETURNING",
    "PRINT",
    "WHILE",
    "LOOP",
    "TRUNCATE",
    "USE",
    "RAISERROR",
    "THROW",
    "COMMIT",
    "ROLLBACK",
    "WAITFOR",
    "GRANT",
    "REVOKE",
    "SET",
    "WHEN",
    "THEN",
    "GO",
];

const SET_WORDS: &[&str] = &["UNION", "EXCEPT", "INTERSECT", "MINUS"];

/// Words after a table that are not its alias.
const NOT_ALIAS: &[&str] = &[
    "ON",
    "USING",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "OUTER",
    "NATURAL",
    "STRAIGHT_JOIN",
    "SEMI",
    "ANTI",
    "ASOF",
    "DIRECTED",
    "ANY",
    "ALL",
    "GLOBAL",
    "LOCAL",
    "ARRAY",
    "LATERAL",
    "APPLY",
    "WITH",
    "FOR",
    "PIVOT",
    "UNPIVOT",
    "TABLESAMPLE",
    "SAMPLE",
    "FINAL",
    "PARTITION",
    "FORCE",
    "IGNORE",
    "USE",
    "INDEXED",
    "NOT",
    "MATCH_RECOGNIZE",
    "MATCH_CONDITION",
    "WHERE",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "WINDOW",
    "QUALIFY",
    "PREWHERE",
    "CONNECT",
    "START",
    "OPTION",
    "SET",
    "AT",
    "BEFORE",
    "CHANGES",
    "VERSION",
    "TIMESTAMP",
    "SETTINGS",
    "FORMAT",
    "VALUES",
    "REMOTE",
    "HASH",
    "MERGE",
    "LOOP",
];

/// Words before JOIN that already say which join it is.
pub(super) const JOIN_KINDS: &[&str] = &[
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "OUTER",
    "NATURAL",
    "SEMI",
    "ANTI",
    "ASOF",
    // Snowflake: `LEFT DIRECTED JOIN`.
    "DIRECTED",
    "ANY",
    "ALL",
    "GLOBAL",
    "LOCAL",
    "ARRAY",
    "LOOP",
    "HASH",
    "MERGE",
    "REMOTE",
    "PASTE",
    "POSITIONAL",
    "BROADCAST",
    "REDUCE",
    "REPLICATE",
    "REDISTRIBUTE",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClauseKind {
    From,
    Where,
    Group,
    Having,
    Order,
    /// LIMIT, OFFSET or FETCH.
    Limit,
    Other,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Clause {
    pub kind: ClauseKind,
    /// The first token after the clause's words, and the one after its last.
    pub start: usize,
    pub end: usize,
}

/// Where a query stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// A statement of its own.
    Statement,
    /// The rows go into a table, whose columns already have names.
    Insert,
    Cte,
    /// A subquery in FROM.
    Derived,
    Exists,
    /// Any other subquery.
    Nested,
}

#[derive(Debug, Clone)]
pub(super) struct Item {
    pub start: usize,
    pub end: usize,
    /// The `*` of a wildcard item.
    pub star: Option<usize>,
    pub alias: Option<Alias>,
    /// The result column has a name: an alias, or the name of the column
    /// read. Also set when the item may have one that is not understood.
    pub named: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Alias {
    pub at: usize,
    pub explicit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceKind {
    Table,
    /// A table named by a template tag.
    Template,
    Query,
    Function,
    /// A joined group in parentheses, or something not understood.
    Other,
}

#[derive(Debug, Clone)]
pub(super) struct Source {
    pub kind: SourceKind,
    pub start: usize,
    pub end: usize,
    /// The parts of a table's name, unquoted.
    pub name: Vec<String>,
    pub alias: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Join {
    pub at: usize,
    pub has_kind: bool,
    pub needs_condition: bool,
    pub has_condition: bool,
}

#[derive(Debug)]
pub(super) struct Block {
    pub select: usize,
    pub end: usize,
    pub role: Role,
    /// Joined to another query by UNION and the like, on either side.
    pub before_set: bool,
    pub after_set: bool,
    pub items: Vec<Item>,
    pub sources: Vec<Source>,
    /// Commas between tables.
    pub commas: Vec<usize>,
    pub joins: Vec<Join>,
    /// The token ranges of ON conditions.
    pub conditions: Vec<(usize, usize)>,
    /// USING or NATURAL: one name stands for a column of both tables.
    pub merges_columns: bool,
    pub clauses: Vec<Clause>,
    /// `TOP n` in the select list.
    pub top: Option<usize>,
    /// Template branches inside: the clauses may not all apply at once.
    pub branches: bool,
    /// Template text whose content is unknown stands inside.
    pub opaque: bool,
}

#[derive(Debug)]
pub(super) struct Cte {
    pub at: usize,
    pub name: String,
    /// The tokens the name is known in.
    pub scope: (usize, usize),
}

#[derive(Debug, Default)]
pub(super) struct Outline {
    pub blocks: Vec<Block>,
    pub ctes: Vec<Cte>,
}

impl Block {
    pub fn clause(&self, kind: ClauseKind) -> Option<Clause> {
        self.clauses.iter().copied().find(|c| c.kind == kind)
    }

    /// The token ranges that hold conditions.
    pub fn tests(&self) -> Vec<(usize, usize)> {
        let mut out = self.conditions.clone();
        out.extend(
            self.clauses
                .iter()
                .filter(|c| matches!(c.kind, ClauseKind::Where | ClauseKind::Having))
                .map(|c| (c.start, c.end)),
        );
        out
    }
}

pub(super) fn outline(s: &Script<'_>) -> Outline {
    let mut out = Outline::default();
    // Set by INSERT, spent by the query that feeds it.
    let mut insert = false;
    let mut from_queries: HashSet<usize> = HashSet::new();
    let mut i = 0;
    while i < s.len() {
        if s.kind(i) == Some(TokenKind::Semicolon) {
            insert = false;
        } else if s.is_any(i, &["INSERT", "REPLACE"]) && s.is_any(i + 1, &["INTO", "OVERWRITE"]) {
            insert = true;
        } else if s.is(i, "WITH") {
            ctes(s, i, &mut out.ctes);
        } else if s.is(i, "SELECT")
            && !s.is_text(i + 1, "=")
            && !s.after_any(i, &["GRANT", "REVOKE", "DENY"])
        {
            let opened = i > 0 && s.kind(i - 1) == Some(TokenKind::LParen);
            let after_set = s.after_any(i, SET_WORDS)
                || (s.after_any(i, &["ALL", "DISTINCT"]) && s.after_any(i - 1, SET_WORDS));
            let role = if opened && i > 1 && s.is(i - 2, "EXISTS") {
                Role::Exists
            } else if opened && i > 1 && s.is_any(i - 2, &["AS", "MATERIALIZED"]) {
                Role::Cte
            } else if opened && from_queries.contains(&(i - 1)) {
                Role::Derived
            } else if opened && i > 1 && s.kind(i - 2) != Some(TokenKind::Semicolon) {
                if insert { Role::Insert } else { Role::Nested }
            } else if insert {
                insert = false;
                Role::Insert
            } else {
                Role::Statement
            };
            let block = block(s, i, role, after_set, &mut from_queries);
            out.blocks.push(block);
        }
        i += 1;
    }
    out
}

/// `WITH [RECURSIVE] name [(columns)] AS [[NOT] MATERIALIZED] ( … ), …`
fn ctes(s: &Script<'_>, with: usize, out: &mut Vec<Cte>) {
    let mut i = with + 1;
    if s.is(i, "RECURSIVE") {
        i += 1;
    }
    let first = out.len();
    loop {
        let at = i;
        if !(s.is_name(at) || s.kind(at) == Some(TokenKind::Keyword)) {
            break;
        }
        i += 1;
        if s.kind(i) == Some(TokenKind::LParen) {
            i = s.next(i);
        }
        if !s.is(i, "AS") {
            break;
        }
        i += 1;
        if s.is(i, "NOT") {
            i += 1;
        }
        if s.is(i, "MATERIALIZED") {
            i += 1;
        }
        if s.kind(i) != Some(TokenKind::LParen) || s.toks[i].partner == NONE {
            break;
        }
        i = s.next(i);
        out.push(Cte {
            at,
            name: s.name(at),
            scope: (with, i),
        });
        if s.kind(i) != Some(TokenKind::Comma) {
            break;
        }
        i += 1;
    }
    if out.len() == first {
        return;
    }
    // The names last to the end of the statement they open.
    let mut end = i;
    while end < s.len() && !matches!(s.kind(end), Some(TokenKind::Semicolon | TokenKind::RParen)) {
        end = s.next(end);
    }
    for cte in &mut out[first..] {
        cte.scope.1 = end;
    }
}

fn block(
    s: &Script<'_>,
    select: usize,
    role: Role,
    after_set: bool,
    from_queries: &mut HashSet<usize>,
) -> Block {
    let mut clauses: Vec<Clause> = Vec::new();
    let mut list_end = None;
    let mut open: Option<(ClauseKind, usize)> = None;
    let mut cases = 0usize;
    let mut reads = false;
    let mut i = select + 1;
    // Closes the part being read and opens the next one.
    let mut turn = |at: usize, next: Option<(ClauseKind, usize)>, clauses: &mut Vec<Clause>| {
        match open.take() {
            Some((kind, start)) => clauses.push(Clause {
                kind,
                start,
                end: at,
            }),
            None => list_end = list_end.or(Some(at)),
        }
        open = next;
    };
    while i < s.len() {
        match s.kind(i) {
            Some(TokenKind::Semicolon | TokenKind::RParen) => break,
            Some(TokenKind::LParen) => {
                i = s.next(i);
                continue;
            }
            _ => {}
        }
        let named = s.after_any(i, &["AS"]);
        if s.word(i).is_none() || named {
            i += 1;
            continue;
        }
        if s.is(i, "CASE") {
            cases += 1;
            i += 1;
            continue;
        }
        if cases > 0 {
            if s.is(i, "END") {
                cases -= 1;
            }
            i += 1;
            continue;
        }
        let call = s.kind(i + 1) == Some(TokenKind::LParen);
        // `USE INDEX` and `INNER LOOP JOIN` are hints of this query.
        let hint = s.is_any(i + 1, &["JOIN", "INDEX", "KEY"]);
        if s.is_any(i, END_WORDS) && !call && !hint {
            break;
        }
        let by = s.is(i + 1, "BY");
        // A column may be called `limit` or `offset`; a clause has a value.
        let valued = matches!(
            s.kind(i + 1),
            Some(
                TokenKind::Number(_)
                    | TokenKind::ParamMarker(_)
                    | TokenKind::StringLit(_)
                    | TokenKind::LParen
                    | TokenKind::Ident(_)
            )
        );
        // `IS DISTINCT FROM` is a comparison.
        let compares = s.after_any(i, &["DISTINCT"]) && i > select + 2;
        let next = if s.is(i, "FROM") && !reads && !compares {
            reads = true;
            Some((ClauseKind::From, i + 1))
        } else if s.is_any(i, &["WHERE", "PREWHERE"]) {
            Some((ClauseKind::Where, i + 1))
        } else if s.is(i, "GROUP") && by {
            Some((ClauseKind::Group, i + 2))
        } else if s.is(i, "ORDER") && by {
            Some((ClauseKind::Order, i + 2))
        } else if s.is(i, "HAVING") {
            Some((ClauseKind::Having, i + 1))
        } else if (s.is(i, "LIMIT") && valued)
            || (s.is(i, "OFFSET") && valued && !s.after_any(i, &["WITH"]))
            || (s.is(i, "FETCH") && s.is_any(i + 1, &["FIRST", "NEXT"]))
        {
            Some((ClauseKind::Limit, i + 1))
        } else if s.is_any(i, &["QUALIFY", "INTO"])
            || (s.is(i, "WINDOW") && s.is(i + 2, "AS"))
            || (s.is(i, "OPTION") && call)
            || (s.is(i, "CONNECT") && by)
            || (s.is(i, "START") && s.is(i + 1, "WITH"))
            || (s.is(i, "FOR")
                && !s.is_any(
                    i + 1,
                    &[
                        "SYSTEM_TIME",
                        "SYSTEM_VERSION",
                        "VERSION",
                        "TIMESTAMP",
                        "ORDINALITY",
                    ],
                ))
        {
            Some((ClauseKind::Other, i + 1))
        } else {
            None
        };
        if next.is_some() {
            turn(i, next, &mut clauses);
        }
        i += 1;
    }
    turn(i, None, &mut clauses);
    let end = i;
    let list_end = list_end.unwrap_or(end);

    let (start_byte, end_byte) = (
        s.toks[select].start,
        s.toks.get(end).map_or(usize::MAX, |t| t.start),
    );
    let mut out = Block {
        select,
        end,
        role,
        before_set: s.is_any(end, SET_WORDS),
        after_set,
        items: Vec::new(),
        sources: Vec::new(),
        commas: Vec::new(),
        joins: Vec::new(),
        conditions: Vec::new(),
        merges_columns: false,
        clauses,
        top: None,
        branches: s.branches_between(start_byte, end_byte),
        opaque: (select..end).any(|i| s.tag(i) == Some(Tag::Opaque)),
    };
    items(s, select + 1, list_end, &mut out);
    if let Some(from) = out.clause(ClauseKind::From) {
        sources(s, from.start, from.end, &mut out, from_queries);
    }
    out
}

fn items(s: &Script<'_>, start: usize, end: usize, out: &mut Block) {
    let mut i = start;
    loop {
        if s.is(i, "DISTINCT") && s.is(i + 1, "ON") {
            i = s.next(i + 2);
        } else if s.is_any(i, &["DISTINCT", "ALL"]) {
            i += 1;
        } else if s.is(i, "TOP") && i < end {
            out.top = Some(i);
            i = s.next(i + 1);
            if s.is(i, "PERCENT") {
                i += 1;
            }
            if s.is(i, "WITH") && s.is(i + 1, "TIES") {
                i += 2;
            }
        } else {
            break;
        }
    }
    let mut from = i;
    let mut brackets = 0usize;
    while i <= end {
        let last = i == end;
        if last || (brackets == 0 && s.kind(i) == Some(TokenKind::Comma)) {
            if from < i {
                out.items.push(item(s, from, i));
            }
            if last {
                break;
            }
            from = i + 1;
        }
        if s.is_text(i, "[") {
            brackets += 1;
        } else if s.is_text(i, "]") {
            brackets = brackets.saturating_sub(1);
        }
        i = s.next(i).min(end);
    }
}

/// Words that may stand first in an item with a value after them, so
/// `PRIOR name` is not read as a column and its alias.
const NOT_A_COLUMN: &[&str] = &[
    "PRIOR",
    "CONNECT_BY_ROOT",
    "UNIQUE",
    "BINARY",
    "STRUCT",
    "NEXT",
    "ARRAY",
    "DATE",
    "TIME",
    "TIMESTAMP",
    "DATETIME",
    "INTERVAL",
    "NOT",
    "CASE",
    "NULL",
    "ROW",
    "AS",
    "STRAIGHT_JOIN",
    "HIGH_PRIORITY",
    "SQL_NO_CACHE",
    "SQL_CACHE",
    "SQL_CALC_FOUND_ROWS",
    "SQL_SMALL_RESULT",
    "SQL_BIG_RESULT",
    "SQL_BUFFER_RESULT",
    "DISTINCTROW",
    "DISTINCT",
    "ALL",
    "TOP",
];

/// Words that may follow a value without being an alias. The first line holds
/// T-SQL statements of one word, which need no semicolon before them.
const NOT_AN_ALIAS: &[&str] = &[
    "BREAK",
    "CONTINUE",
    "CHECKPOINT",
    "RECONFIGURE",
    "REVERT",
    "SHUTDOWN",
    "ISNULL",
    "NOTNULL",
    "COLLATE",
    "AT",
    "IS",
    "IN",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "AND",
    "OR",
    "NOT",
    "DIV",
    "MOD",
    "OVER",
    "FILTER",
    "WITHIN",
    "EXCEPT",
    "EXCLUDE",
    "REPLACE",
    "RENAME",
    "ILIKE",
    "BULK",
    "INTO",
    "FROM",
    "END",
    "ASC",
    "DESC",
    "NULLS",
    "RESPECT",
    "IGNORE",
    "KEEP",
];

fn item(s: &Script<'_>, start: usize, end: usize) -> Item {
    // The dotted name at the start of the item, if there is one.
    let mut chain = start;
    while (s.is_name(chain) || s.kind(chain) == Some(TokenKind::Keyword))
        && s.kind(chain + 1) == Some(TokenKind::Dot)
        && chain + 2 < end
    {
        chain += 2;
    }
    let star = (s.is_text(chain, "*") && chain < end).then_some(chain);
    let mut alias = None;
    if star.is_none() {
        let last = end - 1;
        if last > start && s.is(last - 1, "AS") {
            alias = Some(Alias {
                at: last,
                explicit: true,
            });
        } else if s.sql == SqlDialect::Tsql
            && s.is_text(start + 1, "=")
            && s.is_name(start)
            && end > start + 2
        {
            // `name = expression`; a comparison everywhere else.
            alias = Some(Alias {
                at: start,
                explicit: true,
            });
        } else if last > start
            && s.is_name(last)
            && !s.is_any(last, NOT_AN_ALIAS)
            && !s.may_start_statement(&s.toks[last])
            && s.kind(last - 1) != Some(TokenKind::Dot)
        {
            // Only shapes that cannot be anything else: a column, one call,
            // or a CASE, followed by a name.
            let column = chain == last - 1
                && (s.is_name(chain) || chain > start)
                && !(chain == start && s.is_any(start, NOT_A_COLUMN));
            let call = s.kind(chain + 1) == Some(TokenKind::LParen)
                && (s.is_name(chain) || !s.is_any(chain, NOT_A_COLUMN))
                && s.next(chain + 1) == last;
            let case = s.is(start, "CASE") && s.is(last - 1, "END");
            if column || call || case {
                alias = Some(Alias {
                    at: last,
                    explicit: false,
                });
            }
        }
    }
    let last = end - 1;
    let ends_with_name = matches!(
        s.kind(last),
        Some(TokenKind::Ident(_) | TokenKind::StringLit(_))
    );
    let after_value = last > start
        && (matches!(
            s.kind(last - 1),
            Some(
                TokenKind::Ident(_)
                    | TokenKind::Number(_)
                    | TokenKind::StringLit(_)
                    | TokenKind::ParamMarker(_)
                    | TokenKind::RParen
            )
        ) || s.is(last - 1, "END")
            || s.is_text(last - 1, "]"));
    // `@total = SUM(x)` fills a variable and returns nothing.
    let assigns = matches!(s.kind(start), Some(TokenKind::ParamMarker(_)))
        && s.toks
            .get(start + 1)
            .is_some_and(|t| matches!(t.text, "=" | ":=" | "+=" | "-=" | "*=" | "/="));
    let named = alias.is_some()
        || star.is_some()
        || chain + 1 == end
        || assigns
        || (ends_with_name && after_value)
        || (start..end).any(|i| s.tag(i).is_some());
    Item {
        start,
        end,
        star,
        alias,
        named,
    }
}

fn sources(
    s: &Script<'_>,
    start: usize,
    end: usize,
    out: &mut Block,
    from_queries: &mut HashSet<usize>,
) {
    let mut i = start;
    let mut expects = true;
    // The start of the ON condition being read.
    let mut condition: Option<usize> = None;
    while i < end {
        if expects {
            while s.is_any(i, &["LATERAL", "ONLY"]) && i < end {
                i += 1;
            }
            if i >= end {
                break;
            }
            let (mut source, next) = source(s, i, end);
            if source.kind == SourceKind::Table && names_a_column(s, &source, out, i) {
                source.kind = SourceKind::Other;
            }
            // After LATERAL or APPLY it may read the tables before it.
            if source.kind == SourceKind::Query && !s.after_any(i, &["LATERAL", "APPLY"]) {
                from_queries.insert(source.start);
            }
            // BigQuery joins an array to its own row without a condition.
            if source.kind == SourceKind::Function
                && s.sql == SqlDialect::Bigquery
                && let Some(join) = out.joins.last_mut()
                && join.at + 1 == i
            {
                join.needs_condition = false;
            }
            out.sources.push(source);
            i = next.max(i + 1);
            expects = false;
            continue;
        }
        if s.kind(i) == Some(TokenKind::Comma) {
            close(&mut condition, i, out);
            out.commas.push(i);
            expects = true;
        } else if s.is_any(i, &["JOIN", "STRAIGHT_JOIN", "APPLY"]) {
            // The words before JOIN belong to it, not to the condition.
            let mut first = i;
            while first > start && s.after_any(first, JOIN_KINDS) {
                first -= 1;
            }
            close(&mut condition, first, out);
            let kinds: Vec<usize> = (first..i).collect();
            let says = |word: &str| kinds.iter().any(|&k| s.is(k, word));
            out.merges_columns |= says("NATURAL");
            out.joins.push(Join {
                at: i,
                has_kind: !kinds.is_empty() || !s.is(i, "JOIN"),
                needs_condition: !s.is(i, "APPLY")
                    && !["CROSS", "NATURAL", "ARRAY", "ASOF", "PASTE", "POSITIONAL"]
                        .iter()
                        .any(|w| says(w)),
                has_condition: false,
            });
            expects = true;
        } else if s.is(i, "ON") {
            mark_condition(out);
            condition = Some(i + 1);
        } else if s.is(i, "USING") {
            mark_condition(out);
            out.merges_columns = true;
        } else if (s.is_any(i, &["PIVOT", "UNPIVOT", "MATCH_RECOGNIZE"])
            || (s.is(i, "LATERAL") && s.is(i + 1, "VIEW")))
            && let Some(source) = out.sources.last_mut()
        {
            // These give the table other columns than it has.
            source.kind = SourceKind::Other;
        }
        i = s.next(i);
    }
    close(&mut condition, end, out);
}

/// `FROM t, t.items` and `ARRAY JOIN items` read a column of a table that is
/// already there, not another table.
fn names_a_column(s: &Script<'_>, source: &Source, block: &Block, at: usize) -> bool {
    if at > 1 && s.is(at - 1, "JOIN") && s.is(at - 2, "ARRAY") {
        return true;
    }
    source.name.len() > 1
        && block.sources.iter().any(|known| {
            known
                .handle(s)
                .is_some_and(|name| name.eq_ignore_ascii_case(&source.name[0]))
        })
}

impl Source {
    /// What columns of this table are qualified with.
    pub fn handle(&self, s: &Script<'_>) -> Option<String> {
        match self.alias {
            Some(at) => Some(s.name(at)),
            None => self.name.last().cloned(),
        }
    }
}

/// ON and USING belong to the nearest join before them that has none.
fn mark_condition(out: &mut Block) {
    if let Some(join) = out
        .joins
        .iter_mut()
        .rev()
        .find(|j| j.needs_condition && !j.has_condition)
    {
        join.has_condition = true;
    }
}

fn close(condition: &mut Option<usize>, end: usize, out: &mut Block) {
    if let Some(start) = condition.take()
        && start < end
    {
        out.conditions.push((start, end));
    }
}

fn source(s: &Script<'_>, start: usize, end: usize) -> (Source, usize) {
    let mut out = Source {
        kind: SourceKind::Other,
        start,
        end: start + 1,
        name: Vec::new(),
        alias: None,
    };
    let mut i;
    if s.kind(start) == Some(TokenKind::LParen) {
        if s.opens_query(start) || s.is(start + 1, "VALUES") {
            out.kind = SourceKind::Query;
        }
        i = s.next(start);
    } else if let Some(tag) = s.tag(start) {
        if tag == Tag::Relation {
            out.kind = SourceKind::Template;
        }
        i = start + 1;
    } else if s.is_name(start)
        || matches!(
            s.kind(start),
            Some(TokenKind::Keyword | TokenKind::ParamMarker(_))
        )
    {
        out.kind = SourceKind::Table;
        out.name.push(s.name(start));
        i = start + 1;
        while s.kind(i) == Some(TokenKind::Dot) && i + 1 < end {
            if s.kind(i + 1) == Some(TokenKind::Dot) {
                // T-SQL `database..table`.
                out.name.push(String::new());
                i += 1;
                continue;
            }
            if s.tag(i + 1).is_some() {
                out.kind = SourceKind::Other;
            }
            out.name.push(s.name(i + 1));
            i += 2;
        }
        // BigQuery quotes a whole path at once: `project.dataset.table`.
        if s.sql == SqlDialect::Bigquery
            && s.kind(start) == Some(TokenKind::Ident(IdentQuote::Backtick))
        {
            out.name = out
                .name
                .iter()
                .flat_map(|part| part.split('.'))
                .map(str::to_string)
                .collect();
        }
        if s.kind(i) == Some(TokenKind::LParen)
            && !s.is_any(
                i + 1,
                &["NOLOCK", "READUNCOMMITTED", "UPDLOCK", "HOLDLOCK", "INDEX"],
            )
        {
            out.kind = SourceKind::Function;
            i = s.next(i);
        } else if s
            .toks
            .get(i)
            .is_some_and(|t| t.text.starts_with('@') || t.text == "-")
        {
            // A database link or a dashed BigQuery project.
            out.kind = SourceKind::Other;
        }
    } else {
        i = start + 1;
    }
    out.end = i.min(end);
    // Step over what may stand between a table and its alias.
    if s.is(i, "TABLESAMPLE") || s.is(i, "FINAL") {
        i += 1;
        while s.word(i).is_some() && s.kind(i + 1) == Some(TokenKind::LParen) && i < end {
            i = s.next(i + 1);
        }
    }
    if s.is(i, "FOR") && s.is_any(i + 1, &["SYSTEM_TIME", "SYSTEM_VERSION"]) {
        // The time expression has no fixed shape; the alias is left unknown.
        out.kind = SourceKind::Other;
        return (out, i);
    }
    let marked = s.is(i, "AS");
    let at = if marked { i + 1 } else { i };
    let word = s.is_name(at) || (marked && s.kind(at) == Some(TokenKind::Keyword));
    if at < end && word && (marked || !s.is_any(at, NOT_ALIAS)) {
        out.alias = Some(at);
        i = at + 1;
        // Column names given with the alias.
        if s.kind(i) == Some(TokenKind::LParen) && i < end {
            if out.kind == SourceKind::Table {
                out.kind = SourceKind::Other;
            }
            i = s.next(i);
        }
    }
    (out, i)
}
