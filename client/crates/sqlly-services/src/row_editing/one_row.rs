//! Whether a row of a result is one row of the table an edit would change.
//! The server names the table a column comes from, but not which of two
//! readings of it: in `FROM emp a JOIN emp b` the key of `a` and a name of `b`
//! look like one row. So the table may be read once, and in no part that a
//! `UNION` combines with others. Views and synonyms are followed by their text.

use sqlly_core::DisplayMessage;
use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

use super::types::TableTarget;

/// What a name in a FROM clause stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Behind {
    /// A table, or what gives no columns of one.
    Rows,
    /// A view, or a synonym written as a `SELECT`.
    Text(String),
    /// A view whose text nobody may read.
    Hidden,
}

/// A name part by part, and whether it is read inside a set operation.
type Source = (Vec<String>, bool);

/// Views in views, or names in one statement, before nothing is certain.
const LIMIT: usize = 100;

/// Follows the names a statement gives rows from. Ask [`Self::next`] for a
/// name to look up, give the [`Self::answer`], and [`Self::finish`].
pub(crate) struct Trace<'a> {
    dialect: Dialect,
    target: &'a TableTarget,
    /// With the number of the statement each is from.
    open: Vec<(usize, Source)>,
    asked: Option<(usize, Source)>,
    known: Vec<(Vec<String>, Behind)>,
    /// How often each statement reads the table.
    times: Vec<usize>,
    names: usize,
    /// A procedure is run, and what it reads can come from many rows.
    calls: bool,
    uncertain: bool,
}

impl<'a> Trace<'a> {
    pub(crate) fn new(sql: &str, dialect: Dialect, target: &'a TableTarget) -> Self {
        let (statements, calls) = sources(sql, dialect);
        let mut trace = Self {
            dialect,
            target,
            open: Vec::new(),
            asked: None,
            known: Vec::new(),
            times: vec![0; statements.len()],
            names: 0,
            calls,
            uncertain: false,
        };
        for (statement, names) in statements.into_iter().enumerate() {
            trace.add(statement, names);
        }
        trace
    }

    fn add(&mut self, statement: usize, names: Vec<Source>) {
        self.names += names.len();
        self.uncertain |= self.names > LIMIT;
        self.open
            .extend(names.into_iter().map(|name| (statement, name)));
    }

    /// Whether the name is the table's. `None` without a schema in front,
    /// or with a database, where it can also be something else of that name.
    fn is_target(&self, parts: &[String]) -> Option<bool> {
        let (table, before) = parts.split_last()?;
        if !same(table, &self.target.table) {
            return Some(false);
        }
        let schema = before.last().filter(|schema| !schema.is_empty())?;
        if !same(schema, &self.target.schema) {
            return Some(false);
        }
        (before.len() == 1).then_some(true)
    }

    fn count(&mut self, statement: usize, combined: bool) {
        self.times[statement] += 1;
        self.uncertain |= combined || self.times[statement] > 1;
    }

    /// The next name to look up.
    pub(crate) fn next(&mut self) -> Option<Vec<String>> {
        while !self.uncertain && !self.calls {
            let (statement, (parts, combined)) = self.open.pop()?;
            if self.is_target(&parts) == Some(true) {
                self.count(statement, combined);
                continue;
            }
            let known = self.known.iter().find(|(name, _)| *name == parts);
            let known = known.map(|(_, behind)| behind.clone());
            self.asked = Some((statement, (parts.clone(), combined)));
            match known {
                Some(behind) => self.follow(behind),
                None => return Some(parts),
            }
        }
        None
    }

    /// The lookup of the name asked for failed. The table's own name still
    /// stands for the table.
    pub(crate) fn no_answer(&mut self) {
        let asked = self.asked.as_ref();
        let own = asked.is_some_and(|(_, (parts, _))| self.is_target(parts).is_none());
        self.answer(if own { Behind::Rows } else { Behind::Hidden });
    }

    pub(crate) fn answer(&mut self, behind: Behind) {
        if let Some((_, (parts, _))) = &self.asked {
            self.known.push((parts.clone(), behind.clone()));
        }
        self.follow(behind);
    }

    fn follow(&mut self, behind: Behind) {
        let Some((statement, (parts, combined))) = self.asked.take() else {
            return;
        };
        match behind {
            Behind::Rows if self.is_target(&parts).is_none() => self.count(statement, combined),
            Behind::Rows => {}
            Behind::Hidden => self.uncertain = true,
            Behind::Text(text) => {
                let names = sources(&text, self.dialect).0.into_iter().flatten();
                let names = names.map(|(name, inside)| (name, inside || combined));
                self.add(statement, names.collect());
            }
        }
    }

    /// `table` is the target as the message shows it.
    pub(crate) fn finish(self, table: &str) -> Result<(), DisplayMessage> {
        if self.calls {
            return Err(super::not_editable::not_select());
        }
        if self.uncertain || !self.times.contains(&1) {
            return Err(super::not_editable::not_one_row(table));
        }
        Ok(())
    }
}

/// The names each statement of `sql` gives rows from. A subquery that only
/// filters gives none. Also whether a procedure is run.
fn sources(sql: &str, dialect: Dialect) -> (Vec<Vec<Source>>, bool) {
    let tokens: Vec<Token<'_>> = StrictLexer::tokenize(sql, dialect)
        .into_iter()
        .filter(|token| !token.is_trivia())
        .collect();
    let mut level = Level::new(dialect, false, &[], 0);
    level.read(&tokens);
    (level.statements(), runs_procedure(&tokens, dialect))
}

/// Whether the rows may come from a procedure: `EXEC p`, `CALL p()`, or on SQL
/// Server its name alone at the start.
fn runs_procedure(tokens: &[Token<'_>], dialect: Dialect) -> bool {
    let sql_server = dialect == Dialect::SqlServer;
    // Gives no rows, and often stands before a query with row-level security.
    let sets_context = |at: usize| {
        let name = "sp_set_session_context";
        is(tokens, at, name) || is(tokens, at, "sys") && is(tokens, at + 2, name)
    };
    let by_name = sql_server
        && tokens.first().is_some_and(|first| {
            let system = ["sp_", "xp_"]
                .iter()
                .any(|start| first.ident_text().to_lowercase().starts_with(start));
            first.is_word() && (system || tokens.get(1).is_some_and(|t| t.kind == TokenKind::Dot))
        });
    by_name && !sets_context(0)
        || (0..tokens.len()).any(|at| {
            let begins = at == 0 || tokens[at - 1].kind == TokenKind::Semicolon;
            // Not `EXECUTE AS USER = …`.
            (begins || sql_server)
                && is_any(tokens, at, &["exec", "execute"])
                && !is(tokens, at + 1, "as")
                && !sets_context(at + 1)
                || begins && is(tokens, at, "call")
        })
}

/// What the next token may begin.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Nothing,
    /// A query in parentheses.
    Query,
    /// A table or a query in parentheses.
    Source,
    /// An item of the SELECT list, which can be a query in parentheses.
    Item,
    /// The `=` of `alias = item`.
    Alias,
}

#[derive(Default)]
struct Statement {
    names: Vec<Source>,
    selects: bool,
    combines: bool,
}

/// One nesting level: the statement itself, or the text in parentheses.
struct Level {
    dialect: Dialect,
    done: Vec<Statement>,
    now: Statement,
    next: Next,
    in_from: bool,
    in_list: bool,
    /// A set operator was read, and no SELECT since.
    combining: bool,
    /// The names behind each common table expression.
    ctes: Vec<(String, Vec<Source>)>,
    depth: usize,
}

impl Level {
    fn new(dialect: Dialect, in_from: bool, ctes: &[(String, Vec<Source>)], depth: usize) -> Self {
        Self {
            dialect,
            done: Vec::new(),
            now: Statement::default(),
            next: if in_from { Next::Source } else { Next::Query },
            in_from,
            in_list: false,
            combining: false,
            ctes: ctes.to_vec(),
            depth,
        }
    }

    fn statements(mut self) -> Vec<Vec<Source>> {
        self.end_statement();
        let done = self.done.into_iter();
        done.map(|statement| {
            let combines = statement.combines;
            let names = statement.names.into_iter();
            names
                .map(|(name, inside)| (name, inside || combines))
                .collect()
        })
        .collect()
    }

    fn end_statement(&mut self) {
        self.done.push(std::mem::take(&mut self.now));
        self.combining = false;
    }

    /// The names of a query in parentheses.
    fn inside(&self, tokens: &[Token<'_>], in_from: bool) -> Vec<Source> {
        if self.depth >= 40 {
            // Too deep to follow: as if combined with anything.
            let name = |token: &Token<'_>| (vec![token.ident_text().into_owned()], true);
            return tokens.iter().filter(|t| t.is_word()).map(name).collect();
        }
        let mut level = Self::new(self.dialect, in_from, &self.ctes, self.depth + 1);
        level.read(tokens);
        level.statements().into_iter().flatten().collect()
    }

    fn add(&mut self, names: Vec<Source>) {
        // Enough to be uncertain, however often a CTE is read by others.
        let room = (LIMIT + 1).saturating_sub(self.now.names.len());
        self.now.names.extend(names.into_iter().take(room));
    }

    fn read(&mut self, tokens: &[Token<'_>]) {
        let mut at = 0;
        while let Some(token) = tokens.get(at) {
            let after_dot = at > 0 && tokens[at - 1].kind == TokenKind::Dot;
            at = match token.kind {
                TokenKind::LParen => {
                    let end = closing(tokens, at);
                    self.parentheses(&tokens[at + 1..end], at > 0 && is(tokens, at - 1, "top"));
                    end + 1
                }
                TokenKind::Comma => {
                    self.next = match (self.in_from, self.in_list) {
                        (true, _) => Next::Source,
                        (_, true) => Next::Item,
                        _ => Next::Nothing,
                    };
                    at + 1
                }
                TokenKind::Semicolon => {
                    self.end_statement();
                    (self.in_from, self.in_list) = (false, false);
                    self.next = Next::Query;
                    at + 1
                }
                _ if token.is_word() && !after_dot => self.word(tokens, at),
                _ if self.next == Next::Alias
                    && token.text == "="
                    && self.dialect == Dialect::SqlServer =>
                {
                    self.next = Next::Item;
                    at + 1
                }
                TokenKind::Number(_) if at > 0 && is(tokens, at - 1, "top") => at + 1,
                _ => {
                    self.next = Next::Nothing;
                    at + 1
                }
            };
        }
    }

    fn parentheses(&mut self, inner: &[Token<'_>], counts_rows: bool) {
        let mut query = inner;
        while query.first().is_some_and(|t| t.kind == TokenKind::LParen)
            && closing(query, 0) + 1 == query.len()
        {
            query = &query[1..query.len() - 1];
        }
        // `(SELECT count(*) …)` is a value of its own, not a column.
        let mut first = 1;
        while is_any(query, first, &["all", "distinct", "top"]) {
            let counts = is(query, first, "top");
            first += 1;
            if counts
                && query
                    .get(first)
                    .is_some_and(|t| t.kind == TokenKind::LParen)
            {
                first = closing(query, first) + 1;
            } else if counts {
                first += 1;
            }
        }
        let computed = query.get(first).is_some_and(Token::is_word)
            && query
                .get(first + 1)
                .is_some_and(|t| t.kind == TokenKind::LParen);
        let query = is_any(query, 0, &["select", "with"]);
        let names = match self.next {
            Next::Source => self.inside(inner, true),
            Next::Query => self.inside(inner, false),
            Next::Item if query && !computed => self.inside(inner, false),
            _ => Vec::new(),
        };
        self.add(names);
        if !counts_rows {
            self.next = Next::Nothing;
        }
    }

    /// Reads the word at `at`, with what belongs to it, and says where the
    /// next token is.
    fn word(&mut self, tokens: &[Token<'_>], at: usize) -> usize {
        let token = &tokens[at];
        let word = if token.ident_quoted() {
            String::new()
        } else {
            token.text.to_ascii_lowercase()
        };
        let before = |back: usize, words: &[&str]| at >= back && is_any(tokens, at - back, words);
        let returning = self.dialect != Dialect::SqlServer;
        match word.as_str() {
            "select" => {
                if !self.combining && (self.now.selects || !self.now.names.is_empty()) {
                    self.end_statement();
                }
                self.now.selects = true;
                self.combining = false;
                (self.in_from, self.in_list) = (false, true);
                self.next = Next::Item;
            }
            "union" | "intersect" | "except" => self.combine(),
            "minus" if self.dialect == Dialect::Oracle => self.combine(),
            // `a IS DISTINCT FROM b`
            "from" if before(1, &["distinct"]) && before(2, &["is", "not"]) => {
                self.next = Next::Nothing;
            }
            "from" | "join" | "straight_join" => self.source(),
            "apply" if before(1, &["cross", "outer"]) => self.source(),
            // `TABLE emp`
            "table" if self.next == Next::Query => self.source(),
            "return" if self.next != Next::Source => self.next = Next::Query,
            // Words that can also be names.
            "start" | "connect" | "window" | "qualify" | "offset" | "option" | "limit"
                if self.next == Next::Source =>
            {
                return self.name(tokens, at);
            }
            "where" | "group" | "order" | "having" | "limit" | "offset" | "fetch" | "option"
            | "window" | "qualify" | "connect" | "start"
                if !self.in_list =>
            {
                self.end_from();
            }
            "for" if !is(tokens, at + 1, "system_time") => self.end_from(),
            "with" => {
                if let Some(end) = self.cte(tokens, at + 1) {
                    return end;
                }
                self.next = Next::Nothing;
            }
            "all" | "distinct" | "top" | "percent" | "lateral" | "only" => {}
            // The table a `RETURNING` gives the rows of.
            "update" if returning && self.next == Next::Query => self.source(),
            "into" if returning && before(1, &["insert"]) => self.source(),
            "set" if self.in_from => self.end_from(),
            _ if self.next == Next::Source => return self.name(tokens, at),
            _ if self.next == Next::Item => self.next = Next::Alias,
            _ => self.next = Next::Nothing,
        }
        at + 1
    }

    fn combine(&mut self) {
        self.now.combines = true;
        self.combining = true;
        (self.in_from, self.in_list) = (false, false);
        self.next = Next::Query;
    }

    fn source(&mut self) {
        (self.in_from, self.in_list) = (true, false);
        self.next = Next::Source;
    }

    fn end_from(&mut self) {
        (self.in_from, self.in_list) = (false, false);
        self.next = Next::Nothing;
    }

    fn name(&mut self, tokens: &[Token<'_>], mut at: usize) -> usize {
        let mut parts = vec![String::new()];
        while let Some(token) = tokens.get(at) {
            let last = parts.last_mut().expect("one part");
            if token.kind == TokenKind::Dot {
                parts.push(String::new());
            } else if token.is_word() && last.is_empty() {
                let text = token.ident_text();
                *last = if self.dialect == Dialect::Oracle && !token.ident_quoted() {
                    text.to_uppercase()
                } else {
                    text.into_owned()
                };
            } else {
                break;
            }
            at += 1;
        }
        self.next = Next::Nothing;
        let cte = match parts.as_slice() {
            [name] => self.ctes.iter().rev().find(|(cte, _)| same(cte, name)),
            _ => None,
        };
        let names = match cte {
            Some((_, names)) => names.clone(),
            None => vec![(parts, false)],
        };
        self.add(names);
        at
    }

    /// `[RECURSIVE] name [(columns)] AS [[NOT] MATERIALIZED] (query), …`
    /// from `at` on, and where it ends. `None` for any other `WITH`.
    fn cte(&mut self, tokens: &[Token<'_>], mut at: usize) -> Option<usize> {
        at += usize::from(is(tokens, at, "recursive"));
        loop {
            let name = tokens.get(at).filter(|token| token.is_word())?;
            at += 1;
            if tokens.get(at)?.kind == TokenKind::LParen {
                at = closing(tokens, at) + 1;
            }
            if !is(tokens, at, "as") {
                return None;
            }
            at += 1;
            while is_any(tokens, at, &["not", "materialized"]) {
                at += 1;
            }
            if tokens.get(at)?.kind != TokenKind::LParen {
                return None;
            }
            let end = closing(tokens, at);
            let names = self.inside(&tokens[at + 1..end], false);
            self.ctes.push((name.ident_text().into_owned(), names));
            at = end + 1;
            if tokens.get(at).is_none_or(|t| t.kind != TokenKind::Comma) {
                self.next = Next::Query;
                return Some(at);
            }
            at += 1;
        }
    }
}

fn same(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

fn is_any(tokens: &[Token<'_>], at: usize, words: &[&str]) -> bool {
    tokens.get(at).is_some_and(|token| {
        token.is_word()
            && !token.ident_quoted()
            && words
                .iter()
                .any(|word| token.text.eq_ignore_ascii_case(word))
    })
}

fn is(tokens: &[Token<'_>], at: usize, word: &str) -> bool {
    is_any(tokens, at, &[word])
}

/// Where the parenthesis at `open` closes; the end if it never does.
fn closing(tokens: &[Token<'_>], open: usize) -> usize {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return at;
        }
    }
    tokens.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> TableTarget {
        TableTarget {
            schema: "dbo".into(),
            table: "Emp".into(),
        }
    }

    /// Whether a row of `sql` is one of `dbo.Emp`, with these views.
    fn one_row(sql: &str, dialect: Dialect, views: &[(&str, &str)]) -> bool {
        let target = target();
        let mut trace = Trace::new(sql, dialect, &target);
        while let Some(name) = trace.next() {
            let name = name.last().unwrap();
            let view = views.iter().find(|(view, _)| same(view, name));
            trace.answer(match view {
                Some((_, "")) => Behind::Hidden,
                Some((_, text)) => Behind::Text(text.to_string()),
                None => Behind::Rows,
            });
        }
        trace.finish("dbo.Emp").is_ok()
    }

    #[test]
    fn a_table_read_once_gives_its_own_rows() {
        for sql in [
            "SELECT * FROM Emp",
            "SELECT TOP (10) e.id, e.name FROM dbo.Emp AS e WITH (NOLOCK) WHERE e.id > 1 ORDER BY e.id",
            "SELECT TOP 10 id FROM [shop].[dbo].[Emp] e ORDER BY id",
            "SELECT id FROM shop..EMP LIMIT 5 OFFSET 2",
            "SELECT * FROM Emp WHERE id IN (SELECT manager_id FROM Emp)",
            "SELECT * FROM Emp e WHERE EXISTS (SELECT 1 FROM Emp b WHERE b.manager_id = e.id)",
            "SELECT * FROM Emp WHERE id IN (SELECT id FROM Emp UNION SELECT id FROM Dept)",
            "SELECT * FROM Emp WHERE id = (SELECT max(id) FROM Emp)",
            "SELECT id, (SELECT count(*) FROM Emp b WHERE b.manager_id = e.id) AS n FROM Emp e",
            "SELECT id, CASE WHEN EXISTS (SELECT 1 FROM Emp) THEN 1 END AS x FROM Emp",
            "SELECT e.id, e.name FROM Emp e JOIN Dept d ON d.id = e.dept_id",
            "SELECT e.id FROM Emp e, Dept d WHERE d.id = e.dept_id",
            "SELECT e.id FROM (Emp e JOIN Dept d ON d.id = e.dept_id)",
            "SELECT e.id FROM Emp e JOIN (SELECT id FROM Dept UNION SELECT id FROM Unit) d ON d.id = e.dept_id",
            "SELECT e.id FROM Emp e JOIN hr.Emp x ON x.id = e.id",
            "SELECT id, name FROM (SELECT id, name FROM Emp) d",
            "WITH c AS (SELECT id, name FROM Emp) SELECT id, name FROM c",
            "SELECT id FROM Emp WHERE a IS DISTINCT FROM b",
            "SELECT id FROM Emp; SELECT name FROM Emp",
            "DELETE FROM Emp WHERE id = 9 SELECT * FROM Emp",
            "SET NOCOUNT ON; DECLARE @a int = 1; SELECT * FROM Emp WHERE id = @a",
            "SELECT 'x UNION y' AS a, id FROM Emp -- UNION SELECT id FROM Emp",
            "TABLE Emp",
            "SELECT id, (SELECT TOP (1) max(b.id) FROM Emp b) AS n FROM Emp",
            "SELECT id, CASE WHEN id = (SELECT max(id) FROM Emp) THEN 1 END AS n FROM Emp",
            "EXECUTE AS USER = 'clerk'; SELECT * FROM Emp",
            "SELECT call, id FROM Emp",
            "EXEC sp_set_session_context N'tenant', 1; SELECT * FROM Emp",
            "EXEC sys.sp_set_session_context @key = N'tenant', @value = 1 SELECT * FROM Emp",
            "SELECT e.id FROM Emp e JOIN start s ON s.id = e.id",
        ] {
            assert!(one_row(sql, Dialect::SqlServer, &[]), "{sql}");
        }
    }

    #[test]
    fn a_table_read_twice_or_combined_is_not_certain() {
        for sql in [
            "SELECT a.id, b.name FROM Emp a JOIN Emp b ON b.id = a.manager_id",
            "SELECT a.id, b.name FROM Emp a LEFT JOIN dbo.EMP AS b ON b.id = a.manager_id",
            "SELECT a.id, b.name FROM Emp a, Emp b",
            "SELECT a.id, b.name FROM (Emp a JOIN Emp b ON b.id = a.manager_id)",
            "SELECT a.id, b.name FROM Emp a JOIN (SELECT id, name FROM Emp) b ON b.id = a.id",
            "SELECT a.id, b.name FROM Emp a CROSS APPLY (SELECT TOP 1 name FROM Emp) b",
            "WITH c AS (SELECT * FROM Emp) SELECT a.id, b.name FROM c a JOIN c b ON b.id = a.id",
            "WITH c AS (SELECT * FROM Emp), d AS (SELECT * FROM c) SELECT c.id, d.name FROM c JOIN d ON 1 = 1",
            "SELECT id, (SELECT name FROM Emp b WHERE b.id = a.manager_id) AS boss FROM Emp a",
            "SELECT id, (SELECT TOP (1) b.name FROM Emp b WHERE b.id = a.boss) AS n FROM Emp a",
            "SELECT id, (SELECT TOP 1 b.name FROM Emp b) AS n FROM Emp a",
            "SELECT id, (SELECT DISTINCT (b.name) FROM Emp b WHERE b.id = a.boss) AS n FROM Emp a",
            "SELECT id, (SELECT ALL b.name FROM Emp b WHERE b.id = a.boss) AS n FROM Emp a",
            "SELECT id, boss = (SELECT b.name FROM Emp b WHERE b.id = a.boss) FROM Emp a",
            "SELECT boss = (SELECT b.name FROM Emp b WHERE b.id = a.boss), id FROM Emp a",
            "SELECT id, ((SELECT b.name FROM Emp b WHERE b.id = a.boss)) AS n FROM Emp a",
            "SELECT id, name FROM Emp UNION ALL SELECT id, name FROM Dept",
            "SELECT id, name FROM Dept UNION SELECT id, name FROM Emp",
            "(SELECT id FROM Emp) EXCEPT (SELECT id FROM Dept)",
            "SELECT id FROM (SELECT id FROM Emp INTERSECT SELECT id FROM Dept) d",
            "WITH c AS (SELECT id FROM Emp UNION ALL SELECT id FROM Dept) SELECT id FROM c",
            "SELECT id FROM (SELECT id FROM Orders AS Emp) d",
        ] {
            assert!(!one_row(sql, Dialect::SqlServer, &[]), "{sql}");
        }
        assert!(!one_row(
            "SELECT id FROM emp MINUS SELECT id FROM dept",
            Dialect::Oracle,
            &[]
        ));
    }

    /// The server names the tables behind a procedure, but not how it reads
    /// them.
    #[test]
    fn rows_of_a_procedure_are_not_tied_to_a_table() {
        let target = target();
        for (sql, dialect) in [
            ("EXEC dbo.get_emp", Dialect::SqlServer),
            ("DECLARE @r int; EXECUTE @r = get_emp 1", Dialect::SqlServer),
            ("dbo.get_emp 1", Dialect::SqlServer),
            ("EXEC dbo.bosses; SELECT * FROM Emp", Dialect::SqlServer),
            (
                "EXEC sp_set_session_context N'a', 1; EXEC dbo.get_emp",
                Dialect::SqlServer,
            ),
            ("sp_executesql N'SELECT * FROM Emp'", Dialect::SqlServer),
            (
                "EXEC sp_executesql N'SELECT * FROM Emp'",
                Dialect::SqlServer,
            ),
            ("EXEC ('SELECT * FROM Emp')", Dialect::SqlServer),
            (
                "INSERT INTO #t EXEC dbo.get_emp; SELECT * FROM Emp",
                Dialect::SqlServer,
            ),
            ("INSERT INTO #t EXEC", Dialect::SqlServer),
            ("CALL get_emp(1)", Dialect::MySql),
            ("EXECUTE get_emp(1)", Dialect::Postgres),
        ] {
            let mut trace = Trace::new(sql, dialect, &target);
            assert_eq!(trace.next(), None, "{sql}");
            let refused = trace.finish("dbo.Emp").unwrap_err();
            assert!(refused.contains("SELECT statement"), "{sql}: {refused}");
        }
    }

    #[test]
    fn a_view_is_followed_by_its_text() {
        let views = [
            ("plain", "CREATE VIEW plain AS SELECT id, name FROM dbo.Emp"),
            (
                "bound",
                "CREATE VIEW bound WITH SCHEMABINDING AS SELECT id FROM dbo.Emp",
            ),
            (
                "above",
                "CREATE VIEW above (a, b) AS SELECT id, name FROM plain",
            ),
            (
                "bosses",
                "CREATE VIEW bosses AS SELECT a.id, b.name FROM Emp a JOIN Emp b ON b.id = a.manager_id",
            ),
            (
                "every",
                "CREATE VIEW every AS SELECT id FROM Emp UNION ALL SELECT id FROM Dept",
            ),
            (
                "inline",
                "CREATE FUNCTION inline() RETURNS TABLE AS RETURN (SELECT a.id, b.name FROM Emp a JOIN Emp b ON 1 = 1)",
            ),
            ("ring", "CREATE VIEW ring AS SELECT * FROM ring"),
            ("secret", ""),
        ];
        for (sql, expected) in [
            ("SELECT * FROM plain", true),
            ("SELECT * FROM bound", true),
            ("SELECT * FROM above", true),
            ("SELECT * FROM bosses", false),
            ("SELECT * FROM every", false),
            ("SELECT * FROM inline()", false),
            ("SELECT * FROM ring", false),
            ("SELECT * FROM secret", false),
            (
                "SELECT a.id, b.name FROM Emp a JOIN plain b ON b.id = a.id",
                false,
            ),
            (
                "SELECT a.id, b.name FROM plain a JOIN above b ON b.a = a.id",
                false,
            ),
        ] {
            assert_eq!(one_row(sql, Dialect::SqlServer, &views), expected, "{sql}");
        }
    }

    /// Without a schema in front, the name can be that of a view.
    #[test]
    fn a_view_with_the_name_of_the_table_is_followed() {
        let twice =
            "CREATE VIEW hr.Emp AS SELECT a.id, b.name FROM dbo.Emp a JOIN dbo.Emp b ON 1 = 1";
        let once = "CREATE VIEW hr.Emp AS SELECT id, name FROM dbo.Emp";
        assert!(!one_row(
            "SELECT * FROM Emp",
            Dialect::SqlServer,
            &[("Emp", twice)]
        ));
        assert!(one_row(
            "SELECT * FROM Emp",
            Dialect::SqlServer,
            &[("Emp", once)]
        ));
    }

    #[test]
    fn changed_rows_are_those_of_the_changed_table() {
        for (sql, editable) in [
            ("UPDATE emp SET name = 'x' WHERE id = 1 RETURNING *", true),
            (
                "INSERT INTO dbo.emp (id) VALUES (1) RETURNING id, name",
                true,
            ),
            ("DELETE FROM emp WHERE id = 1 RETURNING *", true),
            (
                "UPDATE emp SET name = b.name FROM emp b WHERE b.id = emp.boss RETURNING *",
                false,
            ),
        ] {
            assert_eq!(one_row(sql, Dialect::Postgres, &[]), editable, "{sql}");
        }
    }

    /// A table of the same name in another database is not the one edited.
    #[test]
    fn a_table_of_another_database_is_not_counted() {
        let sql = "SELECT a.id, a.name FROM dbo.Emp a JOIN archive.dbo.Emp b ON b.id = a.id";
        assert!(one_row(sql, Dialect::SqlServer, &[("Emp", "SELECT 1")]));
        assert!(!one_row(sql, Dialect::SqlServer, &[]));
    }

    #[test]
    fn a_failed_lookup_leaves_the_table_editable() {
        let target = target();
        for (sql, editable) in [
            ("SELECT * FROM Emp", true),
            ("SELECT * FROM dbo.Emp", true),
            ("SELECT * FROM some_view", false),
        ] {
            let mut trace = Trace::new(sql, Dialect::SqlServer, &target);
            while trace.next().is_some() {
                trace.no_answer();
            }
            assert_eq!(trace.finish("dbo.Emp").is_ok(), editable, "{sql}");
        }
    }

    #[test]
    fn a_huge_statement_ends_in_a_refusal() {
        let deep = format!("SELECT * FROM {}Emp{}", "(".repeat(5000), ")".repeat(5000));
        assert!(!one_row(&deep, Dialect::SqlServer, &[]));
        let mut chain = "WITH c0 AS (SELECT * FROM Emp)".to_string();
        for n in 1..60 {
            chain += &format!(
                ", c{n} AS (SELECT * FROM c{0} a JOIN c{0} b ON 1 = 1)",
                n - 1
            );
        }
        assert!(!one_row(
            &format!("{chain} SELECT * FROM c59"),
            Dialect::SqlServer,
            &[]
        ));
    }
}
