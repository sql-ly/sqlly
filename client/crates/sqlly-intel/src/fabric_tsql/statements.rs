//! Object names and write statements in a T-SQL token stream.
//!
//! T-SQL does not need semicolons, so a write is recognised by its keyword in
//! a position where only a statement can start, not by what separates it from
//! the previous one.

use super::{FabricContext, FabricSurface, Tok, TokKind, tokenize};

/// A one- to four-part object name. Parts are upper-cased and unquoted; an
/// omitted part (`db..t`) is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ObjectName {
    pub parts: Vec<String>,
    /// Index of the first token after the name.
    pub next: usize,
    pub start: usize,
    pub end: usize,
    /// `@t`, but not `[@t]`, which names a table.
    variable: bool,
}

impl ObjectName {
    fn leaf(&self) -> &str {
        self.parts.last().map_or("", String::as_str)
    }

    /// The database part of a three- or four-part name.
    pub fn database(&self) -> Option<&str> {
        let database = self.parts.len().checked_sub(3)?;
        Some(self.parts[database].as_str()).filter(|d| !d.is_empty())
    }

    /// A temp table or a table variable, which every item can write.
    fn is_local(&self) -> bool {
        self.variable || self.leaf().starts_with('#')
    }
}

/// The object name starting at token `at`.
pub(super) fn object_name(tokens: &[Tok], at: usize) -> Option<ObjectName> {
    let first = tokens.get(at).filter(|t| t.is_ident_like())?;
    let mut parts = vec![first.upper.clone()];
    let mut end = first.end;
    let mut next = at + 1;
    while tokens.get(next).is_some_and(|t| t.kind == TokKind::Dot) {
        match tokens.get(next + 1) {
            Some(t) if t.is_ident_like() => {
                parts.push(t.upper.clone());
                end = t.end;
                next += 2;
            }
            Some(t) if t.kind == TokKind::Dot => {
                parts.push(String::new());
                next += 1;
            }
            _ => break,
        }
    }
    Some(ObjectName {
        parts,
        next,
        start: first.start,
        end,
        variable: next == at + 1 && first.kind == TokKind::Word && first.upper.starts_with('@'),
    })
}

/// Index just past the parenthesis group opening at `open`.
pub(super) fn skip_parens(tokens: &[Tok], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Whether token `i` is a `GO` batch separator: alone on its line, or
/// followed by a repeat count or a line comment.
pub(super) fn is_go(sql: &str, token: &Tok) -> bool {
    if !token.is_word("GO") {
        return false;
    }
    let before = sql[..token.start].rsplit('\n').next().unwrap_or_default();
    let after = sql[token.end..].split('\n').next().unwrap_or_default();
    let after = after.split("--").next().unwrap_or_default();
    before.trim().is_empty()
        && after
            .trim()
            .trim_end_matches(';')
            .bytes()
            .all(|b| b.is_ascii_digit())
}

/// One statement that changes a table (or, for DDL, any object).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Write {
    /// Upper-case statement name for messages, such as `DELETE`.
    pub verb: String,
    pub start: usize,
    pub end: usize,
    /// Every table the statement writes. Empty when it cannot be told.
    targets: Vec<ObjectName>,
    /// Schema change that leaves tables and their data as they are.
    other_ddl: bool,
    /// The database an earlier `USE` switched to.
    used: Option<String>,
    /// Inside a procedure, function or view body, so it does not run now.
    pub in_module: bool,
}

/// Words after which a statement keyword is part of a larger clause.
const CLAUSE_BEFORE: &[&str] = &[
    "THEN", "FOR", "AFTER", "BEFORE", "OF", "GRANT", "REVOKE", "DENY", "BULK", "INNER", "LEFT",
    "RIGHT", "FULL", "OUTER", "CROSS", "OR", "NOT", "ADD", "ALL", "INSTEAD",
];

/// The writes of a script, in source order.
pub(super) fn writes(sql: &str, tokens: &[Tok]) -> Vec<Write> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_module = false;
    // The last statement head, which tells `SELECT … INTO t` from the INTO
    // of an INSERT, FETCH or OUTPUT clause.
    let mut head = "";
    // First token of the statement, for its CTEs and aliases.
    let mut statement = 0usize;
    let mut used: Option<String> = None;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            TokKind::Semicolon if depth == 0 => {
                statement = i + 1;
                head = "";
            }
            _ => {}
        }
        if depth > 0 || token.kind != TokKind::Word {
            continue;
        }
        if is_go(sql, token) {
            in_module = false;
            statement = i + 1;
            head = "";
            continue;
        }
        let previous = i.checked_sub(1).map(|p| &tokens[p]);
        if previous.is_some_and(|p| {
            matches!(p.kind, TokKind::Dot | TokKind::Comma)
                || (p.kind == TokKind::Word && CLAUSE_BEFORE.contains(&p.upper.as_str()))
        }) {
            continue;
        }
        let next = tokens.get(i + 1);
        let next_is = |word: &str| next.is_some_and(|t| t.is_word(word));
        let mut push = |verb: String, end: usize, targets: Vec<ObjectName>, other_ddl: bool| {
            out.push(Write {
                verb,
                start: token.start,
                end,
                targets,
                other_ddl,
                used: used.clone(),
                in_module,
            });
        };
        match token.upper.as_str() {
            "USE" if next.is_some_and(Tok::is_ident_like) => {
                used = next.map(|t| t.upper.clone());
                statement = i;
                head = "";
            }
            // `WITH name AS (` or `WITH name (a, b) AS (`, not a table hint
            // or `WITH TIES`.
            "WITH"
                if next.is_some_and(Tok::is_ident_like)
                    && tokens
                        .get(i + 2)
                        .is_some_and(|t| t.is_word("AS") || t.kind == TokKind::LParen) =>
            {
                statement = i;
                head = "WITH";
            }
            "SELECT" => {
                if head != "WITH" && head != "INSERT" {
                    statement = i;
                }
                head = "SELECT";
            }
            verb @ ("INSERT" | "UPDATE" | "DELETE" | "MERGE") => {
                // `UPDATE(col)`, `UPDATE STATISTICS`, `MERGE JOIN` and a
                // foreign key's `ON DELETE CASCADE` are not writes. A plain
                // `ON` before the keyword is `SET NOCOUNT ON`.
                let key_action = previous.is_some_and(|p| p.is_word("ON"))
                    && (next_is("CASCADE") || next_is("NO") || next_is("SET"));
                if key_action
                    || next.is_none_or(|t| t.kind == TokKind::LParen)
                    || next_is("STATISTICS")
                    || next_is("JOIN")
                    || next_is("UNION")
                {
                    continue;
                }
                if head != "WITH" {
                    statement = i;
                }
                head = match verb {
                    "INSERT" => "INSERT",
                    _ => "WRITE",
                };
                let mut at = i + 1;
                if tokens.get(at).is_some_and(|t| t.is_word("TOP")) {
                    at += 1;
                    if tokens.get(at).is_some_and(|t| t.kind == TokKind::LParen) {
                        at = skip_parens(tokens, at);
                    } else {
                        // Each digit of `TOP 10` is its own token.
                        while tokens
                            .get(at)
                            .is_some_and(|t| t.kind == TokKind::Other || t.upper.starts_with('@'))
                        {
                            at += 1;
                        }
                    }
                    if tokens.get(at).is_some_and(|t| t.is_word("PERCENT")) {
                        at += 1;
                    }
                }
                if tokens
                    .get(at)
                    .is_some_and(|t| t.is_word("INTO") || t.is_word("FROM"))
                {
                    at += 1;
                }
                let target = object_name(tokens, at);
                let targets = target.and_then(|t| resolve_target(tokens, statement, at, t));
                push(
                    verb.to_string(),
                    token.end,
                    targets.into_iter().collect(),
                    false,
                );
            }
            "INTO" if head == "SELECT" => {
                let target = object_name(tokens, i + 1);
                push(
                    "SELECT INTO".into(),
                    token.end,
                    target.into_iter().collect(),
                    false,
                );
            }
            "COPY" if next_is("INTO") => {
                head = "WRITE";
                statement = i;
                let target = object_name(tokens, i + 2);
                push(
                    "COPY INTO".into(),
                    tokens[i + 1].end,
                    target.into_iter().collect(),
                    false,
                );
            }
            "BULK" if next_is("INSERT") => {
                head = "WRITE";
                statement = i;
                let target = object_name(tokens, i + 2);
                push(
                    "BULK INSERT".into(),
                    tokens[i + 1].end,
                    target.into_iter().collect(),
                    false,
                );
            }
            "TRUNCATE" if next_is("TABLE") => {
                head = "WRITE";
                statement = i;
                let target = object_name(tokens, i + 2);
                push(
                    "TRUNCATE TABLE".into(),
                    tokens[i + 1].end,
                    target.into_iter().collect(),
                    false,
                );
            }
            verb @ ("CREATE" | "ALTER" | "DROP") => {
                let mut at = i + 1;
                if next_is("OR") {
                    at += 2;
                }
                let Some(kind) = tokens.get(at).filter(|t| t.kind == TokKind::Word) else {
                    continue;
                };
                // Clauses of ALTER TABLE.
                if matches!(kind.upper.as_str(), "COLUMN" | "CONSTRAINT") {
                    continue;
                }
                head = "DDL";
                statement = i;
                if matches!(
                    kind.upper.as_str(),
                    "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "VIEW"
                ) && verb != "DROP"
                {
                    push(format!("{verb} {}", kind.upper), kind.end, Vec::new(), true);
                    in_module = true;
                    continue;
                }
                let is_table = kind.is_word("TABLE");
                // Constraints and masks are metadata the endpoint accepts.
                let metadata = is_table && verb == "ALTER" && alters_metadata(tokens, at + 1);
                if kind.is_word("DATABASE") {
                    continue;
                }
                let targets = if is_table {
                    table_list(tokens, at + 1)
                } else {
                    Vec::new()
                };
                push(
                    format!("{verb} {}", kind.upper),
                    kind.end,
                    targets,
                    !is_table || metadata,
                );
            }
            "DECLARE" | "SET" | "EXEC" | "EXECUTE" | "FETCH" | "IF" | "WHILE" | "PRINT"
            | "RETURN" | "GRANT"
                if head != "WRITE" =>
            {
                head = "";
                statement = i;
            }
            _ => {}
        }
    }
    out
}

/// `ALTER TABLE t ADD CONSTRAINT …` or `DROP CONSTRAINT …`, and
/// `ALTER COLUMN c ADD MASKED …` or `DROP MASKED`.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/howto-dynamic-data-masking>
fn alters_metadata(tokens: &[Tok], at: usize) -> bool {
    let Some(name) = object_name(tokens, at) else {
        return false;
    };
    let word = |i: usize, w: &str| tokens.get(i).is_some_and(|t| t.is_word(w));
    let adds_or_drops = |i: usize| word(i, "ADD") || word(i, "DROP");
    if word(name.next, "ALTER") && word(name.next + 1, "COLUMN") {
        return adds_or_drops(name.next + 3) && word(name.next + 4, "MASKED");
    }
    adds_or_drops(name.next)
        && ["CONSTRAINT", "PRIMARY", "FOREIGN", "UNIQUE"]
            .iter()
            .any(|w| word(name.next + 1, w))
}

/// `[IF [NOT] EXISTS] a, b, c` after `TABLE`.
fn table_list(tokens: &[Tok], mut at: usize) -> Vec<ObjectName> {
    if tokens.get(at).is_some_and(|t| t.is_word("IF")) {
        at += 1;
        while tokens
            .get(at)
            .is_some_and(|t| t.is_word("NOT") || t.is_word("EXISTS"))
        {
            at += 1;
        }
    }
    let mut out = Vec::new();
    while let Some(name) = object_name(tokens, at) {
        at = name.next;
        out.push(name);
        if !tokens.get(at).is_some_and(|t| t.kind == TokKind::Comma) {
            break;
        }
        at += 1;
    }
    out
}

/// The table behind a write target that is an alias or a CTE of the same
/// statement (`DELETE t FROM #work t`, `WITH c AS (SELECT … FROM #work)
/// DELETE c`). The span stays on the text the user wrote as target. `None`
/// when the name stands for a query whose table cannot be told.
fn resolve_target(
    tokens: &[Tok],
    statement: usize,
    at: usize,
    target: ObjectName,
) -> Option<ObjectName> {
    let (start, end) = (target.start, target.end);
    let mut found = target;
    // A CTE over a CTE; four hops are plenty and end any cycle.
    for _ in 0..4 {
        if found.parts.len() > 1 || found.is_local() {
            break;
        }
        match alias_or_cte(tokens, statement, at, found.leaf()) {
            Source::NotNamed => break,
            Source::Unknown => return None,
            Source::Table(source) => found = source,
        }
    }
    Some(ObjectName {
        start,
        end,
        ..found
    })
}

/// What a name in a statement stands for.
enum Source {
    /// Neither an alias nor a CTE, so a table of that name.
    NotNamed,
    /// A query whose table cannot be told.
    Unknown,
    Table(ObjectName),
}

impl From<Option<ObjectName>> for Source {
    fn from(table: Option<ObjectName>) -> Self {
        table.map_or(Self::Unknown, Self::Table)
    }
}

/// The table the query in the parentheses at `open` reads: that of its own
/// FROM, not of a subquery or of `TRIM('x' FROM c)`.
fn query_source(tokens: &[Tok], open: usize) -> Option<ObjectName> {
    let mut end = skip_parens(tokens, open);
    let mut at = open + 1;
    while at < end {
        let token = &tokens[at];
        if token.kind == TokKind::LParen {
            at = skip_parens(tokens, at);
            continue;
        }
        if token.is_word("FROM") {
            if tokens.get(at + 1).is_none_or(|t| t.kind != TokKind::LParen) {
                return object_name(tokens, at + 1);
            }
            // A derived table: go on with the query inside it.
            end = skip_parens(tokens, at + 1);
            at += 1;
        }
        at += 1;
    }
    None
}

/// Words that start the next statement when they follow a write's target
/// outside parentheses.
const NEXT_STATEMENT: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "DECLARE", "EXEC", "EXECUTE", "IF", "WHILE",
    "CREATE", "ALTER", "DROP", "TRUNCATE", "GO",
];

/// Looks `name` up in the statement from `statement` on whose write target
/// is at token `target`.
fn alias_or_cte(tokens: &[Tok], statement: usize, target: usize, name: &str) -> Source {
    let is_open = |i: usize| tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen);
    let mut i = statement;
    while let Some(token) = tokens.get(i) {
        if token.kind == TokKind::LParen {
            i = skip_parens(tokens, i);
            continue;
        }
        if token.kind == TokKind::Semicolon
            || (i > target
                && token.kind == TokKind::Word
                && NEXT_STATEMENT.contains(&token.upper.as_str()))
        {
            break;
        }
        // `name AS ( … FROM source`, optionally with a column list.
        if token.is_ident_like() && token.upper == name {
            let mut at = i + 1;
            if is_open(at) {
                at = skip_parens(tokens, at);
            }
            if tokens.get(at).is_some_and(|t| t.is_word("AS")) && is_open(at + 1) {
                return query_source(tokens, at + 1).into();
            }
        }
        if token.is_word("FROM") || token.is_word("JOIN") || token.kind == TokKind::Comma {
            // A table, or a derived table in parentheses.
            let (source, mut at) = if is_open(i + 1) {
                (query_source(tokens, i + 1), skip_parens(tokens, i + 1))
            } else {
                let table = object_name(tokens, i + 1);
                let after = table.as_ref().map_or(i + 1, |t| t.next);
                (table, after)
            };
            if at > i + 1 {
                if tokens.get(at).is_some_and(|t| t.is_word("AS")) {
                    at += 1;
                }
                if tokens
                    .get(at)
                    .is_some_and(|t| t.is_ident_like() && t.upper == name)
                {
                    return source.into();
                }
            }
        }
        i += 1;
    }
    Source::NotNamed
}

impl Write {
    /// Whether this statement changes the read-only item itself. A write to
    /// another database is let through: it may be a warehouse in the same
    /// workspace, which accepts it.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/query-warehouse>
    pub fn is_refused_by(&self, surface: FabricSurface, database: Option<&str>) -> bool {
        let is_connected =
            |name: &str| database.is_some_and(|current| current.eq_ignore_ascii_case(name));
        // Where a name without a database points.
        let here = self.used.as_deref().is_none_or(is_connected);
        match surface {
            FabricSurface::Warehouse | FabricSurface::SqlDatabase => return false,
            // Views, procedures, functions and permissions are allowed on the
            // endpoint; a snapshot takes no schema change at all.
            FabricSurface::SqlAnalyticsEndpoint if self.other_ddl => return false,
            _ if self.other_ddl && self.targets.is_empty() => return here,
            _ => {}
        }
        self.targets
            .iter()
            .any(|target| !target.is_local() && target.database().map_or(here, is_connected))
    }
}

/// A write the connected item will refuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedWrite {
    /// Statement name, such as `DELETE` or `DROP TABLE`.
    pub verb: String,
    pub start: usize,
    pub end: usize,
    /// 1-based line of the statement.
    pub line: usize,
}

/// The first statement of `sql` that a read-only Fabric item is known to
/// refuse. `None` when the item is writable, when its kind is only a guess,
/// or when nothing in the script writes to it. Procedure bodies and dynamic
/// SQL are left to the server.
pub fn first_refused_write(
    sql: &str,
    context: &FabricContext,
    database: Option<&str>,
) -> Option<RefusedWrite> {
    if !context.confirmed || !context.surface.is_read_only() {
        return None;
    }
    writes(sql, &tokenize(sql))
        .into_iter()
        .find(|w| !w.in_module && w.is_refused_by(context.surface, database))
        .map(|w| RefusedWrite {
            line: sql[..w.start].bytes().filter(|b| *b == b'\n').count() + 1,
            verb: w.verb,
            start: w.start,
            end: w.end,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(sql: &str, surface: FabricSurface) -> Option<(String, usize)> {
        let context = FabricContext {
            confirmed: true,
            ..FabricContext::guess(surface)
        };
        first_refused_write(sql, &context, Some("Bronze")).map(|w| (w.verb, w.line))
    }

    fn endpoint(sql: &str) -> Option<(String, usize)> {
        refused(sql, FabricSurface::SqlAnalyticsEndpoint)
    }

    #[test]
    fn finds_writes_without_semicolons_and_behind_ctes() {
        for (sql, verb, line) in [
            ("SELECT 1\nINSERT INTO dbo.t SELECT 1", "INSERT", 2),
            (
                "DECLARE @x int = 1\r\nDELETE FROM dbo.t WHERE id = @x",
                "DELETE",
                2,
            ),
            (
                "WITH c AS (SELECT * FROM dbo.a)\nINSERT dbo.t SELECT * FROM c",
                "INSERT",
                2,
            ),
            ("WITH c AS (SELECT * FROM dbo.a) DELETE FROM c", "DELETE", 1),
            ("/* a */ UPDATE t SET x = 1 FROM dbo.a AS t", "UPDATE", 1),
            ("SELECT * INTO dbo.copy FROM dbo.t", "SELECT INTO", 1),
            ("IF 1 = 1 TRUNCATE TABLE [dbo].[t]", "TRUNCATE TABLE", 1),
            ("DROP TABLE IF EXISTS #a, dbo.b", "DROP TABLE", 1),
            (
                "MERGE dbo.t AS t USING s ON 1=1 WHEN MATCHED THEN DELETE;",
                "MERGE",
                1,
            ),
            ("DELETE FROM BRONZE.dbo.t", "DELETE", 1),
            ("CREATE TABLE dbo.t (id int)", "CREATE TABLE", 1),
            ("DELETE TOP 10 FROM dbo.t", "DELETE", 1),
            ("DELETE TOP (@n) FROM dbo.t", "DELETE", 1),
            ("SET NOCOUNT ON\nUPDATE dbo.t SET x = 1", "UPDATE", 2),
            ("INSERT INTO ñame SELECT 1", "INSERT", 1),
            ("DELETE\u{a0}FROM dbo.t", "DELETE", 1),
            ("BULK INSERT dbo.t FROM 'https://x/y.csv'", "BULK INSERT", 1),
            ("DELETE FROM [@t]", "DELETE", 1),
            ("DELETE t WHERE id = 1\nSELECT * FROM #work t", "DELETE", 1),
            ("INSERT INTO t SELECT * FROM #work t", "INSERT", 1),
            ("USE Bronze\nDELETE FROM dbo.t", "DELETE", 2),
            ("USE Sales\nDELETE FROM Bronze.dbo.t", "DELETE", 2),
            (
                "WITH c AS (SELECT (SELECT MAX(d) FROM #x) AS m, * FROM dbo.t) DELETE FROM c",
                "DELETE",
                1,
            ),
        ] {
            assert_eq!(endpoint(sql), Some((verb.to_string(), line)), "{sql}");
        }
    }

    #[test]
    fn reads_and_allowed_statements_pass() {
        for sql in [
            "SELECT 'DELETE FROM dbo.t' AS s -- DROP TABLE dbo.t",
            "SELECT [delete], [update] FROM dbo.t",
            "WITH c AS (SELECT 1 AS x) SELECT * FROM c",
            "SELECT * INTO #work FROM dbo.t\nDELETE w FROM #work w\nDROP TABLE #work",
            "WITH c AS (SELECT * FROM #work) DELETE FROM c",
            "INSERT INTO @t SELECT 1",
            "INSERT INTO Sales.dbo.t SELECT * FROM dbo.a",
            "CREATE VIEW dbo.v AS SELECT 1 AS x",
            "CREATE PROCEDURE dbo.p AS\nBEGIN\nINSERT INTO dbo.t VALUES (1)\nEND",
            "GRANT SELECT, INSERT, UPDATE ON dbo.t TO [reader]",
            "SELECT * FROM a INNER MERGE JOIN b ON a.id = b.id",
            "UPDATE STATISTICS dbo.t",
            "SELECT TOP 5 WITH TIES a FROM dbo.t ORDER BY a",
            "ALTER TABLE dbo.t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES dbo.b (a) NOT ENFORCED",
            "ALTER TABLE dbo.t ALTER COLUMN [email] ADD MASKED WITH (FUNCTION = 'email()')",
            "ALTER TABLE dbo.t ALTER COLUMN email DROP MASKED",
            "CREATE SECURITY POLICY p ADD BLOCK PREDICATE dbo.f(a) ON dbo.t BEFORE DELETE WITH (STATE = ON)",
            "WITH c AS (SELECT (SELECT MAX(d) FROM dbo.x) AS m, * FROM #work) DELETE FROM c",
            "WITH c AS (SELECT TRIM('x' FROM col) AS a FROM #work) DELETE FROM c",
            "WITH c AS (SELECT * FROM (SELECT * FROM #work) AS d) DELETE FROM c",
            "UPDATE x SET a = 1 FROM (SELECT * FROM #work) AS x",
            "USE Sales\nDELETE FROM dbo.t",
            "SELECT 1 AS éUPDATE FROM dbo.t",
            "EXEC dbo.load",
            "FETCH NEXT FROM c INTO @a",
            "",
        ] {
            assert_eq!(endpoint(sql), None, "{sql}");
        }
    }

    #[test]
    fn go_ends_a_procedure_body() {
        let sql = "CREATE PROC dbo.p AS SELECT 1\r\nGO\r\nDELETE FROM dbo.t";
        assert_eq!(endpoint(sql), Some(("DELETE".into(), 3)));
        let commented = sql.replace("GO", "GO -- next");
        assert_eq!(endpoint(&commented), Some(("DELETE".into(), 3)));
    }

    #[test]
    fn snapshots_refuse_every_schema_change_but_their_own_timestamp() {
        let snapshot = |sql| refused(sql, FabricSurface::WarehouseSnapshot);
        assert_eq!(
            snapshot("CREATE VIEW dbo.v AS SELECT 1 AS x"),
            Some(("CREATE VIEW".into(), 1))
        );
        assert_eq!(
            snapshot("ALTER DATABASE [snap] SET TIMESTAMP = CURRENT_TIMESTAMP"),
            None
        );
        assert_eq!(snapshot("CREATE TABLE #t (id int)"), None);
        assert_eq!(
            snapshot("ALTER TABLE dbo.t DROP CONSTRAINT pk"),
            Some(("ALTER TABLE".into(), 1))
        );
        assert_eq!(
            snapshot("USE Sales\nCREATE VIEW dbo.v AS SELECT 1 AS x"),
            None
        );
    }

    #[test]
    fn a_guess_or_a_warehouse_never_refuses() {
        let sql = "DELETE FROM dbo.t";
        let guess = FabricContext::guess(FabricSurface::SqlAnalyticsEndpoint);
        assert_eq!(first_refused_write(sql, &guess, None), None);
        assert_eq!(refused(sql, FabricSurface::Warehouse), None);
        assert_eq!(refused(sql, FabricSurface::SqlDatabase), None);
    }
}
